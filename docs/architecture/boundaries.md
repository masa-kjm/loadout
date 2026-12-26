# Architecture Boundaries

## Purpose

These boundaries keep safety decisions in one place and prevent the command layer, resource implementations, and persistence code from making incompatible decisions.
They apply to every implementation, including tests, authoring commands, inspection commands, and future resource types.

## Decision Ownership

| Concern | Owner | Other layers must not do |
| --- | --- | --- |
| Command parsing, confirmation, formatting, and exit status | Command adapter | Reimplement lifecycle, ownership, filesystem policy, or migration eligibility/publication decisions. |
| Declaration parsing, typed parameter binding, instance composition, path binding, effective phase membership, direct-dependency normalization, diagnostic provenance, and semantic validation | Resolver and validator | Inspect target state, mutate the filesystem, write state, or decode a legacy migration DTO. |
| Target and parent observation, and approved task process observation | Actual state inspector | Treat an observation as durable ownership or decide approval storage. |
| Desired/Known/Actual classification, action selection, compact phase reachability, recorded-order conflict proof, conservative rebuild set, and topology authority selection | Planner | Perform I/O, mutate state, invoke commands, or print. |
| Immediate precondition recheck, filesystem mutation or recorded task launch, and post-condition verification | Executor | Create an unplanned action or reclassify an action after planning. |
| State lock, operation progress, Known state, and atomic commit | State repository | Delegate authoritative state writes to command or resource code. |
| Older-generation parsing, route registration, complete-inventory validation, compatibility proof, representable conversion, confirmed-snapshot comparison, and migration-only publication decisions | Migration facade, separate internal state/profile responsibilities, and private adjacent-generation routes | Be imported or invoked by normal declaration, state, resolver, planner, executor, or inspection paths. |
| Platform-specific path and filesystem primitives | Filesystem implementation | Decide ownership, desired state, or user-visible policy. |
| Read-only inspection report assembly | Inspection query | Plan, recover, mutate state, acquire the apply lock, or infer ownership from a target match. |

## Planning and Execution

The planner is a pure decision boundary:

```text
Resolved Desired + Known + Actual -> Plan
```

The executor is an effect boundary:

```text
Resource Execution Plan + verified execution context -> effects + verification result
```

The executor must execute only actions present in the Plan.
It may reject an action when its immediate safety recheck fails, but it must not silently convert a rejected action into another action.
For example, a planned create must not become a replacement because an unexpected target appeared after planning.

The planner alone classifies action roles, applies the closed role-legality table, constructs compact barriers and direct edges, chooses a deterministic schedule, and selects exact topology authority and delta facts. The executor follows the recorded schedule without replanning or interpreting dependency policy. The state repository validates and atomically commits only the selected, post-condition-authorized delta; it must not infer, add, merge, reorder, or transfer topology facts.

## Ownership and Removal

Known state alone never authorizes a destructive filesystem action.
For each resource effect, removal or replacement is permitted only when both conditions hold:

1. Known state records Loadout's effect-specific ownership evidence for the resource.
2. Actual inspection confirms that exact expected effect.

