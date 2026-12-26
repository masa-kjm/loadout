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
loadout config list [--config <path>] [--format text|json]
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
`--to-schema` selects managed-document generation 4 through 10 and defaults to the binary's latest generation, 10.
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
loadout diff [--allow-observe] [--format text|json] [--verbose]
```

`diff` reports drift between Known state and Actual state for every resource recorded in the platform state repository.
It reads the machine-local runtime file only for task observation approval. It does not select an environment configuration, read a profile or local store, or accept `--config` or a positional profile option. An old task observe uses the environment configuration ID retained in Known, even if runtime now selects another path.

For each Known `file_link` resource, `diff` performs the no-follow target and parent observation required by [File Links](file-link.md).
It distinguishes an expected link, missing target, different link, other entry kind, unsafe parent, and unavailable observation.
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
loadout status [--config <path>] [<profile-id>] [--allow-observe] [--format text|json] [--verbose]
```

`status` reports the selected profile's Desired state, Known state, and safe Actual observations without producing an executable Plan.
It also reports an active operation without reconciling it.
Its complete input, comparison, observation, partial-report, and no-mutation contract is defined by [Inspection](inspection.md).

### `loadout profile`

```text
loadout profile list [--config <path>] [--format text|json]
loadout profile show [--config <path>] <profile-id>
```

These commands inspect discovered portable profile declarations.
They do not resolve a root profile, inspect a source or target, read state, or report an active operation.
Their complete contract is defined by [Inspection](inspection.md).

### `loadout resource`

```text
loadout resource list [--config <path>] [<profile-id>] [--format text|json]
loadout resource show [--config <path>] [<profile-id>] <resource-id>
loadout resource list --known [--format text|json]
loadout resource show --known <resource-id>
```

Without `--known`, these commands inspect one selected root profile's Resolved Desired resources.
With `--known`, they inspect only validated Known records and do not accept `--config` or a profile ID.
They do not inspect a target or report an active operation.
Their complete contract is defined by [Inspection](inspection.md).

### `loadout plan`

