#[cfg(test)]
mod candidate_tests;
mod inspection;
mod json;

#[allow(unused_imports)] // Selected by the CLI at cutover.
pub(super) use inspection::candidate_inspection;
pub(super) use inspection::{diff, status, task_inspection};

use super::args::OutputFormat;
use crate::application::queries::{
    ConfigurationReport, ConfigurationValue, DesiredResourcesReport, KnownResourcesReport,
    PlanReport, ProfileListReport, ProfileShowReport, QueryError, ValidationReport,
    directory_copy::{CandidateDesiredResourcesReport, CandidateKnownResourcesReport},
};
use crate::declaration::profile::ProfileParseError;
use crate::domain::{
    actual::{ActualResource, CopyTargetObservation, TargetObservation},
    desired::{ResolvedResource, ResolvedResourceOrchestration},
    diagnostic::{Diagnostic, DirectoryCopyBlockReason, OrderingBlockReason},
    directory_copy::{
        DirectoryCopyDefinition, DirectoryCopyTarget, KnownDirectoryCopy, ResolvedDirectoryCopy,
    },
    known::KnownResource,
    plan::{ActionKind, ActionReason, Plan, PlannedResourceAction},
};
use crate::resolver::ResolverError;
use crate::state::repository::{StateDecodeError, StateRepositoryError};
use crate::state::task_document::TaskDocumentError;
use crate::state::task_record::TaskKnownMember;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    path::Path,
};

const LOCAL_STORE_KIND: &str = "local";

#[derive(Clone, Copy)]
#[allow(dead_code)] // V1 through V3 identify historical report shapes.
pub(super) enum JsonVersion {
    V1,
    V2,
    V3,
    V4,
}

impl JsonVersion {
    pub(super) const CURRENT: Self = Self::V4;
}

pub(super) struct MigrationRenderDocument {
    pub(super) path: String,
    pub(super) source_generation: Option<u32>,
    pub(super) target_generation: u32,
    pub(super) route: Vec<(u32, u32)>,
    pub(super) will_publish: bool,
}

pub(super) fn migration_presentation(
    out: &mut impl Write,
    configuration_path: &str,
    documents: &[MigrationRenderDocument],
    normal_commands_available: bool,
    ownership_invariant: &str,
    broadened_ordering: &[String],
) -> io::Result<()> {
    writeln!(out, "migration: state and profiles")?;
    writeln!(out, "configuration: {configuration_path}")?;
    writeln!(out, "documents: {}", documents.len())?;
    for document in documents {
        let source = document
            .source_generation
            .map(|version| format!("schema {version}"))
            .unwrap_or_else(|| "absent".to_owned());
        let route = if document.route.is_empty() {
            "no change".to_owned()
        } else {
            let mut generations = vec![document.route[0].0.to_string()];
            generations.extend(document.route.iter().map(|(_, to)| to.to_string()));
            generations.join(" -> ")
        };
        writeln!(
            out,
            "document: {} ({source} -> schema {}; route: {route}; write: {})",
            document.path,
            document.target_generation,
            if document.will_publish { "yes" } else { "no" },
        )?;
    }
    writeln!(
        out,
        "write set: {} document(s)",
        documents
            .iter()
            .filter(|document| document.will_publish)
            .count()
    )?;
    writeln!(out, "ownership guarantee: {ownership_invariant}")?;
    for change in broadened_ordering {
        writeln!(out, "broadened ordering: {change}")?;
    }
    migration_availability(out, normal_commands_available)
}

pub(super) fn migration_outcome(
    out: &mut impl Write,
    target_generation: u32,
    published_documents: usize,
    normal_commands_available: bool,
) -> io::Result<()> {
    writeln!(
        out,
        "migration completed: schema {}; published {} document(s)",
        target_generation, published_documents
    )?;
    migration_availability(out, normal_commands_available)
}

fn migration_availability(out: &mut impl Write, available: bool) -> io::Result<()> {
    if available {
        writeln!(out, "normal commands after migration: available")
    } else {
        writeln!(
            out,
            "normal commands after migration: unavailable; schema-{}-only readers cannot read older documents",
            crate::schema_generation::CURRENT_MANAGED_GENERATION
        )
    }
}

pub(super) fn action_name(kind: ActionKind) -> &'static str {
    match kind {
        ActionKind::CreateLink => "create_link",
        ActionKind::ReplaceLink => "replace_link",
        ActionKind::RelocateLink => "relocate_link",
        ActionKind::ReplaceOwnership => "replace_ownership",
        ActionKind::RemoveLink => "remove_link",
        ActionKind::ForgetMissing => "forget_missing",
        ActionKind::CreateCopy => "create_copy",
        ActionKind::ReplaceCopy => "replace_copy",
        ActionKind::RelocateCopy => "relocate_copy",
        ActionKind::RemoveCopy => "remove_copy",
        ActionKind::ReplaceEffect => "replace_effect",
        ActionKind::CreateDirectoryLink => "create_directory_link",
        ActionKind::ReplaceDirectoryLink => "replace_directory_link",
        ActionKind::RelocateDirectoryLink => "relocate_directory_link",
        ActionKind::RemoveDirectoryLink => "remove_directory_link",
        ActionKind::RunTask => "run_task",
        ActionKind::RemoveTask => "remove_task",
        ActionKind::ReleaseTask => "release_task",
        ActionKind::UpdateTask => "update_task",
        ActionKind::CreateDirectoryCopy => "create_directory_copy",
        ActionKind::ReplaceDirectoryCopy => "replace_directory_copy",
        ActionKind::RemoveDirectoryCopy => "remove_directory_copy",
        ActionKind::Noop => "noop",
    }
}

