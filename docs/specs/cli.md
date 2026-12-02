# CLI Specification

## Scope

This specification defines the complete command surface.
Commands not listed here are not part of current version.

The CLI parses input, presents diagnostics and plans, obtains confirmation, and maps outcomes to exit status.
It does not make ownership, planner, filesystem, or state decisions outside the lifecycle.

## Help and Version

```text
loadout --help
loadout help [<command>]
loadout <command> --help
loadout --version
```

The help forms write a human-readable command summary to standard output and exit with status `0`.
They do not read configuration, profiles, stores, targets, state, or runtime locations, and they perform no mutation.
Help wording and layout are not machine-readable contracts.

`--version` writes `loadout <package-version>` followed by a newline to standard output and exits with status `0`.
It performs no configuration, state, or filesystem access.

## Declaration-Selection Options

The commands that operate on portable declarations accept:

```text
--config <path>
```

It selects the portable environment configuration as defined by [Configuration](configuration.md).
When omitted, Loadout uses `loadout.yaml` or the platform default configuration path.

For `status`, `validate`, `plan`, `apply`, and desired-resource inspection, the optional positional `<profile-id>` selects exactly one discovered root profile.
It is a profile ID, not a file path.

These commands do not accept `--profile`.
More than one positional profile ID is an input error.

`diff` and Known-resource inspection have no declaration-selection options because they inspect the platform state repository rather than a portable desired state.

## Commands

### `loadout init`

```text
loadout init [--dry-run]
```

`init` creates an initial portable environment bundle in the current working directory without modifying machine-local runtime configuration.
It is an authoring command, not a lifecycle command, and its complete creation, collision, durability, dry-run, and exit-status contract is defined by [Initialization](init.md).

### `loadout config`

```text
loadout config path [--config <path> | --system]
loadout config list [--config <path>]
loadout config get [--config <path>] <field>
loadout config use <path> [--yes]
loadout config set [--config <path>] <field> <value> [--yes]
```

These are configuration inspection and authoring commands, not lifecycle commands.
Their selection rules, typed field model, confirmation, publication, failure aftermath, and non-goals are defined by [Configuration Authoring](config-authoring.md).

### `loadout migrate`

```text
loadout migrate --config <path> [--to-schema <N>] [--yes]
```

This single explicit authoring command migrates state and profiles together.
`--to-schema` selects managed-document generation 4, 5, 6, or 7 and defaults to the binary's latest generation, 7.
It does not select a release version or change runtime or environment configuration schemas.
The former `migrate state` and `migrate profiles` forms are argument errors that identify the new syntax and change no document.
Before confirmation it presents all discovered documents, their current and target generations, routes or no-change status, the write set, and whether normal commands can use the completed inventory.
`--yes` is required non-interactively and bypasses only confirmation.
Complete-inventory validation, confirmed-snapshot comparison, state-before-profiles order, partial completion, and failure aftermath are defined by [Migration](migration.md).

### `loadout validate`

```text
loadout validate [--config <path>] [<profile-id>]
```

With a positional profile ID, this command validates that root profile and its include closure.
Without a profile ID, it validates the environment configuration's required `default_profile` and its include closure. It does not resolve every discovered profile as a root. All discovered documents receive declaration parsing; selected-root semantic validation is separate. A profile requiring parent phase assignment is not silently accepted as a root. `--all` is an argument error with status `2` and no target, state, or control-file mutation.

The command performs parsing, resolution, and static validation.
It may inspect configuration files and store-source entry kinds, but it MUST NOT inspect a resource target, acquire the state lock, write state, or mutate the filesystem.
It does not read state or an active operation; a task record present only in state is outside this command's read set.
It never launches task observe, requests approval, or writes runtime configuration.

### `loadout diff`

```text
loadout diff [--allow-observe]
```

`diff` reports drift between Known state and Actual state for every resource recorded in the platform state repository.
It reads `loadout.yaml` only to check task observation approvals. It does not select an environment configuration, read a profile or local store, or accept `--config` or a positional profile option. An old task observe uses the environment configuration ID retained in Known, even if runtime now selects another path.

