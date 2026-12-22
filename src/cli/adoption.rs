use std::io::{self, BufRead, Write};

use super::args::AdoptCommand;
use super::task_observe::{ScopeNotice, authorize_requests};
use crate::application::adoption::{AdoptionError, AdoptionSession, ConfirmableAdoption};
use crate::domain::ids::FullyQualifiedResourceId;
use crate::domain::known::{AppliedBarrier, KnownResource};
use crate::loader::MachinePaths;
use crate::planner::adoption::AdoptionEffect;
use crate::state::repository::{CommitFailureEffect, StateRepositoryError};
use crate::state::task_document::AdoptionStateError;
use crate::state::task_record::TaskRemovalModeRecord;

pub(super) fn nonterminal(err: &mut impl Write) -> io::Result<u8> {
    writeln!(
        err,
        "adoption rejected: both standard input and standard error must be terminals"
    )?;
    Ok(2)
}

pub(super) fn run(
    command: &AdoptCommand,
    machine: &MachinePaths,
    input: &mut impl BufRead,
    interactive: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<u8> {
    if !interactive {
        return nonterminal(err);
    }
    let ids = match command
        .resource_ids
        .iter()
        .map(|id| FullyQualifiedResourceId::parse(id))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(ids) => ids,
        Err(error) => return render_error(err, AdoptionError::Rejected(error.to_string())),
    };
    let context = match machine.select(command.config.as_deref()) {
        Ok(context) => context,
        Err(error) => return super::load_error(err, error),
    };
    let session = match AdoptionSession::prepare(&context, &ids) {
        Ok(session) => session,
        Err(error) => return render_error(err, error),
    };
    let approvals = match authorize_requests(
        &machine.runtime_directory.as_path().join("loadout.yaml"),
        session.required_observes(),
        command.allow_observe,
        interactive,
        ScopeNotice::ForAllRequests,
        input,
        err,
    ) {
        Ok(approvals) => approvals,
        Err(error) => {
            writeln!(err, "cannot authorize task observations: {error}")?;
            return Ok(1);
        }
    };
    let mut observations = Vec::new();
    let proposal = session.propose(&approvals, &mut |id, source, observation| {
        observations.push(super::task_observe::ObservationSummary::new(
            id,
            source,
            &observation,
        ));
    });
    for observation in &observations {
        observation.render_text(err)?;
    }
    let proposal = match proposal {
        Ok(proposal) => proposal,
        Err(error) => return render_error(err, error),
    };
    render_proposal(out, &proposal)?;
    out.flush()?;
    write!(err, "Adopt these resources? [y/N] ")?;
    err.flush()?;
    let mut response = String::new();
    input.read_line(&mut response)?;
    if !matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        writeln!(err, "adoption cancelled: confirmation not granted")?;
        return Ok(2);
    }

    observations.clear();
    let outcome = proposal.commit(
        &approvals,
        || machine.select(command.config.as_deref()),
        &mut |id, source, observation| {
            observations.push(super::task_observe::ObservationSummary::new(
                id,
                source,
                &observation,
            ));
        },
    );
    for observation in &observations {
        observation.render_text(err)?;
    }
    match outcome {
        Ok(count) => {
            writeln!(out, "adopted {count} resource(s)")?;
            Ok(0)
        }
        Err(error) => render_error(err, error),
    }
}