fn reason(reason: ActionReason) -> &'static str {
    match reason {
        ActionReason::TargetMissing => "target missing",
        ActionReason::SourceChanged => "source changed",
        ActionReason::TargetChanged => "target changed",
        ActionReason::ManagedIdentityHandoff => "managed identity handoff",
        ActionReason::StaleResource => "stale resource",
        ActionReason::StaleResourceTargetMissing => "stale resource target missing",
        ActionReason::AlreadySatisfied => "already satisfied",
        ActionReason::TaskUnsatisfied => "task unsatisfied",
        ActionReason::TaskRelease => "persistent task release",
    }
}

fn link_observation(observation: &TargetObservation) -> String {
    match observation {
        TargetObservation::Missing => "missing".into(),
        TargetObservation::ExpectedLink { link_target } => {
            format!("expected_link -> {}", link_target.as_path())
        }
        TargetObservation::MatchingUnmanagedLink { link_target } => {
            format!("matching_unmanaged_link -> {}", link_target.as_path())
        }
        TargetObservation::OtherLink { link_target } => {
            format!("other_link -> {}", link_target.as_path())
        }
        TargetObservation::OtherEntry { kind } => format!("other_entry ({kind:?})"),
        TargetObservation::UnsafePath { parent_safety } => {
            format!("unsafe_path ({parent_safety:?})")
        }
    }
}

fn observation(actual: &ActualResource) -> String {
    match actual {
        ActualResource::FileLink(actual) => link_observation(actual.observation()),
        ActualResource::FileCopy(actual) => match actual.observation() {
            CopyTargetObservation::Missing => "missing".into(),
            CopyTargetObservation::ExpectedCopy {
                content_fingerprint,
            } => {
                format!("expected_copy ({})", content_fingerprint.as_str())
            }
            CopyTargetObservation::OtherRegularFile {
                content_fingerprint,
            } => {
                format!("other_regular_file ({})", content_fingerprint.as_str())
            }
            CopyTargetObservation::OtherEntry { kind } => format!("other_entry ({kind:?})"),
            CopyTargetObservation::UnsafePath { parent_safety } => {
                format!("unsafe_path ({parent_safety:?})")
            }
        },
        ActualResource::DirectoryLink(actual) => directory_link_observation(actual.observation()),
    }
}

fn directory_link_observation(observation: &TargetObservation) -> String {
    match observation {
        TargetObservation::Missing => "missing".into(),
        TargetObservation::ExpectedLink { link_target } => {
            format!("expected_directory_link -> {}", link_target.as_path())
        }
        TargetObservation::MatchingUnmanagedLink { link_target } => {
            format!(
                "matching_unmanaged_directory_link -> {}",
                link_target.as_path()
            )
        }
        TargetObservation::OtherLink { link_target } => {
            format!("other_link -> {}", link_target.as_path())
        }
        TargetObservation::OtherEntry { kind } => format!("other_entry ({kind:?})"),
        TargetObservation::UnsafePath { parent_safety } => {
            format!("unsafe_path ({parent_safety:?})")
        }
    }
}

fn expected_category(actual: &ActualResource) -> Option<&'static str> {
    match actual {
        ActualResource::FileLink(actual)
            if matches!(actual.observation(), TargetObservation::ExpectedLink { .. }) =>
        {
            Some("expected_link")
        }
        ActualResource::FileCopy(actual)
            if matches!(
                actual.observation(),
                CopyTargetObservation::ExpectedCopy { .. }
            ) =>
        {
            Some("expected_copy")
        }
        ActualResource::DirectoryLink(actual)
            if matches!(actual.observation(), TargetObservation::ExpectedLink { .. }) =>
        {
            Some("expected_directory_link")
        }
        ActualResource::FileLink(_)
        | ActualResource::FileCopy(_)
        | ActualResource::DirectoryLink(_) => None,
    }
}

pub(super) fn validation(
    out: &mut impl Write,
    err: &mut impl Write,
    report: &ValidationReport,
) -> io::Result<u8> {
    let mut code = 0;
    for (profile, result) in &report.profiles {
        match result {
            Ok(()) => writeln!(out, "valid profile: {profile}")?,
            Err(error) => {
                writeln!(err, "invalid profile {profile}: {}", resolver_error(error))?;
                code = if code == 1 || super::resolver_exit_code(error) == 1 {
                    1
                } else {
                    2
                };
            }
        }
    }
    if report.profiles.is_empty() {
        writeln!(out, "No profiles discovered.")?;
    }
    if !report.checked_instances.is_empty() {
        writeln!(
            out,
            "checked closure: {}",
            report.checked_instances.join(", ")
        )?;
    }
    Ok(code)
}

pub(super) fn profile_list(
    out: &mut impl Write,
    report: &ProfileListReport,
    format: OutputFormat,
) -> io::Result<()> {
    profile_list_with_version(out, report, format, JsonVersion::CURRENT)
}

pub(super) fn profile_list_with_version(
    out: &mut impl Write,
    report: &ProfileListReport,
    format: OutputFormat,
    version: JsonVersion,
) -> io::Result<()> {
    if format == OutputFormat::Json {
        return json::profile_list(out, report, version);
    }
    writeln!(out, "Profiles: {}", report.profiles.len())?;
    for profile in &report.profiles {
        writeln!(out, "{}", profile.id())?;
    }
    Ok(())
}