For each Known `file_link` resource, `diff` performs the no-follow target and parent observation required by [File Links](file-link.md).
It reports whether the target is the expected link, missing, another link, another entry kind, or unreachable through a safe parent path.
For each Known `file_copy` resource, `diff` performs the effect-specific no-follow target and parent observation required by [File Copies](file-copy.md).
It reports `expected_copy`, `missing`, `other_regular_file`, `other_entry`, `unsafe_path`, or `unavailable`; an `expected_copy` report means only that the recorded applied fingerprint matches the current target bytes.
For each Known `directory_link` resource, `diff` performs the effect-specific no-follow target and parent observation required by [Directory Links](directory-link.md#typed-actual-and-known-effects).
It reports `expected_directory_link`, `missing`, `other_link`, `other_entry`, `unsafe_path`, or `unavailable` without following the final link or its referent.
It also reports any active operation and each action with `pending`, `running`, or `uncertain` status.
For task Known, it reports typed satisfied, unsatisfied, unobserved, or inspection-error results after the [task approval flow](task.md#command-and-outcome-boundaries).

`diff` does not produce an executable Plan, plan a repair, reconcile an operation, acquire the exclusive state lock, write state, create a state or target directory, or mutate a target. Only an explicit permanent task-observe approval choice may create the machine-local runtime parent directory and file.
An absent state file represents an empty Known set and produces a successful empty report.
An observable unsafe path or unexpected entry is a reportable result with status `0`.
If an effect-specific observation cannot be established, `diff` reports that resource as `unavailable`, reports independently completed resources and active-operation facts, and returns status `1`. It makes no state, target, or store mutation; the explicit permanent-approval runtime update remains the sole Loadout write exception.

### `loadout status`

```text
loadout status [--config <path>] [<profile-id>] [--allow-observe]
```

`status` reports the selected profile's Desired state, Known state, and safe Actual observations without producing an executable Plan.
It also reports an active operation without reconciling it.
Its complete input, comparison, observation, partial-report, and no-mutation contract is defined by [Inspection](inspection.md).

### `loadout profile`

```text
loadout profile list [--config <path>]
loadout profile show [--config <path>] <profile-id>
```

These commands inspect discovered portable profile declarations.
They do not resolve a root profile, inspect a source or target, read state, or report an active operation.
Their complete contract is defined by [Inspection](inspection.md).

### `loadout resource`

```text
loadout resource list [--config <path>] [<profile-id>]
loadout resource show [--config <path>] [<profile-id>] <resource-id>
loadout resource list --known
loadout resource show --known <resource-id>
```

Without `--known`, these commands inspect one selected root profile's Resolved Desired resources.
With `--known`, they inspect only validated Known records and do not accept `--config` or a profile ID.
They do not inspect a target or report an active operation.
Their complete contract is defined by [Inspection](inspection.md).

### `loadout plan`

```text
loadout plan [--config <path>] [<profile-id>] [--allow-observe] [--verbose]
```

The command resolves the selected root profile, loads Known state, inspects relevant targets, and produces a Plan.
Without a positional profile ID, the environment configuration MUST provide `default_profile`.

`plan` performs no state, target, or store mutation. It may update only the runtime file on an explicit permanent task-observe approval choice.
It does not acquire the exclusive state lock, write state, create an operation record, create a state or target directory, or alter a target. Only an explicit permanent task-observe approval choice may create the machine-local runtime parent directory and file.

### `loadout apply`

```text
loadout apply [--config <path>] [<profile-id>] [--yes] [--dry-run] [--allow-observe] [--show-task-output] [--verbose]
```

Without a positional profile ID, the environment configuration MUST provide `default_profile`.
Apply always generates a fresh plan; it never accepts a previously displayed plan as input.
Before recovery of an old operation, normal apply gathers task-observe approvals required for that recovery and the new command. Missing approval stops recovery and new work. A durable verified-outcome commit needing no new observe needs no new approval. Approval for fresh planning uses the Known effects that durable task outcomes will add, replace, or remove during recovery. Approved recovery precedes fresh planning and preflight. `--allow-observe` grants only listed observations for this invocation; `--yes` confirms only Plan execution. `--show-task-output` explicitly prints bounded captured output and does not sanitize secrets.

After successful preflight, a normal apply displays the executable Plan before mutation.
When standard input and standard error are terminals, it asks for confirmation and proceeds only after an affirmative response.
When the session is non-interactive, `--yes` is REQUIRED; otherwise apply fails without new target mutation or a new operation record. Permitted recovery effects may precede confirmation.

`--yes` does not bypass conflicts, ownership checks, preflight, path safety, or post-condition verification.

`--dry-run` performs the dry-run lifecycle defined by [Lifecycle](lifecycle.md).
It does not ask for confirmation, and `--yes` has no effect with it.
It may update only the runtime file after an explicit permanent task-observe approval choice.

### `loadout resolve`

```text
loadout resolve <operation-id> <action-id> [--as applied|removed|forget-known] [--allow-observe] [--yes]
```

Without `--as`, `resolve` previews only a running or uncertain task action in the active operation. It takes no state lock and makes no Loadout write. With `--as`, it locks, rechecks the exact record and observations, presents the state delta and author-trust limits, then requires confirmation or `--yes` before an atomic state update. It never launches apply/remove. Both forms may observe under saved or one-time permission; neither saves approval, and preview does not offer a permanent choice. `--yes` without `--as` is invalid and never grants observe permission. The three choices, audit, skipped dependents, and missing-material rules are in [Tasks](task.md#manual-resolution).

Loadout checks recorded ownership and filesystem safety immediately before mutations, but does not exclude concurrent external changes. An entry substituted after the last check can be deleted or replaced, and successful postcondition verification may not reveal the race. See the [file-link concurrency contract](file-link.md#external-filesystem-concurrency) for the scope and limits of these guarantees.
This explanation adds no confirmation step and does not change `--yes` semantics.

## Output

The default output is human-readable text.
Its wording and column layout are not a machine-readable output contract in current version.

For `plan` and `apply` (including `--dry-run`), the Plan output identifies:

- whether the plan is executable or blocked;
- every planned action other than `noop` and its fully qualified resource ID;
- each action's target when applicable and its reason; and
- every blocking diagnostic with the affected resource or path when available.

The default report summarizes executable Plans with the counts of planned changes and already satisfied resources, and explicitly reports when there are no changes.
It shows the effective phase and normalized direct dependencies with their sources for listed actions with those Desired facts.
With `--verbose`, it also lists every `noop` and reports effective phase and normalized direct dependencies with their sources for every Desired resource.
A recorded-order conflict identifies both directions and sources, the conservative rebuild set, and the full stale-removal and reapply procedure in either display mode, including when the Plan has no resource actions.
When ordering blocks a plan, the diagnostic identifies the affected resource and distinguishes unsupported action roles, an unproved direct predecessor, an unproved recorded predecessor, an unproved topology publication, and a dependency cycle. It does not describe these conditions as an unsupported resource action.

For `validate`, output identifies the selected root and its checked closure and every diagnostic.

For `diff`, output identifies every inspected Known resource, any file target, its observation result, and every unfinished or uncertain operation.

For `status`, output labels Desired-to-Known, Known-to-Actual, and Desired-only Actual facts separately, and identifies every unfinished or uncertain operation.
For profile and resource inspection, output identifies the declaration, Resolved Desired, or Known view selected by the command; it does not imply ownership or target conformance.
Observed drift is reportable state, not a `diff` runtime failure.

For `config`, output identifies the inspected or changed configuration file and the selected field or path when applicable.

For `migrate`, output identifies every discovered state and profile document, its current and target schema generations, selected routes or no-change status, the exact write set, normal-command availability after completion, and that migration changes no resource ID, effect, or ownership evidence. Before confirmation it identifies any phase relation whose migration to a root broadens ordering, with that root and the newly constrained resources.

For task observation, the CLI lists every required observe before launching any unapproved one, including resource ID, environment configuration ID, observe hash, launch content, saved-approval status, and author-trust limits. One prompt for all unapproved observes offers deny, this invocation, or permanent approval. Denial yields `unobserved`; permanent approval is atomically stored before launch. `--allow-observe` applies to this invocation and writes nothing. Noninteractive use without saved or explicit one-time permission leaves unapproved observes unobserved. Independently observed file results remain reportable. The report distinguishes Loadout's own writes from potential effects of approved commands and displays exit result, timeout, and output truncation without saving raw output.

## Exit Status

| Status | Meaning |
| --- | --- |
| `0` | The command completed successfully. A plan may contain actions or no resource actions, and a `diff` report may contain drift. |
| `1` | A runtime failure occurred, including an execution or state-commit failure. Earlier verified actions may remain applied. |
| `2` | Input was invalid, a plan was blocked, preflight failed, recovery is uncertain, confirmation was declined, or required non-interactive confirmation was absent. No new planned target mutation is performed for this outcome; permitted prior-operation recovery cleanup and state commits may already have occurred. |

An `apply` that has already completed one or more verified actions and then fails exits with `1`.
Task-specific outcomes refine the table: blocked plan or dry run and nonexecuting apply without approval exit `2`; launched task failure or uncertainty exits `1`; `status` or `diff` with any unavailable task observation exits `1` after partial reporting; failed permanent-approval publication exits `1` without launching that observe; invalid static `validate` exits `2`. `resolve` succeeds with `0`, rejects invalid input or declined confirmation with `2`, and reports state-publication failure with `1`.
It never reports success merely because some earlier actions were committed. A failed recheck after a mutation step is an execution failure, with recorded effects classified as specified by State and Recovery. Conversely, exit `0` after verified removal does not prove the identity of the deleted entry when external substitution was indistinguishable from the required postconditions.
When recovery retains an active operation containing `uncertain`, `apply` reports the global recovery barrier and exits `2` before it creates a fresh plan or starts any new target mutation.
`diff` and `status` may report that active operation read-only; they do not clear the barrier or enable resource-scoped continuation.

## Excluded Commands

The current contract does not provide configuration reset, generic YAML editing, resource import, partial apply, directory copy or tree synchronization, remote store management, forceful takeover, rollback, parallel execution, general state repair, operation recovery on inspection, or machine-readable inspection output.

## Schema Boundary

Every lifecycle command and every inspection command that reads a profile or state document uses the version-specific decoding rules in [Profiles](profiles.md#current-profile-schema) and [State and Recovery](state-and-recovery.md#current-state-schema).
An unsupported profile or state schema version exits with the documented invalid-input category before target inspection, planning, recovery, state rewrite, or target mutation.

Normal commands provide no old-schema reader, implicit conversion, compatibility alias, or schema-repair path. Only the explicit `migrate` command may read complete valid older documents for the conversion defined by [Migration](migration.md).
An unsupported state file does not authorize observing or adopting a matching target, and its active operation is not recovered.
