mod inspection;
mod native_path;
mod observations;
mod plan;

pub(super) use inspection::render as inspection;
pub(super) use plan::render as plan;

use serde::Serialize;
use std::{
    borrow::Cow,
    io::{self, Write},
    path::Path,
};

use super::{DesiredListEntry, JsonVersion, KnownListEntry, LOCAL_STORE_KIND};
use crate::{
    application::queries::{ConfigurationReport, DesiredResourcesReport, ProfileListReport},
    domain::{
        desired::{ResolvedResource, ResolvedResourceOrchestration},
        directory_copy::{DirectoryCopyDefinition, KnownDirectoryCopy, ResolvedDirectoryCopy},
        file_link::LinkTarget,
        hashes::task_definition_hash,
        known::KnownResource,
        paths::ResolvedPath,
    },
    state::task_record::TaskKnownOrigin,
};

#[derive(Serialize)]
struct Report<T> {
    format_version: u8,
    #[serde(flatten)]
    body: T,
}

fn write_report(
    out: &mut impl Write,
    version: JsonVersion,
    body: impl Serialize,
) -> io::Result<()> {
    serde_json::to_writer(
        &mut *out,
        &Report {
            format_version: match version {
                JsonVersion::V1 => 1,
                JsonVersion::V2 => 2,
                JsonVersion::V3 => 3,
                JsonVersion::V4 => 4,
            },
            body,
        },
    )?;
    writeln!(out)
}

#[derive(Serialize)]
struct ReportPath<'a> {
    display: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native: Option<NativePath>,
}

#[derive(Serialize)]
struct NativePath {
    encoding: &'static str,
    hex: String,
}

impl<'a> ReportPath<'a> {
    fn new(path: &'a Path) -> Self {
        match path.to_str() {
            Some(path) => Self {
                display: Cow::Borrowed(path),
                native: None,
            },
            None => {
                let (encoding, hex) = native_path::encode(path);
                Self {
                    display: path.to_string_lossy(),
                    native: Some(NativePath { encoding, hex }),
                }
            }
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "view", rename_all = "snake_case")]
enum ListReport<'a> {
    Declarations {
        profiles: Vec<ProfileEntry<'a>>,
    },
    Desired {
        profile_id: &'a str,
        resources: Vec<DesiredEntry<'a>>,
    },
    Known {
        resources: Vec<ResourceEntry<'a>>,
    },
    Configuration {
        configuration_path: ReportPath<'a>,
        default_profile: Option<&'a str>,
        stores: Vec<StoreEntry<'a>>,
    },
}

#[derive(Serialize)]
struct ProfileEntry<'a> {
    profile_id: &'a str,
}

#[derive(Serialize)]
struct StoreEntry<'a> {
    store_id: &'a str,
    kind: &'static str,
    path: ReportPath<'a>,
}

#[derive(Serialize)]
struct ResourceEntry<'a> {
    resource_id: &'a str,
    #[serde(flatten)]
    facts: ResourceFacts<'a>,
}

#[derive(Serialize)]
struct DesiredEntry<'a> {
    #[serde(flatten)]
    resource: ResourceEntry<'a>,
    #[serde(flatten)]
    orchestration: Orchestration<'a>,
}

#[derive(Serialize)]
struct Orchestration<'a> {
    phase: Option<PhaseAssignment<'a>>,
    depends_on: Vec<Dependency<'a>>,
}

#[derive(Serialize)]
struct PhaseAssignment<'a> {
    phase_id: &'a str,
    source: &'a str,
}