fn render_proposal(out: &mut impl Write, adoption: &ConfirmableAdoption<'_>) -> io::Result<()> {
    let proposal = adoption.proposal();
    writeln!(out, "Resources to register as Known:")?;
    for addition in proposal.additions() {
        let id = addition.resource_id();
        match addition {
            AdoptionEffect::File(KnownResource::FileLink(link)) => writeln!(
                out,
                "  {id} | file link {} -> {}",
                link.target_path(),
                link.link_target(),
            )?,
            AdoptionEffect::File(KnownResource::FileCopy(copy)) => writeln!(
                out,
                "  {id} | file copy {} -> {} | {}",
                copy.source_path(),
                copy.target_path(),
                copy.content_fingerprint().as_str(),
            )?,
            AdoptionEffect::File(KnownResource::DirectoryLink(link)) => writeln!(
                out,
                "  {id} | directory link {} -> {}",
                link.target_path(),
                link.link_target(),
            )?,
            AdoptionEffect::DirectoryCopy(tree) => writeln!(
                out,
                "  {id} | directory copy {} -> {} | {}",
                tree.definition.source_path,
                tree.definition.target_path,
                tree.applied_tree.fingerprint().as_str(),
            )?,
            AdoptionEffect::Task(id) => {
                let member = &adoption.tasks()[id];
                let removal = match member.effect.removal {
                    TaskRemovalModeRecord::Persistent => "persistent; withdrawal releases Known",
                    TaskRemovalModeRecord::Remove => "withdrawal may execute the declared remove",
                };
                writeln!(
                    out,
                    "  {id} | task | effect key {} | artifact {} | {removal}",
                    member.effect.effect_key.as_deref().unwrap_or("(none)"),
                    member.effect.artifact.hash
                )?;
            }
        }
    }
    writeln!(out, "Applied lifecycle topology changes:")?;
    let mut changed = false;
    for (_, delta) in proposal.topology_steps() {
        for (scope, edges) in [
            ("current", &delta.add_current_direct),
            ("historical", &delta.add_historical_direct),
        ] {
            for edge in edges {
                changed = true;
                writeln!(out, "  add {scope} dependency {} -> {}", edge.from, edge.to)?;
            }
        }
        for (scope, barriers, advances) in [
            (
                "current",
                &delta.add_current_barriers,
                &delta.advance_current_barriers,
            ),
            (
                "historical",
                &delta.add_historical_barriers,
                &delta.advance_historical_barriers,
            ),
        ] {
            for barrier in barriers {
                changed = true;
                write!(out, "  add {scope} stage ")?;
                render_barrier(out, barrier)?;
            }
            for advance in advances {
                changed = true;
                write!(out, "  advance {scope} stage from ")?;
                render_barrier(out, &advance.before)?;
                write!(out, "    to ")?;
                render_barrier(out, &advance.after)?;
            }
        }
    }
    if !changed {
        writeln!(out, "  none")?;
    }
    writeln!(
        out,
        "Adoption registers the effects as they are. Subsequent lifecycle operations may update or remove them, including when they leave Desired."
    )?;
    if !adoption.tasks().is_empty() {
        writeln!(
            out,
            "For tasks, observe cannot establish exclusive ownership, effect provenance, or removal safety. Observe commands can have author-controlled effects."
        )?;
    }
    Ok(())
}

fn render_barrier(out: &mut impl Write, barrier: &AppliedBarrier) -> io::Result<()> {
    let members = barrier
        .members
        .iter()
        .map(FullyQualifiedResourceId::as_str)
        .collect::<Vec<_>>();
    writeln!(
        out,
        "{} | after [{}] | members [{}]",
        barrier.id,
        barrier.after.join(", "),
        members.join(", ")
    )
}

fn render_error(err: &mut impl Write, error: AdoptionError) -> io::Result<u8> {
    use AdoptionStateError as State;
    match error {
        AdoptionError::State(State::Publication(StateRepositoryError::Commit(error)))
            if error.effect() == CommitFailureEffect::ReplacedDurabilityUnconfirmed =>
        {
            writeln!(
                err,
                "adoption published the complete batch, but durability could not be confirmed: {error}"
            )?;
            return Ok(1);
        }
        AdoptionError::State(State::Publication(error)) => {
            writeln!(
                err,
                "adoption state publication failed; previous Known and topology remain authoritative: {error}"
            )?;
            return Ok(1);
        }
        AdoptionError::State(State::Lock(error))
            if !matches!(error, StateRepositoryError::LockContended { .. }) =>
        {
            writeln!(
                err,
                "adoption could not acquire the lifecycle lock: {error}"
            )?;
            return Ok(1);
        }
        AdoptionError::ArtifactPublication(error) => {
            writeln!(err, "adoption artifact publication failed: {error}")?;
            return Ok(1);
        }
        error => {
            let reason = match error {
                AdoptionError::State(State::Lock(error) | State::Read(error)) => error.to_string(),
                AdoptionError::State(State::Invalid(error)) => error.to_string(),
                AdoptionError::State(State::ActiveOperation) => {
                    "an active operation exists".to_owned()
                }
                AdoptionError::State(State::Changed) => {
                    "state changed while adoption was pending".to_owned()
                }
                AdoptionError::Input(error) => super::render::query_error(&error),
                AdoptionError::Claim(issue) => format!(
                    "{} has an overlapping or unproved path claim at {} against {} ({:?})",
                    issue.file.resource_id,
                    issue.file.path,
                    issue.other.display(),
                    issue.kind
                ),
                AdoptionError::Rejected(message) => message,
                AdoptionError::Changed => "the confirmed adoption premises changed".to_owned(),
                AdoptionError::SelectionChanged => {
                    "the environment configuration selection changed".to_owned()
                }
                AdoptionError::SelectionUnavailable(error) => {
                    format!("cannot recheck the environment configuration selection: {error}")
                }
                AdoptionError::State(State::Publication(_))
                | AdoptionError::ArtifactPublication(_) => unreachable!(),
            };
            writeln!(err, "adoption rejected: {reason}")?;
        }
    }
    Ok(2)
}

#[cfg(all(test, unix))]
mod tests;