pub(super) fn profile_show(out: &mut impl Write, report: &ProfileShowReport) -> io::Result<()> {
    let profile = &report.profile;
    writeln!(out, "profile: {}", profile.id())?;
    for include in profile.includes() {
        writeln!(out, "include: {include}")?;
    }
    for resource in profile.resources() {
        let kind = match resource.kind() {
            crate::declaration::profile::FileKind::File => "file",
            crate::declaration::profile::FileKind::Directory => "directory",
        };
        let operation = match resource.operation() {
            crate::declaration::profile::FileOperation::Link => "link",
            crate::declaration::profile::FileOperation::Copy => "copy",
        };
        writeln!(
            out,
            "resource {}: {kind} {operation}: store {}: source {}: target {}",
            resource.resource_id(),
            resource.store_id(),
            resource.source_path(),
            resource.target_path()
        )?;
    }
    for id in profile.task_ids() {
        writeln!(out, "resource {id}: task")?;
    }
    Ok(())
}

pub(super) fn desired_resources(
    out: &mut impl Write,
    report: &DesiredResourcesReport,
    format: OutputFormat,
) -> io::Result<()> {
    desired_resources_with_directory_copies(out, report, &[], format, JsonVersion::CURRENT)
}

enum DesiredListEntry<'a> {
    Existing(&'a ResolvedResource),
    DirectoryCopy(&'a ResolvedDirectoryCopy),
}

impl<'a> DesiredListEntry<'a> {
    fn resource_id(&self) -> &'a crate::domain::ids::FullyQualifiedResourceId {
        match self {
            Self::Existing(resource) => resource.resource_id(),
            Self::DirectoryCopy(resource) => &resource.resource_id,
        }
    }

    fn render(&self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Existing(resource) => render_resolved_resource(out, resource),
            Self::DirectoryCopy(resource) => render_directory_copy(
                out,
                resource.resource_id.as_str(),
                &resource.definition,
                resource.source_tree.fingerprint().as_str(),
            ),
        }
    }
}

#[allow(dead_code)] // Selected by the CLI at cutover.
pub(super) fn candidate_desired_resources(
    out: &mut impl Write,
    report: &CandidateDesiredResourcesReport,
    format: OutputFormat,
) -> io::Result<()> {
    desired_resources_with_directory_copies(
        out,
        &report.existing,
        &report.directory_copies,
        format,
        JsonVersion::CURRENT,
    )
}

fn desired_resources_with_directory_copies(
    out: &mut impl Write,
    report: &DesiredResourcesReport,
    directory_copies: &[ResolvedDirectoryCopy],
    format: OutputFormat,
    version: JsonVersion,
) -> io::Result<()> {
    let mut resources: Vec<_> = report
        .resources
        .iter()
        .map(DesiredListEntry::Existing)
        .chain(directory_copies.iter().map(DesiredListEntry::DirectoryCopy))
        .collect();
    resources.sort_unstable_by(|left, right| left.resource_id().cmp(right.resource_id()));
    if format == OutputFormat::Json {
        return json::desired_resources(out, report, &resources, version);
    }
    writeln!(
        out,
        "Desired resources for {}: {}",
        report.root_profile,
        resources.len()
    )?;
    for resource in resources {
        resource.render(out)?;
        if let Some(facts) = report
            .orchestration
            .iter()
            .find(|facts| facts.resource_id() == resource.resource_id())
        {
            render_orchestration(out, facts)?;
        }
    }
    Ok(())
}

pub(super) fn desired_resource(
    out: &mut impl Write,
    root_profile: &crate::domain::ids::ProfileId,
    resource: &crate::domain::desired::ResolvedResource,
    orchestration: Option<&ResolvedResourceOrchestration>,
) -> io::Result<()> {
    writeln!(out, "Desired resource for {root_profile}:")?;
    render_resolved_resource(out, resource)?;
    if let Some(facts) = orchestration {
        render_orchestration(out, facts)?;
    }
    Ok(())
}

#[allow(dead_code)] // Selected by the CLI at cutover.
pub(super) fn desired_directory_copy(
    out: &mut impl Write,
    root_profile: &crate::domain::ids::ProfileId,
    resource: &ResolvedDirectoryCopy,
    orchestration: Option<&ResolvedResourceOrchestration>,
) -> io::Result<()> {
    writeln!(out, "Desired resource for {root_profile}:")?;
    DesiredListEntry::DirectoryCopy(resource).render(out)?;
    if let Some(facts) = orchestration {
        render_orchestration(out, facts)?;
    }
    Ok(())
}

pub(super) fn render_orchestration(
    out: &mut impl Write,
    facts: &ResolvedResourceOrchestration,
) -> io::Result<()> {
    match facts.stage() {
        Some(stage) => writeln!(
            out,
            "  effective phase: {stage} (source: {})",
            facts.stage_source().unwrap_or("unknown declaration")
        )?,
        None => writeln!(out, "  effective phase: none")?,
    }
    for predecessor in facts.depends_on() {
        let source = facts
            .dependency_sources()
            .iter()
            .find(|(id, _)| id == predecessor)
            .map(|(_, source)| source.as_str())
            .unwrap_or("unknown declaration");
        writeln!(
            out,
            "  direct dependency: {predecessor} -> {} (source: {source})",
            facts.resource_id()
        )?;
    }
    Ok(())
}

enum KnownListEntry<'a> {
    File(&'a KnownResource),
    DirectoryCopy(&'a KnownDirectoryCopy),
    Task {
        id: &'a str,
        task: &'a TaskKnownMember,
    },
}

impl<'a> KnownListEntry<'a> {
    fn resource_id(&self) -> &'a str {
        match self {
            Self::File(resource) => resource.resource_id().as_str(),
            Self::DirectoryCopy(resource) => resource.resource_id.as_str(),
            Self::Task { id, .. } => id,
        }
    }
}