#[derive(Serialize)]
struct Dependency<'a> {
    resource_id: &'a str,
    source: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResourceFacts<'a> {
    FileLink(LinkFacts<'a>),
    DirectoryLink(LinkFacts<'a>),
    FileCopy(CopyFacts<'a>),
    DirectoryCopy(CopyFacts<'a>),
    Task(TaskFacts<'a>),
}

#[derive(Serialize)]
struct LinkFacts<'a> {
    source_path: ReportPath<'a>,
    target_path: ReportPath<'a>,
    link_target: ReportPath<'a>,
}

impl<'a> LinkFacts<'a> {
    fn new(source: &'a ResolvedPath, target: &'a ResolvedPath, link: &'a LinkTarget) -> Self {
        Self {
            source_path: ReportPath::new(source.as_path()),
            target_path: ReportPath::new(target.as_path()),
            link_target: ReportPath::new(link.as_path().as_path()),
        }
    }
}

#[derive(Serialize)]
struct CopyFacts<'a> {
    source_path: ReportPath<'a>,
    target_path: ReportPath<'a>,
    content_fingerprint: &'a str,
}

impl<'a> CopyFacts<'a> {
    fn new(
        source: &'a ResolvedPath,
        target: &'a ResolvedPath,
        content_fingerprint: &'a str,
    ) -> Self {
        Self {
            source_path: ReportPath::new(source.as_path()),
            target_path: ReportPath::new(target.as_path()),
            content_fingerprint,
        }
    }
}

#[derive(Serialize)]
struct TaskFacts<'a> {
    definition_hash: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effect_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<TaskOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution_id: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum TaskOrigin {
    Execution,
    ManualResolution,
    Adoption,
}

impl From<TaskKnownOrigin> for TaskOrigin {
    fn from(origin: TaskKnownOrigin) -> Self {
        match origin {
            TaskKnownOrigin::Execution => Self::Execution,
            TaskKnownOrigin::ManualResolution => Self::ManualResolution,
            TaskKnownOrigin::Adoption => Self::Adoption,
        }
    }
}

impl<'a> From<&'a ResolvedResource> for ResourceFacts<'a> {
    fn from(resource: &'a ResolvedResource) -> Self {
        match resource {
            ResolvedResource::FileLink(file) => Self::FileLink(LinkFacts::new(
                file.source_path(),
                file.target_path(),
                file.link_target(),
            )),
            ResolvedResource::DirectoryLink(directory) => Self::DirectoryLink(LinkFacts::new(
                directory.source_path(),
                directory.target_path(),
                directory.link_target(),
            )),
            ResolvedResource::FileCopy(file) => Self::FileCopy(CopyFacts::new(
                file.source_path(),
                file.target_path(),
                file.source_content_fingerprint().as_str(),
            )),
            ResolvedResource::Task(task) => Self::Task(TaskFacts {
                definition_hash: Cow::Owned(task_definition_hash(task).as_str().to_owned()),
                effect_key: task.effect_key(),
                origin: None,
                resolution_id: None,
            }),
        }
    }
}

impl<'a> From<&KnownListEntry<'a>> for ResourceFacts<'a> {
    fn from(entry: &KnownListEntry<'a>) -> Self {
        match entry {
            KnownListEntry::File(KnownResource::FileLink(file)) => Self::FileLink(LinkFacts::new(
                file.source_path(),
                file.target_path(),
                file.link_target(),
            )),
            KnownListEntry::File(KnownResource::DirectoryLink(directory)) => {
                Self::DirectoryLink(LinkFacts::new(
                    directory.source_path(),
                    directory.target_path(),
                    directory.link_target(),
                ))
            }
            KnownListEntry::File(KnownResource::FileCopy(file)) => Self::FileCopy(CopyFacts::new(
                file.source_path(),
                file.target_path(),
                file.content_fingerprint().as_str(),
            )),
            KnownListEntry::DirectoryCopy(resource) => Self::from(*resource),
            KnownListEntry::Task { task, .. } => Self::Task(TaskFacts {
                definition_hash: Cow::Borrowed(&task.definition_hash),
                effect_key: task.effect.effect_key.as_deref(),
                origin: Some(task.effect.origin.into()),
                resolution_id: task.effect.resolution_id.as_deref(),
            }),
        }
    }
}