```text
loadout plan [--config <path>] [<profile-id>] [--allow-observe] [--format text|json] [--verbose]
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
Normal apply gathers required recovery and fresh-plan observe approvals together before recovery. If approval is missing, it stops before those observations or new work. The exception is a running update with a complete durable verification result. Apply finalizes it under the exclusive lock before gathering fresh approvals from the resulting Known and current Desired. Apply reports the recovered operation ID and action outcomes before fresh-plan approval or an error preparing the new plan. Missing fresh-plan approval leaves that recovery committed. A durable verified-outcome commit needs no new observe. For other recoverable task actions, fresh-plan approval uses the Known effects that their durable outcomes will add, replace, or remove. Recovery precedes fresh planning and preflight. `--allow-observe` grants the listed observations for this invocation. `--yes` confirms Plan execution. `--show-task-output` explicitly prints bounded captured output, which can contain secrets.

After successful preflight, a normal apply displays the executable Plan before mutation.
When standard input and standard error are terminals, it asks for confirmation and proceeds only after an affirmative response.
When the session is non-interactive, `--yes` is REQUIRED; otherwise apply fails without new target mutation or a new operation record. Permitted recovery effects may precede confirmation.

`--yes` does not bypass conflicts, ownership checks, preflight, path safety, or post-condition verification.

`--dry-run` performs the dry-run lifecycle defined by [Lifecycle](lifecycle.md).
It does not ask for confirmation, and `--yes` has no effect with it.
It may update only the runtime file after an explicit permanent task-observe approval choice.

### `loadout update`

```text
loadout update [--config <path>] [--dry-run] [--allow-observe] [--yes]
```

Update uses the selected environment configuration's `default_profile` and emits a text report. It uses a separate observe approval and execution confirmation. `--allow-observe` grants permission for this invocation and `--yes` accepts the execution confirmation. Non-interactive execution requires `--yes`. Decline or EOF cancels execution. Dry run has no execution confirmation and accepts saved or one-time observe approval only.

Exit `0` for success or an empty batch. Invalid inputs, a blocked plan, an active operation, lock contention, failed preflight, a changed confirmed input, and declined confirmation exit `2`. Process failure, uncertainty, failed immediate recheck during execution, and state publication failure exit `1`. See [Managed Task Updates](update.md) for planning, execution, and recovery.

### `loadout adopt`

```text
loadout adopt [--config <path>] [--allow-observe] <resource-id>...
```

Register a batch of existing unmanaged effects from default Desired. Require at least one fully qualified resource ID and terminal standard input and standard error. Missing IDs, unknown flags (including `--yes`), and nonterminal invocation fail before locking or effect observation. IDs must be unique and present in default Desired, and each must be absent from Known.

The command presents all required task observe approvals together. The value-less `--allow-observe` grants permission for those observations for this invocation. Interactive permission uses deny, once, or always. Always may update machine-local runtime configuration even if adoption is cancelled or rejected. Every batch requires a separate affirmative response after the complete text proposal. Decline or EOF cancels the batch.

Exit `0` after durable publication. Invalid arguments, unavailable interaction, cancellation, lock contention, active or invalid state, failed eligibility, and failed recheck premises exit `2`. Lock I/O, failed permanent approval publication, and artifact or state publication failures exit `1`. If state replacement succeeded but directory flush failed, report that the complete batch was published and durability could not be confirmed. See [Resource Adoption](adoption.md) for eligibility, state effects, and future removal.

### `loadout resolve`

```text
loadout resolve <operation-id> <action-id> [--as applied|removed|forget-known|keep-known] [--allow-observe] [--yes]
```

Without `--as`, `resolve` previews only a running or uncertain task action in the active operation. It takes no state lock and makes no Loadout write. With `--as`, it locks, rechecks the exact record and observations, presents the state delta and author-trust limits, then requires confirmation or `--yes` before an atomic state update. It never launches an apply, remove, or update execution. Both forms may observe under saved or one-time permission; neither saves approval, and preview does not offer a permanent choice. `--yes` without `--as` is invalid and never grants observe permission. The available choices, audit, skipped dependents, and missing-material rules are in [Tasks](task.md#manual-resolution).

Loadout checks recorded ownership and filesystem safety immediately before mutations, but does not exclude concurrent external changes. An entry substituted after the last check can be deleted or replaced, and successful postcondition verification may not reveal the race. See the [file-link concurrency contract](file-link.md#external-filesystem-concurrency) for the scope and limits of these guarantees.
This explanation adds no confirmation step and does not change `--yes` semantics.

## Output

The default output is human-readable text.
Use the JSON format for machine-readable reports.

For `plan` and `apply` (including `--dry-run`), the Plan output identifies:

- whether the plan is executable or blocked;
- every planned action other than `noop` and its fully qualified resource ID;
- each action's target when applicable and its reason; and
- every blocking diagnostic with the affected resource or path when available.

The default report summarizes executable Plans with the counts of planned changes and already satisfied resources, and explicitly reports when there are no changes.
For normal apply and for file actions in `plan` and `apply --dry-run`, the default text shows the effective phase and normalized direct dependencies with their sources for listed actions with those Desired facts.
Task actions in `plan` and `apply --dry-run` use one line in the default text.
With `--verbose`, the text also lists every `noop` and reports effective phase and normalized direct dependencies with their sources for every Desired resource.
In `plan` and `apply --dry-run`, verbose text places those details directly under the corresponding task action when one exists.
A recorded-order conflict identifies both directions and sources, the conservative rebuild set, and the full stale-removal and reapply procedure in either display mode, including when the Plan has no resource actions.
When ordering blocks a plan, the diagnostic identifies the affected resource and distinguishes unsupported action roles, an unproved direct predecessor, an unproved recorded predecessor, an unproved topology publication, and a dependency cycle. It does not describe these conditions as an unsupported resource action.

For `validate`, output identifies the selected root and its checked closure and every diagnostic.

The default `diff` text identifies drift, unavailable observations, and unfinished operations, and summarizes expected observations by count.
Both `--verbose` and JSON include every Known resource, its observation result, and its file target when applicable.

The default `status` text identifies definition differences, resources present on only one side, observed differences, unavailable observations, and unfinished operations.
It summarizes a row in the healthy count only when the definitions match and every required Actual observation completed with the expected result.
For example, a satisfied Known task remains visible if its Desired observation is unobserved or failed.
For a file copy with matching definitions, `expected_copy` counts as healthy even when the source bytes have changed since apply.
For that row, the count confirms that the target matches the recorded applied fingerprint. The JSON row exposes the current source fingerprint in `desired` and the recorded applied fingerprint in `known`.
At an unchanged target, [`plan` selects `replace_copy`](file-copy.md#planning) when those fingerprints differ and the target is `expected_copy`.
With `--verbose`, healthy rows also appear.
Detailed rows distinguish Desired-to-Known, Known-to-Actual, and Desired-to-Actual facts.

If any required observation is unavailable or unapproved, both `status` and `diff` must avoid any overall claim of no differences or drift, even when all completed observations returned expected results.
In both `status` and `diff`, the default text does not repeat a healthy task observation as a standalone result line.
Profile and resource inspection identify the declaration, Resolved Desired, or Known view.
List output includes every entry and its identifying ID, type, and applicable paths or configuration values.
Observed drift alone returns status `0`.

For `config`, output identifies the inspected or changed configuration file and the selected field or path when applicable.

For `migrate`, output identifies every discovered state and profile document, its current and target schema generations, selected routes or no-change status, the exact write set, normal-command availability after completion, and that migration changes no resource ID, effect, or ownership evidence. Before confirmation it identifies any phase relation whose migration to a root broadens ordering, with that root and the newly constrained resources.

For task observation, the CLI lists every required observe before launching any unapproved one, including resource ID, environment configuration ID, observe hash, launch content, saved-approval status, and author-trust limits. One prompt for all unapproved observes offers deny, this invocation, or permanent approval. Denial yields `unobserved`; permanent approval is atomically stored before launch. `--allow-observe` applies to this invocation and writes nothing. Noninteractive use without saved or explicit one-time permission leaves unapproved observes unobserved. Independently observed file results remain reportable. The report distinguishes Loadout's own writes from potential effects of approved commands. Observation details show the exit result, timeout, and output truncation without saving raw output.

In both text detail modes of `plan` and `apply --dry-run`, standalone task observation lines are limited to unobserved results, inspection errors, and results with truncated output.
If planning fails before producing a report, `plan` in either format and `apply --dry-run` without `--show-task-output` write any collected task observation diagnostics to stderr and leave stdout empty.
`apply --dry-run --show-task-output` displays every reported task observation and its bounded output prefixes.

For Directory Copy, text `status` and `diff` show nonempty complete [entry-level changes](inspection.md#directory-copy-comparisons) with their Source or Target label. A Source-only change is shown even if the definition and Known-to-Actual observation are unchanged.

### Format Selection

| Command | Accepted formats | Text detail option |
| --- | --- | --- |
| `plan` | `text`, `json` | `--verbose` |
| `profile list` | `text`, `json` | |
| `resource list` (Desired and `--known`) | `text`, `json` | |
| `config list` | `text`, `json` | |
| `status` | `text`, `json` | `--verbose` |
| `diff` | `text`, `json` | `--verbose` |

Omitting `--format` is equivalent to `--format text`.
An unknown format, `--format json` combined with `--verbose`, or either option where the command syntax does not accept it is an argument error.
Argument errors return status `2` before reading command data.
`apply`, including `apply --dry-run`, and the `show` commands retain their existing display options.
Format selection preserves the command's reads, observations, approval rules, writes, and exit status.

### Report and Failure Boundaries

When a JSON report is available, stdout contains exactly one JSON object and a terminating newline.
Stderr carries prompts, warnings, and diagnostics for failures before a report is available.
Task observation metadata in a JSON report contains no raw task stdout or stderr.
For approved observation, the existing author-trust and write-scope warnings still apply.
Only the explicit permanent choice writes the approval to runtime configuration, before the approved observe launches.
Denying approval, granting permission for this invocation, and passing `--allow-observe` leave runtime configuration unchanged.

| Outcome | JSON stdout | Exit status |
| --- | --- | --- |
| Successful list, executable plan, or completed inspection, including an empty result or reportable drift | Full report | `0` |
| Generated blocked plan | Plan report with blocking diagnostics | `2` |
| `status` Desired loading or resolution fails after configuration selection and successful state validation | Partial status report with `desired_unavailable` and any active operation | `1` for I/O failure, `2` for invalid input or resolution failure in the invalid-input category |
| `status` or `diff` cannot establish a required observation | Partial inspection report with unavailable observations, independently obtained results, and any active operation | `1` |
| Invalid arguments | Empty | `2` |
| Configuration selection or another input read or validation fails before a report | Empty | Applicable input or runtime status |
| State cannot be read or validated by a command that reads it | Empty | `2` for unsupported schema, `1` for unreadable, malformed, or invariant-violating state |
| Task-observe approval handling fails before a report, including failure to save permanent approval | Empty | `1` for a runtime failure |

For `status`, configuration selection happens before state validation.
Selection determines the configuration path, including reading runtime selection when required.
Failure at that step leaves stdout empty even when state is valid.
After successful selection, a state validation failure prevents target and task observation.
With valid state, failure to load or resolve Desired produces a partial report even when there is no active operation.
This partial report performs no target or task observation.

If a Known task artifact is missing or invalid at state validation, `plan`, `status`, and `diff` leave stdout empty, issue a diagnostic on stderr, and return `1`.
If the artifact becomes unverifiable after state validation and `plan` detects the failure, it uses the same pre-report outcome.
When `status` or `diff` detects that failure in its observation path after state validation, it reports an unavailable Known-side task observation, preserves independently obtained results and any active operation, and returns `1`.
If the observer cannot initialize, every file observation requiring it is unavailable and independently obtainable results still appear.

### JSON Version 1

Version 1 is the historical contract for releases before the v0.11.0 cutover. Consult the corresponding release's CLI specification for that version. Version 2 retains all other v1 report values and rules and incorporates the following Directory Copy extensions.

### JSON Version 4

Every report contains `format_version`, the integer `4`, including reports with no active operation.
Version 4 carries forward the fields and values of version 3 and adds `update_task` to the action kind enum in active-operation summaries.
The Plan action kind enum retains its version 3 values.
Version 3 extended the task Known origin enum of version 2 with adoption provenance.
The remaining fields are specified below. Fields are required unless marked optional.
Optional fields are omitted when inapplicable. Only a type explicitly permitting `null` accepts that value.
In a field table, an empty cell means that the field is absent for that row or command.
An empty array is represented by `[]`. JSON object member order has no meaning.
Unless a different order is specified, ID arrays and arrays keyed by an ID are sorted lexicographically by that ID, using case-sensitive UTF-8 byte order.
Profile and resource IDs use the syntax in [Profiles](profiles.md), and every resource ID in these reports is fully qualified.
A SHA-256 fingerprint or definition hash is a string of the form `sha256:` followed by 64 lowercase hexadecimal digits.
Free-form diagnostic text and provenance strings are intended for display.

A compatible release can add optional fields. Readers should ignore unknown fields.
Removing or renaming a field, changing its type, presence rules or meaning, adding a required field, changing a specified array order, or changing a published enum's set of values requires a new `format_version`.
The report version is independent of the portable configuration, profile, and state schema versions.

#### Paths

A path is an object with a required string `display` and an optional object `native`.
`display` uses the same path rendering as text output, including replacement characters when needed.
If the path is representable as UTF-8, omit `native`. The UTF-8 path string can be recovered from `display`.
Otherwise include both required native fields:

| Field | Type | Meaning |
| --- | --- | --- |
| `encoding` | string enum | `unix_bytes` or `windows_utf16le` |
| `hex` | string | Two lowercase hexadecimal digits per byte in the Unix path byte sequence or Windows UTF-16 little-endian code-unit sequence |

On Windows, decoding `hex` in two-byte little-endian units preserves unpaired surrogates.
The recovered representation is the path held by the report, which may be resolved or normalized by the command.
Path encoding does not affect exit status.

#### List Reports

Each list report has a required string `view` and the following fields in addition to `format_version`.

| Command | `view` | Other required fields |
| --- | --- | --- |
| `profile list` | `declarations` | `profiles`: array of objects with string `profile_id`, one per discovered declaration |
| `resource list` | `desired` | `profile_id`: string. `resources`: array of Desired resource objects |
| `resource list --known` | `known` | `resources`: array of Known resource objects |
| `config list` | `configuration` | `configuration_path`: path. `default_profile`: profile ID string or `null` when unset. `stores`: array of objects with string `store_id`, string `kind` (always `local`), and resolved `path` |

Each resource list entry has a string `resource_id` and string `kind`.
The following fields depend on its kind and view.

| `kind` | Both views | Desired only | Known only |
| --- | --- | --- | --- |
| `file_link`, `directory_link` | `source_path`, `target_path`, `link_target` (paths) | | |
| `file_copy`, `directory_copy` | `source_path`, `target_path` (paths), `content_fingerprint` (string) | | |
| `task` | `definition_hash`: string. Optional `effect_key`: string | | `origin`: `execution`, `manual_resolution`, or `adoption`. `resolution_id`: string, present only for `manual_resolution` |

The desired copy fingerprint describes current resolved source content. The Known fingerprint describes the recorded applied content. Directory Copy uses the tree fingerprint and omits full manifests in all reports.
Each Desired resource entry also includes the phase and dependency fields defined below.
Task resource entries identify the normalized definition by its hash and expose the effect key when defined.

#### Plan Report

| Field | Type | Meaning |
| --- | --- | --- |
| `profile_id` | string | Selected root profile |
| `executable` | boolean | Whether planning succeeded without blocking diagnostics |
| `actions` | array of action objects | Every planned action, including `noop`, in the deterministic sequence returned by the planner |
| `phases` | array of phase objects | All resolved phases, including phases without actions |
| `resources` | array of objects | One per Desired resource, with string `resource_id` and the phase and dependency fields below |
| `diagnostics` | array of diagnostic objects | All blocking diagnostics in planner report order |
| `task_observations` | array of task observation objects | Results already obtained during planning, ordered by `resource_id` and then `comparison` |

A phase object has string `phase_id` and `after`, an array of prerequisite phase ID strings.
Phase IDs use the canonical resolved form `stage/<root-profile-id>/<phase-name>` in the phase objects, the `after` array, and resource phase assignments.
The phase and dependency fields for a resource are:

| Field | Type | Meaning |
| --- | --- | --- |
| `phase` | object or null | Effective phase assignment, or `null` for an unstaged resource. The object has string `phase_id` and string `source` identifying the resource declaration or winning include-alias path. |
| `depends_on` | array of objects | Normalized direct dependencies, sorted by predecessor `resource_id`. Each object has string `resource_id` and string `source` identifying the declaration. |

Each action has string `resource_id`, string `kind`, string `reason`, and `target_paths`, an array of paths in the planner's action order, with the prior path before the new path for a relocation.
`target_paths` is empty for task actions.
Optional string `replaced_resource_id` identifies a prior identity in a handoff when the planner reports one.

The closed `kind` values are `create_link`, `replace_link`, `relocate_link`, `replace_ownership`, `remove_link`, `forget_missing`, `create_copy`, `replace_copy`, `relocate_copy`, `remove_copy`, `replace_effect`, `create_directory_link`, `replace_directory_link`, `relocate_directory_link`, `remove_directory_link`, `create_directory_copy`, `replace_directory_copy`, `remove_directory_copy`, `run_task`, `remove_task`, `release_task`, and `noop`.
The closed `reason` values are `target_missing`, `source_changed`, `target_changed`, `managed_identity_handoff`, `stale_resource`, `stale_resource_target_missing`, `already_satisfied`, `task_unsatisfied`, and `task_release`.

| Diagnostic `kind` | Additional required fields |
| --- | --- |
| `target_collision` | `target_path` (path), `resource_ids` (array of strings) |
| `unexpected_target` | `resource_id` (string), `target_path` (path), `observation` (file observation result without the target path) |
| `unexpected_copy_target` | `resource_id` (string), `target_path` (path), `observation` (file observation result without the target path) |
| `missing_actual_observation` | `target_path` (path) |
| `unsupported_platform` | `resource_id` (string), `action_kind` (action kind string) |
| `ordering_blocked` | `resource_id` (string), `reason` (order block reason string) |
| `unsupported_resource_effect` | `resource_id` (string), `target_path` (path), `effect` (string enum, `directory_link` or `directory_copy`) |
| `identity_handoff_precondition` | `old_resource_id`, `new_resource_id` (strings), `target_path` (path), `observation` (file observation result without the target path) |
| `identity_handoff_topology` | `old_resource_id`, `new_resource_id` (strings), `fact` (stage ID or direct edge description) |
| `recorded_order_conflict` | `recorded`, `proposed` (direction objects), `rebuild_set` (array of recorded resource ID strings), `rebuild_desired` (array of objects with string `recorded_resource_id` and `desired_resource_id`) |
| `task_effect_key_collision` | `effect_key` (string), `resource_ids` (array of strings) |
| `task_blocked` | `resource_id` (string), `reason` (task block reason string). When `reason` is `inspection_error`, `inspection_error` is required and uses the [task inspection error enum](#task-observations). Omit `inspection_error` for every other block reason. |

Order block reasons are `unsupported_action_roles`, `unproved_predecessor`, `unproved_recorded_predecessor`, `unproved_topology_publication`, and `cycle`.
Task block reasons are `invalid_known_task`, `mixed_effect`, `missing_observation`, `unobserved`, `inspection_error`, `existing_effect_without_known`, `definition_changed`, and `stale_remove_unproven`.

Each direction object has string `before`, string `after`, and `sources`, an array of strings in the order reported by the planner, containing the grounds for that direction.
`rebuild_set` contains the full conservative set of recorded resources to remove under recorded ordering before restoring the new declarations and replanning.
`rebuild_desired` maps each recorded resource that still has a corresponding declaration to the current Desired ID to remove temporarily. Entries are ordered by recorded ID. A recorded resource already absent from Desired has no entry.
The recorded-order diagnostic contains both directions, their sources, and both rebuild fields even when `actions` is empty.

#### Status and Diff Reports

| Field | `status` | `diff` |
| --- | --- | --- |
| `profile_id` | Selected resolved root profile ID string, or `null` for `desired_unavailable` | |
| `resources` | One row per ID in the union of Desired and Known, or an empty array for `desired_unavailable` | One row per Known ID |
| `active_operation` | Active-operation object or `null` | Active-operation object or `null` |
| `diagnostics` | Array of report diagnostics | |

Each `status` row has string `resource_id`, string `relationship`, `desired`, `known`, and `observations`.
The `desired` and `known` members are the applicable resource fields from their respective views, with `kind` and the kind-specific fields but without the repeated ID or orchestration fields.
Either member is `null` when that side is absent.
`relationship` is `desired_only`, `known_only`, `definitions_match`, or `definition_changed`.
A change between file and task kinds appears in one row with `definition_changed`.

Each `diff` row has string `resource_id`, string `kind` (the same resource kind enum), and `observations`.
The array contains the Known-to-Actual observation only.

Directory Copy rows have optional `source_changes` on `status` and optional `target_changes` on `status` and `diff`, alongside `observations`. The Source array is the Known-to-current-Source comparison. The Target array is the Known-to-Actual comparison. Each entry is exactly `{ "path": [<UTF-8 relative components>], "change": "added" | "removed" | "changed" }`. Array order follows the [canonical tree path order](directory-copy.md#tree-observation-and-fingerprint). Emit `[]` for a complete equal comparison. Omit the field when the comparison is incomplete or inapplicable. These fields do not change the meaning of an observation or add a new comparison enum value.

Each `observations` array contains file and task observation objects, ordered lexicographically by `comparison`.
For file effects `status` reports the observed Known effect when that ID has a Known file, or the observed Desired file otherwise.
For tasks it reports each required side separately.
Every observation object has string `resource_id`, string `comparison` (`desired_to_actual` or `known_to_actual`), string `kind` (the observed resource kind), and object `result`.
The result describes the effect on the named side. The status or diff report includes available observations even when another observation failed.

The `status` diagnostic array is empty when Desired is available.
Otherwise it contains exactly one object with `kind` equal to `desired_unavailable`, string `reason` (`configuration_read`, `configuration_invalid`, or `resolution_failed`), and string `message` with the cause.
See [Report and Failure Boundaries](#report-and-failure-boundaries) for when this report is available.

An active-operation object has string `operation_id` and `actions`, an array of action summaries in the recorded schedule order.
Each summary has string `action_id`, string `resource_id`, string `kind` (the Plan action kind enum without `noop`, plus `update_task`), and string `status` (`pending`, `running`, `succeeded`, `failed`, `skipped`, `uncertain`, or `resolved`).
File action summaries also have a `target_path` (the recorded primary target path).
A `skipped` action has `skip_reason`, an object with `kind` equal to `dependency` and string `blocking_action_id`, or `kind` equal to `global_abort` and string `initiating_action_id`.
The array includes every recorded action, including all unfinished actions when observation failed.

#### File Observations

A file observation has `target_path` (path) even if observation could not be established.
Its result has string `status` and the applicable fields below.
Plan diagnostics embed only the result and carry the target path on the diagnostic itself.
For link observations in plan diagnostics, use the generic link status names for both link effects.

| `status` | Applicable effect | Additional required result fields |
| --- | --- | --- |
| `expected_link`, `matching_unmanaged_link` | `file_link` | `link_target` (path) |
| `expected_directory_link`, `matching_unmanaged_directory_link` | `directory_link` | `link_target` (path) |
| `other_link` | `file_link`, `directory_link` | `link_target` (path) |
| `expected_copy`, `other_regular_file` | `file_copy` | `content_fingerprint` (string) |
| `expected_directory_copy`, `matching_unmanaged_directory_copy`, `other_directory_tree` | `directory_copy` | `content_fingerprint` (tree fingerprint string) |
| `unsafe_tree` | `directory_copy` | Optional `failing_path` (path) when the offending path is known. |
| `missing` | all file effects | |
| `other_entry` | all file effects | `entry_kind`: `regular_file`, `directory`, `junction`, `reparse_point`, or `unsupported` |
| `unsafe_path` | all file effects | `parent_safety`: `outside_home`, `missing`, `not_directory`, `symlink`, `junction`, or `reparse_point` |
| `unavailable` | all file effects | `reason`: `inspector_initialization` or `observation_failed`. Optional string `message` provides error detail when available. For Directory Copy, optional `failing_path` (path) identifies the failing path when known. |

For Directory Copy, use `expected_directory_copy` for a complete Known match, `matching_unmanaged_directory_copy` for a complete Desired-only match, and `other_directory_tree` for a different complete tree. Use `unsafe_tree` for an observed tree safety violation. Use `unexpected_target` with the same observation result for an unexpected Directory Copy Target.

An expected effect is a healthy Known observation. The remaining completed Known observations are drift.
`unsafe_path` describes an observed filesystem condition. `unavailable` indicates observation could not establish a result.

#### Task Observations

A task observation has the same `resource_id`, `comparison`, `kind` (always `task`), and `result` fields in `plan`, `status`, and `diff`.
It also has required `exit_code` (signed 32-bit integer or `null`), `stdout_truncated` (boolean), and `stderr_truncated` (boolean).
The result has string `status` equal to `satisfied`, `unsatisfied`, `unobserved`, or `inspection_error`.
The task inspection error enum contains `conflict`, `command_error`, `unavailable`, and `timeout`.
For `inspection_error`, the result also has string `reason` from this enum, following [task observation outcomes](task.md#hashes-and-observation).

`satisfied` is the expected result. `unsatisfied` is an observed difference.
An unapproved observation is `unobserved`, and a launch or preparation failure is `inspection_error` with reason `unavailable`.
An unavailable Known artifact detected by the inspection observation path uses `inspection_error` with reason `unavailable` even if the observer emitted no result notification.
`exit_code` is `null` whenever no process exit code was obtained.
If no process launched, including an unavailable Known artifact, `exit_code` is `null` and both truncation flags are `false`.
`plan` reports only results from the existing planning path, at most one per resource ID and comparison.
Its `task_observations` array is empty when planning obtained no task results.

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

The current contract does not provide configuration reset, generic YAML editing, resource import, partial apply, tree synchronization, remote store management, forceful takeover, rollback, parallel execution, general state repair, or operation recovery on inspection.
The [output options](#format-selection) define the commands that accept JSON reports.

## Schema Boundary

Every lifecycle command and every inspection command that reads a profile or state document uses the version-specific decoding rules in [Profiles](profiles.md#current-profile-schema) and [State and Recovery](state-and-recovery.md#current-state-schema).
An unsupported profile or state schema version exits with the documented invalid-input category before target inspection, planning, recovery, state rewrite, or target mutation.

Current schema-10 profiles accept valid `(directory, copy)` declarations under [Directory Copies](directory-copy.md). Mutating actions require the applicable platform and filesystem proof.

Normal commands provide no old-schema reader, implicit conversion, compatibility alias, or schema-repair path. Only the explicit `migrate` command may read complete valid older documents for the conversion defined by [Migration](migration.md).
An unsupported state file does not authorize observing or adopting a matching target, and its active operation is not recovered.