pub(super) fn known_resources(
    out: &mut impl Write,
    report: &KnownResourcesReport,
    format: OutputFormat,
) -> io::Result<()> {
    known_resources_with_directory_copies(out, report, &[], format, JsonVersion::CURRENT)
}

#[allow(dead_code)] // Selected by the CLI at cutover.
pub(super) fn candidate_known_resources(
    out: &mut impl Write,
    report: &CandidateKnownResourcesReport,
    format: OutputFormat,
) -> io::Result<()> {
    known_resources_with_directory_copies(
        out,
        &report.existing,
        &report.directory_copies,
        format,
        JsonVersion::CURRENT,
    )
}

fn known_resources_with_directory_copies(
    out: &mut impl Write,
    report: &KnownResourcesReport,
    directory_copies: &[KnownDirectoryCopy],
    format: OutputFormat,
    version: JsonVersion,
) -> io::Result<()> {
    let mut entries = report
        .resources
        .iter()
        .map(KnownListEntry::File)
        .chain(directory_copies.iter().map(KnownListEntry::DirectoryCopy))
        .chain(
            report
                .tasks
                .iter()
                .map(|(id, task)| KnownListEntry::Task { id, task }),
        )
        .collect::<Vec<_>>();
    entries.sort_unstable_by_key(KnownListEntry::resource_id);
    if format == OutputFormat::Json {
        return json::known_resources(out, &entries, version);
    }
    writeln!(out, "Known resources: {}", entries.len())?;
    for entry in entries {
        match entry {
            KnownListEntry::File(resource) => render_known_resource(out, resource)?,
            KnownListEntry::DirectoryCopy(resource) => known_directory_copy(out, resource)?,
            KnownListEntry::Task { id, task } => known_task(out, id, task)?,
        }
    }
    Ok(())
}

pub(super) fn known_task(
    out: &mut impl Write,
    id: &str,
    task: &crate::state::task_record::TaskKnownMember,
) -> io::Result<()> {
    use crate::state::task_record::TaskKnownOrigin;
    let origin = match task.effect.origin {
        TaskKnownOrigin::Execution => "execution",
        TaskKnownOrigin::ManualResolution => "manual_resolution",
        TaskKnownOrigin::Adoption => "adoption",
    };
    writeln!(
        out,
        "{id}: task, definition_hash: {}, origin: {origin}",
        task.definition_hash
    )?;
    if let Some(resolution_id) = &task.effect.resolution_id {
        writeln!(out, "  resolution_id: {resolution_id}")?;
    }
    Ok(())
}

pub(super) fn known_resource(
    out: &mut impl Write,
    resource: &crate::domain::known::KnownResource,
) -> io::Result<()> {
    render_known_resource(out, resource)
}

pub(super) fn known_directory_copy(
    out: &mut impl Write,
    resource: &KnownDirectoryCopy,
) -> io::Result<()> {
    render_directory_copy(
        out,
        resource.resource_id.as_str(),
        &resource.definition,
        resource.applied_tree.fingerprint().as_str(),
    )
}

fn render_directory_copy(
    out: &mut impl Write,
    id: &str,
    definition: &DirectoryCopyDefinition,
    fingerprint: &str,
) -> io::Result<()> {
    writeln!(
        out,
        "{id}: directory copy: source {}: target {}: content {fingerprint}",
        definition.source_path, definition.target_path
    )
}

fn render_resolved_resource(
    out: &mut impl Write,
    resource: &crate::domain::desired::ResolvedResource,
) -> io::Result<()> {
    match resource {
        crate::domain::desired::ResolvedResource::FileLink(resource) => writeln!(
            out,
            "{}: file link: source {}: target {}: operation link",
            resource.resource_id(),
            resource.source_path(),
            resource.target_path()
        ),
        crate::domain::desired::ResolvedResource::FileCopy(resource) => writeln!(
            out,
            "{}: file copy: source {}: target {}: operation copy",
            resource.resource_id(),
            resource.source_path(),
            resource.target_path()
        ),
        crate::domain::desired::ResolvedResource::DirectoryLink(resource) => writeln!(
            out,
            "{}: directory link: source {}: target {}: operation link",
            resource.resource_id(),
            resource.source_path(),
            resource.target_path()
        ),
        crate::domain::desired::ResolvedResource::Task(resource) => {
            writeln!(out, "{}: task", resource.resource_id())
        }
    }
}

fn render_known_resource(
    out: &mut impl Write,
    resource: &crate::domain::known::KnownResource,
) -> io::Result<()> {
    match resource {
        crate::domain::known::KnownResource::FileLink(resource) => writeln!(
            out,
            "{}: file link: source {}: target {}",
            resource.resource_id(),
            resource.source_path(),
            resource.target_path()
        ),
        crate::domain::known::KnownResource::FileCopy(resource) => writeln!(
            out,
            "{}: file copy: source {}: target {}: content {}",
            resource.resource_id(),
            resource.source_path(),
            resource.target_path(),
            resource.content_fingerprint().as_str()
        ),
        crate::domain::known::KnownResource::DirectoryLink(resource) => writeln!(
            out,
            "{}: directory link: source {}: target {}",
            resource.resource_id(),
            resource.source_path(),
            resource.target_path()
        ),
    }
}

pub(super) fn plan(
    out: &mut impl Write,
    err: &mut impl Write,
    report: &PlanReport,
    verbose: bool,
) -> io::Result<u8> {
    plan_heading(out, Some(&report.profile), &report.plan)?;
    planned(out, err, &report.plan, &report.resources, verbose, true)
}

pub(super) fn plan_json(
    out: &mut impl Write,
    report: &PlanReport,
    observations: &[super::task_observe::ObservationSummary],
) -> io::Result<u8> {
    plan_json_with_version(out, report, observations, JsonVersion::CURRENT)
}