Any missing proof, wrong link, regular file, directory, unsafe target-parent path, or other unexpected entry is a conflict or safety failure.
The executor must reject that observed condition before the next mutation step. The [external filesystem concurrency contract](../specs/file-link.md#external-filesystem-concurrency) limits this protection: a later substituted unmanaged entry can be removed or replaced, and post-observations may be indistinguishable from success.

The [File Links](../specs/file-link.md) and [File Copies](../specs/file-copy.md) specifications define effect-specific ownership and mutation proof.
Tasks use an author-backed command contract instead of file-effect ownership proof. Their Known records and `satisfied` observations do not prove exclusive ownership or external-effect absence. [Tasks](../specs/task.md) defines their approval, repeatability, removal, and uncertainty rules; Loadout does not isolate task commands or roll back their effects.

Loadout has no forceful takeover of an unmanaged target.
Explicit transfer-of-ownership behavior, if ever introduced, requires its own specification and confirmation contract.

## Filesystem Mutation

A new planned filesystem mutation requires a fresh executable plan and preflight checks. Recovery may perform only cleanup authorized by an exact recorded temporary predicate and the applicable safety guard under [State and Recovery](../specs/state-and-recovery.md#failure-and-recovery).
The executor must revalidate applicable source, containment, parent safety, target kind, temporary and action-specific ownership predicates immediately before each mutation step. Retained directory handles bind directory objects, not uninterrupted physical containment or association with declared paths. Required path association must be checked at recheck and post-observation boundaries; a handle-local result alone cannot establish success at a different declared path. The state lock does not exclude external filesystem writers.

Path validation must account for symlinks on Unix and symlinks, junctions, reparse points, and case behavior on Windows.
A lexical path check is not containment proof.
Shared path safety belongs to [File Links](../specs/file-link.md). [Directory Copies](../specs/directory-copy.md) specifies whole-tree observations and mutations.

The executor must address only the resolved target and exact recorded temporary named by the action. For Directory Copy it stages only planned manifest entries and deletes only entries in the freshly rechecked, authorized removal inventory. The resolver collects lexical claims, the inspector and executor establish physical facts, and the executor enforces [Directory Copy disjointness](../specs/lifecycle.md#mutation-safety-context) immediately before each affected file-effect mutation, including both rename operands and eligible recovery cleanup. This addressing constraint does not promise protection against external substitution or parent movement after the last recheck.
Loadout's file-resource executor must not write to Loadout control files, state files, lock files, profiles, or store contents as a side effect of materializing a resource. Task commands are author-defined processes and may have effects outside this control; the task author bears responsibility for their behavior.

## Authoring Boundary

An authoring command is outside the Desired/Known/Actual lifecycle and must not use that status to authorize a control-file write.
It has its own explicit filesystem, collision, durability, and failure-after-effects contract.

`init`, `config use`, `config set`, and `migrate` are authoring commands.
`init` may create a complete, previously absent `.loadout` bundle in the current directory, but it must not edit an existing control file, initialize version control, modify native assets, acquire the state lock, or write state.
`config use` may change only the machine-local runtime selection, and `config set` may change only the one portable configuration field authorized by the Configuration Authoring specification.
Neither command may acquire the state lock, write state, mutate a store or resource target, or authorize ownership adoption.
`migrate` is one public command.
The facade owns complete-inventory planning, confirmed-snapshot comparison, and sequencing of separate internal state and profile migration responsibilities.
The state responsibility alone uses the state repository's narrow exclusive-lock and migration-publication interfaces without entering lifecycle recovery or mutation.
The profile responsibility owns profile validation, safe publication, and resumption.
The command adapter obtains facade presentation, invokes facade execution once after confirmation or `--yes` acceptance, and renders the structured outcome.
It must not parse a legacy document, discover an inventory, decide profile/state eligibility, inspect an active operation, compare inventory snapshots, acquire a state lock, construct a conversion candidate, or publish a document.
The migration facade is the only migration capability visible outside its private module; its request, presentation, and outcome values are data-only and cannot carry a legacy DTO, parsed document, inventory iterator, conversion candidate, lock or transaction guard, path handle, writer, or publication capability.
Each supported adjacent-generation route is a private named unit beneath that boundary.
Generation 3→4, 4→5, 5→6, and 6→7 routes contain their legacy DTOs, parsing, validation, conversion, and route-specific tests, and the facade is their sole stable edge.
Adding a generation requires state and profile routes with explicit facade registration; retiring a route removes both its registration and unit after its documented support window.
An unsupported route fails at facade selection, and neither route addition nor retirement creates a normal compatibility reader or exposes route-private APIs.
All lifecycle commands, resource implementations, and the state repository remain forbidden from writing portable Loadout control files. The explicit task-observe approval writer alone may atomically create or update machine-local `loadout.yaml` after a permanent-permission choice; this is not a resource effect or state-repository write.

## Inspection Boundary

Inspection commands are query boundaries, not reduced forms of `apply`.
They may load only the inputs their command contract names, and they must use the canonical declaration loader, resolver, state decoder, and no-follow inspector for those inputs.
They must not create an alternative parser, path normalization rule, ownership model, or target observation model for presentation.

`status` may compare a selected Resolved Desired set, Known state, and Actual observations, but it does not produce a Plan or select an action.
Desired and Known records associate only through their fully qualified resource ID and recorded typed definition facts; a shared target path, matching link, or matching source path never establishes ownership or adoption.

Inspection commands MUST NOT acquire the apply lock; reconcile, close, or modify an active operation; create a state directory, operation record, state or target temporary entry, or target parent; write state or portable configuration; or mutate a source, store, or target. `status` and `diff` may use the explicit task-observe approval writer for machine-local runtime configuration and its safe parent only. An approved observe process may have author-controlled effects, distinct from Loadout's own writes.
An active operation is reportable state for the commands whose contract reads it, including `status` and `diff`.
Reporting it does not authorize recovery.

## Adoption Boundary

The [adoption command](../specs/adoption.md) coordinates canonical resolution, no-follow inspection, approved task observation, and pure batch and topology decisions. The CLI presents the validated proposal and obtains observe permission and adoption confirmation separately. The application holds a repository lock session through confirmation and fresh verification. The repository validates the exact Known additions and authorized topology transition and publishes one complete state. Adoption records no active operation or Plan action and grants no execution authority to the CLI.

## Managed Task Update Boundary

The [update command](../specs/update.md) uses a pure planner for candidate eligibility, prerequisite reachability, and execution order. Its application holds the state lock during confirmation and execution and uses the normal observation and task runner boundaries. The repository validates update records and commits progress with exact Known and applied topology retention. Ordinary apply alone owns automatic recovery of a prior update.

## State and Failure Boundaries

The state repository is the only authority that writes durable Known state.
The executor must not make a successful mutation appear managed until its post-condition has been verified.

Apply records the complete operation graph and durable progress before a resource mutation and commits Known state only after verification. If execution stops, a resource without a confirmed post-condition is uncertain rather than successful. It records dependency skips only for actions reachable from an unsatisfied or non-success terminal predecessor, and global-abort skips for all other unstarted actions. Recovery classifies the durable operation only from its recorded facts and required current observations. A later apply recovers first and creates a fresh plan; it does not resume, reinterpret, or derive old ordering from changed declarations.
The [append-only handoff recovery rule](../specs/state-and-recovery.md#append-only-handoff-recovery) authorizes a pure recovery decision to verify an exact recorded member substitution for a specific affected record. The repository validates and publishes its complete terminal state atomically.
For task actions, ordinary apply collects required observe permission before old-operation recovery. A durable verified outcome needing no new observation may commit without new permission. Task launch attempt and verified outcome are separate durable facts; a lost exit result is not reconstructed from a later observation. Manual task resolution is a state-repository update from an explicit user judgment, not an executor success or general state repair.

Loadout does not promise rollback of already verified resource actions.
Failure cleanup may remove only an exact recorded temporary file or tree whose action-specific removal predicates and applicable disjointness checks hold.

## Schema-Version Boundary

Every persisted control document has a schema version that identifies its structural and behavioral contract.
A command must reject an unsupported version before an inspection, planning decision, or durable-state mutation relies on that document's contents.
A command need not read or validate a persisted control document that its operation does not depend on.
It must not ignore unknown ordering, ownership, recovery, or resource-effect data in order to continue.

Normal lifecycle, validation, dry-run, and inspection deliberately provide no older-schema compatibility reader. They reject every unsupported version rather than transforming it during validation, planning, application, recovery, or inspection. Only the dedicated migration module may parse a supported legacy document, and it is reachable only through the confirmed authoring command specified by [Migration](../specs/migration.md).

## Diagnostics and Errors

Core layers return structured diagnostics and errors.
Only the command adapter formats them for a terminal or maps them to an exit status.

A blocking diagnostic prevents the next mutation. Whole-Plan preflight rejection prevents new operation creation and new target mutation, but does not undo prior recovery effects. A failed execution recheck after an earlier step or action preserves those effects for classification rather than claiming the whole apply made no mutation.
An error after a mutation is reported together with the durable operation status needed for a later recovery attempt.

If a dry-run mode is exposed, it must not create state directories, acquire a mutating lock, write state, write operation records, create temporary files in managed paths, or mutate resource targets or stores. An explicit permanent task-observe approval may update only machine-local runtime configuration before approved observation.

## Extension Boundary

Future resource types must use the same ownership, inspection, planning, execution, verification, diagnostics, and state boundaries.
They may not add a shortcut from command code to filesystem mutation or from a resource handler to durable state.

The architecture does not require an abstraction for an unimplemented resource type.