impl<'a> DesiredEntry<'a> {
    fn new(
        resource: &DesiredListEntry<'a>,
        orchestration: &'a ResolvedResourceOrchestration,
    ) -> Self {
        Self {
            resource: ResourceEntry {
                resource_id: resource.resource_id().as_str(),
                facts: match resource {
                    DesiredListEntry::Existing(resource) => ResourceFacts::from(*resource),
                    DesiredListEntry::DirectoryCopy(resource) => ResourceFacts::from(*resource),
                },
            },
            orchestration: orchestration.into(),
        }
    }
}

impl<'a> ResourceFacts<'a> {
    fn directory_copy(definition: &'a DirectoryCopyDefinition, fingerprint: &'a str) -> Self {
        Self::DirectoryCopy(CopyFacts::new(
            &definition.source_path,
            &definition.target_path,
            fingerprint,
        ))
    }
}

impl<'a> From<&'a ResolvedDirectoryCopy> for ResourceFacts<'a> {
    fn from(resource: &'a ResolvedDirectoryCopy) -> Self {
        Self::directory_copy(
            &resource.definition,
            resource.source_tree.fingerprint().as_str(),
        )
    }
}

impl<'a> From<&'a KnownDirectoryCopy> for ResourceFacts<'a> {
    fn from(resource: &'a KnownDirectoryCopy) -> Self {
        Self::directory_copy(
            &resource.definition,
            resource.applied_tree.fingerprint().as_str(),
        )
    }
}

impl<'a> From<&'a ResolvedResourceOrchestration> for Orchestration<'a> {
    fn from(orchestration: &'a ResolvedResourceOrchestration) -> Self {
        Self {
            phase: orchestration.stage().map(|phase_id| PhaseAssignment {
                phase_id,
                source: orchestration
                    .stage_source()
                    .expect("resolved phase has a source"),
            }),
            depends_on: orchestration
                .dependency_sources()
                .iter()
                .map(|(id, source)| Dependency {
                    resource_id: id.as_str(),
                    source,
                })
                .collect(),
        }
    }
}

pub(super) fn profile_list(
    out: &mut impl Write,
    report: &ProfileListReport,
    version: JsonVersion,
) -> io::Result<()> {
    let profiles = report
        .profiles
        .iter()
        .map(|profile| ProfileEntry {
            profile_id: profile.id().as_str(),
        })
        .collect();
    write_report(out, version, ListReport::Declarations { profiles })
}

pub(super) fn desired_resources(
    out: &mut impl Write,
    report: &DesiredResourcesReport,
    entries: &[DesiredListEntry<'_>],
    version: JsonVersion,
) -> io::Result<()> {
    let resources = entries
        .iter()
        .map(|resource| {
            let id = resource.resource_id();
            let index = report
                .orchestration
                .binary_search_by(|facts| facts.resource_id().cmp(id))
                .expect("each resolved resource has orchestration facts");
            DesiredEntry::new(resource, &report.orchestration[index])
        })
        .collect();
    write_report(
        out,
        version,
        ListReport::Desired {
            profile_id: report.root_profile.as_str(),
            resources,
        },
    )
}

pub(super) fn known_resources(
    out: &mut impl Write,
    entries: &[KnownListEntry<'_>],
    version: JsonVersion,
) -> io::Result<()> {
    let resources = entries
        .iter()
        .map(|entry| ResourceEntry {
            resource_id: entry.resource_id(),
            facts: entry.into(),
        })
        .collect();
    write_report(out, version, ListReport::Known { resources })
}

pub(super) fn config_list(
    out: &mut impl Write,
    report: &ConfigurationReport,
    version: JsonVersion,
) -> io::Result<()> {
    let stores = report
        .stores
        .iter()
        .map(|(id, path)| StoreEntry {
            store_id: id,
            kind: LOCAL_STORE_KIND,
            path: ReportPath::new(path.as_path()),
        })
        .collect();
    write_report(
        out,
        version,
        ListReport::Configuration {
            configuration_path: ReportPath::new(report.configuration_path.as_path()),
            default_profile: report.default_profile.as_deref(),
            stores,
        },
    )
}