pub(super) fn plan_json_with_version(
    out: &mut impl Write,
    report: &PlanReport,
    observations: &[super::task_observe::ObservationSummary],
    version: JsonVersion,
) -> io::Result<u8> {
    json::plan(out, report, observations, version)?;
    Ok(if report.plan.is_executable() { 0 } else { 2 })
}

pub(super) fn plan_with_resources(
    out: &mut impl Write,
    err: &mut impl Write,
    profile: Option<&crate::domain::ids::ProfileId>,
    plan: &Plan,
    resources: &[ResolvedResourceOrchestration],
    verbose: bool,
) -> io::Result<u8> {
    plan_heading(out, profile, plan)?;
    planned(out, err, plan, resources, verbose, false)
}

fn plan_heading(
    out: &mut impl Write,
    profile: Option<&crate::domain::ids::ProfileId>,
    plan: &Plan,
) -> io::Result<()> {
    if let Some(profile) = profile {
        write!(out, "profile {profile}: ")?;
    }
    let status = if plan.is_executable() {
        "executable"
    } else {
        "blocked"
    };
    writeln!(out, "{status} plan")
}

pub(super) fn planned(
    out: &mut impl Write,
    err: &mut impl Write,
    plan: &Plan,
    resources: &[ResolvedResourceOrchestration],
    verbose: bool,
    inline_task_details: bool,
) -> io::Result<u8> {
    let task_actions: BTreeSet<_> = plan
        .resource_actions()
        .iter()
        .filter(|action| inline_task_details && matches!(action, PlannedResourceAction::Task(_)))
        .map(PlannedResourceAction::resource_id)
        .collect();
    let mut orchestration = BTreeMap::new();
    for facts in resources {
        if task_actions.contains(facts.resource_id()) {
            if verbose {
                orchestration.insert(facts.resource_id(), facts);
            }
        } else if verbose {
            writeln!(out, "Desired resource: {}", facts.resource_id())?;
            render_orchestration(out, facts)?;
        } else if facts.stage().is_some() || !facts.depends_on().is_empty() {
            orchestration.insert(facts.resource_id(), facts);
        }
    }
    let mut satisfied = 0;
    let mut changes = 0;
    for action in plan.resource_actions() {
        if action.kind() == ActionKind::Noop {
            satisfied += 1;
            if !verbose {
                continue;
            }
        } else {
            changes += 1;
        }
        let paths = action
            .preconditions()
            .iter()
            .map(|condition| condition.target_path().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let identity = match action.replaced_resource_id() {
            Some(old) => format!("{old} -> {}", action.resource_id()),
            None => action.resource_id().to_string(),
        };
        let kind = action_name(action.kind());
        let reason = reason(action.reason());
        if paths.is_empty() {
            writeln!(out, "{kind} {identity}: {reason}")?;
        } else {
            writeln!(out, "{kind} {identity}: {paths}: {reason}")?;
        }
        if let Some(facts) = orchestration.get(action.resource_id()) {
            render_orchestration(out, facts)?;
        }
    }
    if plan.is_executable() {
        if changes == 0 {
            writeln!(out, "No changes. Already satisfied: {satisfied}.")?;
        } else {
            writeln!(
                out,
                "Planned actions: {changes}. Already satisfied: {satisfied}."
            )?;
        }
    }
    for diagnostic in plan.diagnostics() {
        match diagnostic {
            Diagnostic::TaskEffectKeyCollision {
                effect_key,
                resource_ids,
            } => writeln!(
                err,
                "conflict: task effect key {effect_key} claimed by {}",
                resource_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )?,
            Diagnostic::TaskBlocked {
                resource_id,
                reason,
            } => writeln!(err, "blocked: {resource_id}: {reason:?}")?,
            Diagnostic::DirectoryCopyBlocked {
                resource_id,
                target_path,
                reason,
            } => {
                let detail = match reason {
                    DirectoryCopyBlockReason::EffectHandoff => {
                        "effect or identity handoff is unsupported".into()
                    }
                    DirectoryCopyBlockReason::Relocation => "relocation is unsupported".into(),
                    DirectoryCopyBlockReason::InvalidDefinition => "invalid definition".into(),
                    DirectoryCopyBlockReason::PathConflict(path) => {
                        format!("conflicting path {}", path.display())
                    }
                    DirectoryCopyBlockReason::DisjointnessUnavailable(path) => {
                        format!("cannot establish disjointness from {}", path.display())
                    }
                    DirectoryCopyBlockReason::MatchingUnmanaged(fingerprint) => {
                        format!("matching unmanaged tree ({})", fingerprint.as_str())
                    }
                    DirectoryCopyBlockReason::UnexpectedTarget(observation) => match observation {
                        DirectoryCopyTarget::Missing => "Target is missing".into(),
                        DirectoryCopyTarget::NonDirectory => {
                            "Target is a non-directory entry".into()
                        }
                        DirectoryCopyTarget::Complete(fingerprint) => {
                            format!("unexpected tree ({})", fingerprint.as_str())
                        }
                        DirectoryCopyTarget::Unsafe { path } => {
                            format!("unsafe tree entry at {}", path.display())
                        }
                        DirectoryCopyTarget::UnsafeParent { path, safety } => {
                            format!("unsafe Target parent ({safety:?}) at {}", path.display())
                        }
                        DirectoryCopyTarget::Unavailable { path } => {
                            format!("Target observation unavailable at {}", path.display())
                        }
                    },
                };
                writeln!(
                    err,
                    "blocked Directory Copy {resource_id} at {}: {detail}",
                    target_path.as_path().display()
                )?;
            }
            Diagnostic::TargetCollision {
                target_path,
                resource_ids,
            } => writeln!(
                err,
                "conflict: target {target_path} claimed by {}",
                resource_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )?,
            Diagnostic::UnexpectedTarget {
                resource_id,
                target_path,
                observation: actual,
            } => writeln!(
                err,
                "conflict: {resource_id}: {target_path}: {}",
                link_observation(actual)
            )?,
            Diagnostic::UnexpectedCopyTarget {
                resource_id,
                target_path,
                observation,
            } => writeln!(
                err,
                "conflict: {resource_id}: {target_path}: {observation:?}"
            )?,
            Diagnostic::MissingActualObservation { target_path } => {
                writeln!(err, "blocked: missing observation for {target_path}")?
            }
            Diagnostic::UnsupportedPlatform {
                resource_id,
                action_kind,
            } => writeln!(
                err,
                "blocked: {resource_id}: unsupported {}",
                action_name(*action_kind)
            )?,
            Diagnostic::OrderingBlocked {
                resource_id,
                reason,
            } => {
                let detail = match reason {
                    OrderingBlockReason::UnsupportedActionRoles => {
                        "unsupported ordering action roles"
                    }
                    OrderingBlockReason::UnprovedPredecessor => {
                        "ordering predecessor is not in Known"
                    }
                    OrderingBlockReason::UnprovedRecordedPredecessor => {
                        "recorded ordering predecessor cannot be proved"
                    }
                    OrderingBlockReason::UnprovedTopologyPublication => {
                        "ordering topology publication cannot be proved"
                    }
                    OrderingBlockReason::Cycle => "ordering dependencies contain a cycle",
                };
                writeln!(err, "blocked: {resource_id}: {detail}")?;
            }
            Diagnostic::IdentityHandoffTopology {
                old_resource_id,
                new_resource_id,
                fact,
            } => writeln!(
                err,
                "blocked: cannot preserve {fact} for ownership handoff {old_resource_id} -> {new_resource_id}"
            )?,
            Diagnostic::UnsupportedResourceEffect {
                resource_id,
                target_path,
                effect,
            } => writeln!(
                err,
                "blocked: {resource_id}: {target_path}: {effect} planning is not implemented"
            )?,
            Diagnostic::IdentityHandoffPrecondition {
                old_resource_id,
                new_resource_id,
                target_path,
                observation: actual,
            } => writeln!(
                err,
                "conflict: {old_resource_id} -> {new_resource_id}: {target_path}: {}",
                link_observation(actual)
            )?,
            Diagnostic::RecordedOrderConflict {
                old_before,
                old_after,
                old_sources,
                proposed_before,
                proposed_after,
                proposed_sources,
                rebuild_set,
                rebuild_desired,
            } => {
                writeln!(
                    err,
                    "conflict: recorded order {old_before} -> {old_after} ({}) opposes proposed order {proposed_before} -> {proposed_after} ({})",
                    old_sources.join(", "),
                    proposed_sources.join(", ")
                )?;
                writeln!(
                    err,
                    "rebuild set: {}",
                    rebuild_set
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
                if !rebuild_desired.is_empty() {
                    writeln!(
                        err,
                        "remove these resources from Desired temporarily (recorded ID -> Desired ID for aliases): {}",
                        rebuild_desired
                            .iter()
                            .map(|(recorded, desired)| {
                                if recorded == desired {
                                    desired.to_string()
                                } else {
                                    format!("{recorded} -> {desired}")
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                    writeln!(
                        err,
                        "remove any declaration references to those resources temporarily as well"
                    )?;
                }
                writeln!(
                    err,
                    "apply stale removal under recorded order until every member of the rebuild set and its old ordering facts are gone, then restore the new declarations and run plan and apply under the new order; recover or retry any failed or uncertain removal before treating the rebuild as complete"
                )?;
            }
        }
    }
    Ok(if plan.is_executable() { 0 } else { 2 })
}

pub(super) fn query_error(error: &QueryError) -> String {
    match error {
        QueryError::ConfigurationRead { path, source } => {
            format!("cannot read configuration {path}: {source}")
        }
        QueryError::Configuration(error) => format!("invalid environment configuration: {error}"),
        QueryError::Resolution(error) => resolver_error(error),
        QueryError::State(error) => state_error(error),
        QueryError::TaskState(error) => task_state_error(error),
        QueryError::TaskRequest(error) => error.to_string(),
        QueryError::TaskOperationActive(operation_id) => {
            format!("task operation {operation_id} needs recovery or manual resolution")
        }
        QueryError::Inspection(error) => error.to_string(),
        QueryError::DirectoryLinkPlanningNotImplemented { resource_id } => {
            format!("directory-link planning is not implemented for {resource_id}")
        }
        QueryError::ConfigField(field) => format!("unsupported configuration field: {field}"),
    }
}

fn resolver_error(error: &ResolverError) -> String {
    match error {
        ResolverError::InvalidProfileSchema {
            source: ProfileParseError::UnsupportedSchema { actual, .. },
            ..
        } => schema_error(error, *actual),
        _ => error.to_string(),
    }
}

pub(super) fn state_error(error: &StateRepositoryError) -> String {
    match error {
        StateRepositoryError::InvalidState {
            source: StateDecodeError::UnsupportedSchemaVersion { actual },
            ..
        } => state_schema_error(error, *actual),
        _ => error.to_string(),
    }
}

pub(super) fn task_state_error(error: &TaskDocumentError) -> String {
    match error {
        TaskDocumentError::UnsupportedSchema { actual } => state_schema_error(error, *actual),
        _ => error.to_string(),
    }
}

fn state_schema_error(error: &impl std::fmt::Display, actual: u32) -> String {
    let message = schema_error(error, actual);
    if actual == 7 {
        format!(
            "{message}\nMigration requires a closed operation. If a schema-7 ownership handoff is stuck, preserve the state and targets and report the failure with the Loadout version."
        )
    } else {
        message
    }
}

fn schema_error(error: &impl std::fmt::Display, actual: u32) -> String {
    if (3..crate::schema_generation::CURRENT_MANAGED_GENERATION).contains(&actual) {
        format!(
            "{error}\nTo check migration, run loadout migrate --config <config-path> with the path to your environment configuration."
        )
    } else {
        error.to_string()
    }
}

pub(super) fn config_path(out: &mut impl Write, path: &Path) -> io::Result<u8> {
    writeln!(out, "{}", path.display())?;
    Ok(0)
}

pub(super) fn config_list(
    out: &mut impl Write,
    report: &ConfigurationReport,
    format: OutputFormat,
) -> io::Result<u8> {
    config_list_with_version(out, report, format, JsonVersion::CURRENT)
}

pub(super) fn config_list_with_version(
    out: &mut impl Write,
    report: &ConfigurationReport,
    format: OutputFormat,
    version: JsonVersion,
) -> io::Result<u8> {
    if format == OutputFormat::Json {
        return json::config_list(out, report, version).map(|()| 0);
    }
    writeln!(out, "configuration: {}", report.configuration_path)?;
    match &report.default_profile {
        Some(profile) => writeln!(out, "default_profile: {profile}")?,
        None => writeln!(out, "default_profile: <unset>")?,
    }
    for (store_id, path) in &report.stores {
        writeln!(out, "stores.{store_id}.type: {LOCAL_STORE_KIND}")?;
        writeln!(out, "stores.{store_id}.properties.path: {path}")?;
    }
    Ok(0)
}

pub(super) fn config_get(
    out: &mut impl Write,
    report: crate::application::queries::ConfigurationValueReport,
    field: &str,
) -> io::Result<u8> {
    writeln!(out, "configuration: {}", report.configuration_path)?;
    match report.value {
        ConfigurationValue::DefaultProfile(profile) => match profile {
            Some(profile) => writeln!(out, "default_profile: {profile}"),
            None => writeln!(out, "default_profile: <unset>"),
        },
        ConfigurationValue::StorePath(path) => writeln!(out, "{field}: {path}"),
    }?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queries::{
            InspectionKnownTask, InspectionTaskDefinition, StatusActual, StatusDesired,
            StatusReport, StatusUnavailable, TaskInspectionReport,
        },
        cli::args::InspectionOutput,
        domain::task::TaskActual,
        state::task_record::TaskKnownOrigin,
    };

    fn task_definition() -> InspectionTaskDefinition {
        InspectionTaskDefinition {
            definition_hash: format!("sha256:{}", "a".repeat(64)),
            effect_key: None,
        }
    }

    #[test]
    fn task_status_reports_unobserved_without_claiming_ownership() {
        let report = TaskInspectionReport {
            root_profile: Some(crate::domain::ids::ProfileId::parse("base").unwrap()),
            desired_error: None,
            inspection_initialization_error: None,
            file_resources: Vec::new(),
            task_resources: vec![crate::application::queries::TaskStatusResource {
                resource_id: crate::domain::ids::FullyQualifiedResourceId::parse("base/job")
                    .unwrap(),
                desired: Some(task_definition()),
                known: None,
                definitions_match: None,
                desired_actual: Some(TaskActual::Unobserved),
                known_actual: None,
            }],
            active_operation: None,
            has_unavailable_observation: true,
        };
        let mut output = Vec::new();
        assert_eq!(
            task_inspection(
                &mut output,
                &report,
                false,
                InspectionOutput::default(),
                &[]
            )
            .unwrap(),
            1
        );
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("base/job: desired-to-known: desired_only"));
        assert!(output.contains("task desired-to-actual: unavailable: unobserved"));
        assert!(!output.contains("owned"));
    }
    use crate::{
        application::queries::StatusResource,
        domain::{
            actual::{ActualFileLink, TargetObservation},
            file_link::ResolvedFileLink,
            ids::FullyQualifiedResourceId,
            known::KnownFileLink,
            paths::ResolvedPath,
        },
    };

    #[test]
    fn task_status_groups_file_task_type_conflict_by_identity() {
        let id = FullyQualifiedResourceId::parse("base/job").unwrap();
        let target =
            ResolvedPath::new(std::env::temp_dir().join("loadout-render-type-conflict")).unwrap();
        let desired = ResolvedFileLink::new(
            id.clone(),
            ResolvedPath::new(std::env::temp_dir().join("loadout-render-source")).unwrap(),
            target.clone(),
        )
        .unwrap();
        let report = TaskInspectionReport {
            root_profile: Some(crate::domain::ids::ProfileId::parse("base").unwrap()),
            desired_error: None,
            inspection_initialization_error: None,
            file_resources: vec![StatusResource {
                resource_id: id.clone(),
                desired: Some(desired.into()),
                known: None,
                actual: StatusActual::Available(
                    ActualFileLink::new(target, TargetObservation::Missing)
                        .unwrap()
                        .into(),
                ),
            }],
            task_resources: vec![crate::application::queries::TaskStatusResource {
                resource_id: id,
                desired: None,
                known: Some(InspectionKnownTask {
                    definition: task_definition(),
                    origin: TaskKnownOrigin::Execution,
                    resolution_id: None,
                }),
                definitions_match: None,
                desired_actual: None,
                known_actual: Some(TaskActual::Satisfied),
            }],
            active_operation: None,
            has_unavailable_observation: false,
        };
        let mut output = Vec::new();
        assert_eq!(
            task_inspection(
                &mut output,
                &report,
                false,
                InspectionOutput::default(),
                &[]
            )
            .unwrap(),
            0
        );
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches("base/job: desired-to-known").count(), 1);
        assert!(output.contains("file/task type conflict"));
        assert!(output.contains("file desired-to-actual"));
        assert!(output.contains("task known-to-actual"));
    }

    #[test]
    fn ordering_proof_failure_renders_without_unsupported_noop() {
        let plan = Plan::new(
            [],
            [Diagnostic::OrderingBlocked {
                resource_id: FullyQualifiedResourceId::parse("root/item").unwrap(),
                reason: OrderingBlockReason::UnprovedRecordedPredecessor,
            }],
        )
        .unwrap();
        let mut output = Vec::new();
        let mut errors = Vec::new();
        assert_eq!(
            planned(&mut output, &mut errors, &plan, &[], false, false).unwrap(),
            2
        );
        let errors = String::from_utf8(errors).unwrap();
        assert!(errors.contains("root/item: recorded ordering predecessor cannot be proved"));
        assert!(!errors.contains("unsupported noop"));
    }

    #[test]
    fn recorded_order_conflict_renders_both_sources_and_complete_rebuild_procedure() {
        let id = |value| FullyQualifiedResourceId::parse(value).unwrap();
        let conflict = Diagnostic::RecordedOrderConflict {
            old_before: id("root/a"),
            old_after: id("root/b"),
            old_sources: vec!["recorded direct root/a -> root/b".to_owned()],
            proposed_before: id("root/b"),
            proposed_after: id("root/a"),
            proposed_sources: vec!["profile=root; resource=a".to_owned()],
            rebuild_set: vec![id("root/a"), id("root/b"), id("root/c")],
            rebuild_desired: vec![(id("root/a"), id("root/a")), (id("root/b"), id("root/b"))],
        };
        let plan = Plan::new([], [conflict]).unwrap();
        let mut output = Vec::new();
        let mut errors = Vec::new();
        assert_eq!(
            planned(&mut output, &mut errors, &plan, &[], false, false).unwrap(),
            2
        );
        assert!(!String::from_utf8(output).unwrap().contains("No changes"));
        let errors = String::from_utf8(errors).unwrap();
        assert!(errors.contains("recorded order root/a -> root/b (recorded direct"));
        assert!(errors.contains("proposed order root/b -> root/a (profile=root"));
        assert!(errors.contains("rebuild set: root/a, root/b, root/c"));
        assert!(
            errors.contains(
                "until every member of the rebuild set and its old ordering facts are gone"
            )
        );
    }

    #[test]
    fn status_renders_a_desired_only_unavailable_observation_without_claiming_known_drift() {
        let temporary = std::env::temp_dir();
        let resource = ResolvedFileLink::new(
            FullyQualifiedResourceId::parse("base/item").unwrap(),
            ResolvedPath::new(temporary.join("loadout-render-source")).unwrap(),
            ResolvedPath::new(temporary.join("loadout-render-target")).unwrap(),
        )
        .unwrap();
        let report = StatusReport {
            active_operation: None,
            desired: StatusDesired::Available {
                root_profile: crate::domain::ids::ProfileId::parse("base").unwrap(),
                resources: vec![StatusResource {
                    resource_id: resource.resource_id().clone(),
                    desired: Some(resource.into()),
                    known: None,
                    actual: StatusActual::Unavailable(StatusUnavailable::InspectorInitialization),
                }],
            },
            has_unavailable_observation: true,
            inspection_initialization_error: None,
        };

        let mut output = Vec::new();
        status(&mut output, &report, InspectionOutput::default()).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("desired-to-actual: desired_target_observation: unavailable"));
        assert!(!output.contains("known-to-actual: drifted"));
    }

    #[test]
    fn status_renders_definition_changed_and_expected_known_observation_separately() {
        let temporary = std::env::temp_dir();
        let resource_id = FullyQualifiedResourceId::parse("base/item").unwrap();
        let target_path = ResolvedPath::new(temporary.join("loadout-render-target")).unwrap();
        let desired = ResolvedFileLink::new(
            resource_id.clone(),
            ResolvedPath::new(temporary.join("loadout-render-desired-source")).unwrap(),
            target_path.clone(),
        )
        .unwrap();
        let known_definition = ResolvedFileLink::new(
            resource_id.clone(),
            ResolvedPath::new(temporary.join("loadout-render-known-source")).unwrap(),
            target_path.clone(),
        )
        .unwrap();
        let known = KnownFileLink::from_resolved(&known_definition);
        let actual = ActualFileLink::new(
            target_path,
            TargetObservation::ExpectedLink {
                link_target: known.link_target().clone(),
            },
        )
        .unwrap();
        let report = StatusReport {
            active_operation: None,
            desired: StatusDesired::Available {
                root_profile: crate::domain::ids::ProfileId::parse("base").unwrap(),
                resources: vec![StatusResource {
                    resource_id,
                    desired: Some(desired.into()),
                    known: Some(known.into()),
                    actual: StatusActual::Available(actual.into()),
                }],
            },
            has_unavailable_observation: false,
            inspection_initialization_error: None,
        };

        let mut output = Vec::new();
        status(&mut output, &report, InspectionOutput::default()).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("desired-to-known: definition_changed"));
        assert!(output.contains("known-to-actual: expected_link:"));
        assert!(output.contains("expected_link"));
        assert!(!output.contains("drifted"));
    }
}
