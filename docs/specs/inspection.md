# Inspection Specification

## Scope

This specification defines the current read-only inspection commands: `status`, `profile list`, `profile show`, `resource list`, `resource show`, and the `diff` extension.
The [Lifecycle](lifecycle.md#diff) and [CLI](cli.md) specifications own the existing `diff` command.

Inspection reports facts from the declaration, Resolved Desired, Known, and Actual layers.
They are not Plans, do not select a repair, and do not change lifecycle ownership rules.
The [CLI](cli.md) specification owns shared help, configuration-selection, output, and exit-status rules.

## Read-Only Invariants

Inspection commands themselves MUST leave the target tree, source store, portable configuration, state directory, and operation record unchanged. `status` and `diff` may update only machine-local runtime configuration when the user explicitly chooses permanent task-observe approval; all other inspection commands leave it unchanged. An approved task observe is an author-defined process whose external effects Loadout cannot guarantee absent.
It MUST NOT:

- acquire the exclusive apply lock;
- recover, close, amend, delete, or write an active operation;
- create a state directory, lock file, operation record, state or target temporary entry, or target parent;
- invoke the planner, preflight, executor, or authoring workflow; or
- infer ownership, adoption, or an executable action from a declaration, target path, source path, or matching link.

Commands MUST use the same configuration discovery, declaration parsing, path resolution, state validation, and no-follow filesystem observation contracts as the lifecycle.
They MUST NOT parse raw YAML, normalize a path, or inspect a target through a separate presentation-only implementation.

## Command Surface

```text
loadout status [--config <path>] [<profile-id>] [--allow-observe] [--format text|json] [--verbose]

loadout profile list [--config <path>] [--format text|json]
loadout profile show [--config <path>] <profile-id>

loadout resource list [--config <path>] [<profile-id>] [--format text|json]
loadout resource show [--config <path>] [<profile-id>] <resource-id>
loadout resource list --known [--format text|json]
loadout resource show --known <resource-id>
```

`--config` selects the portable environment configuration under the rules in [Configuration](configuration.md).
For `status` and Desired-resource commands, the optional `<profile-id>` selects one discovered root profile; when it is absent, `default_profile` is REQUIRED.
`--known` conflicts with `--config` and a positional profile ID.
See [CLI Output](cli.md#output) for text and JSON reports and the `diff` format options.

`profile show` and desired `resource show` require an exact ID.
Profile IDs and fully qualified resource IDs use the grammar and identity rules in [Profiles](profiles.md).
An unknown requested ID is an input error.

## Profile Inspection

### `loadout profile list`

`profile list` reads the selected portable environment configuration and discovers profile declarations through its configured discovery paths.
It reports every discovered profile ID in lexicographic order.
It does not read state, an active operation, a resource target, or a store source.

Profile discovery and each profile document MUST satisfy schema parsing and identifier validation.
The command does not resolve includes, bind stores, inspect source entries, select a root profile, or inspect a resource target.
It therefore reports discoverable declarations, not a validated Resolved Desired set.

### `loadout profile show`

`profile show` performs the same configuration and profile discovery as `profile list`, then reports the selected profile's declared ID, includes, and resource declarations.
Its resource listing is ordered lexicographically by resource ID; include order is presented in the declaration order because that order is part of profile-composition semantics.

The command does not resolve the include closure, bind stores, inspect source entries, read state, inspect a resource target, or report an active operation.
A displayed declaration does not establish that it can resolve or apply.

## Resource Inspection

### Desired Resources

Without `--known`, `resource list` and `resource show` resolve one selected root profile according to [Profiles](profiles.md).
They report only that root's Resolved Desired resources.
They MUST perform all declaration, include, store binding, path normalization, collision, and semantic validation required to produce Resolved Desired.
They MUST NOT inspect a resource target, read state, or report an active operation.
For a copy resource, they compute the source-content fingerprint required by its Resolved Desired representation, including the complete source tree for Directory Copy; this source read does not authorize mutation or establish target ownership.
They do not invoke any other source check that is required only for a later filesystem mutation.

`resource list` reports resources in lexicographic fully qualified resource-ID order.
`resource show` reports one exact fully qualified resource ID from the selected Resolved Desired set.
The output identifies the root profile and the resource's fully qualified identity and type.
File resources report the resolved source path, target path, and operation.
Tasks have no target path. For a task, `resource show` reports the normalized execution definition, and the [JSON list](cli.md#list-reports) identifies that definition by its hash.
Both commands report the effective phase or its absence, the phase assignment source (the resource declaration or winning include-alias path), and normalized direct dependencies with their declaration sources.
Source locations use stable profile ID, include-alias path, and resource ID.
These are Desired facts and do not establish ownership.

### Known Resources

With `--known`, `resource list` and `resource show` read only the validated state repository.
They do not select or read portable configuration, a profile, a store, a source entry, or a target.
They validate the complete state document, including an active operation when present, but do not report it or make a decision from it.
`resource list --known` reports Known resources in lexicographic fully qualified resource-ID order.
`resource show --known` reports one exact Known resource identity and its recorded type-specific facts. File effects include ownership evidence; task Known records do not prove exclusive ownership.

An absent state file is an empty Known set, as specified in [State and Recovery](state-and-recovery.md).
An unsupported, malformed, unreadable, or invariant-violating state document is an error; the command MUST NOT rewrite, migrate, or otherwise repair it.
An unknown Known resource ID is an input error.

Report adopted tasks with the `adoption` origin in text provenance and with `"origin": "adoption"` in JSON. The resolution ID is specific to the manual-resolution origin. Inspecting matching unmanaged effects never registers them. [Resource Adoption](adoption.md) is a separate, confirmed state-writing operation.

## Status

`status` reports one selected root profile's Desired state, all Known state, and the corresponding Actual observations.
It reports any active operation from the validated state document, including every action whose status is `pending`, `running`, or `uncertain`.
An active operation is shown in recorded schedule order, with update actions identified as `update_task` in text and JSON.
Displaying an active operation does not recover or modify it.

The command selects the configuration path before validating state. Selection uses the runtime configuration when required and can fail before a report is available.
If state cannot be read and validated, `status` MUST fail before producing a report or observing a target or task.
After successful selection and state validation, a failure to load or resolve the selected declaration MUST produce a partial report indicating that Desired state is unavailable and showing the active operation when one exists. This report is required even when no operation exists. The command returns the applicable failure status without observing a target or task.

When both Desired and Known state are available, `status` compares the union of their fully qualified resource IDs in lexicographic order.
For every file Known resource it performs the effect-specific no-follow target and parent observation required by [File Links](file-link.md), [File Copies](file-copy.md), [Directory Links](directory-link.md), or [Directory Copies](directory-copy.md), using that record's ownership evidence.
For a task Known record it uses approved old observe and its recorded environment configuration ID and reports the typed result; it does not infer external-effect ownership from `satisfied`. For a Desired task it uses approved new observe. An unapproved observe is `unobserved` and is not launched. Multiple unapproved observes are listed before a single permission choice, as specified in [Tasks](task.md#command-and-outcome-boundaries). `status` never executes apply, remove, update, or recovery.
For every Desired-only resource it performs the corresponding observation using the resolved desired effect.
An observation is informational only and does not prove ownership for a Desired-only resource.

For an ID that exists in both sets, `status` MUST distinguish equal and different definitions using the canonical `definition_hash` and the typed resolved fields that it represents.
Equal IDs with different definitions are a reported definition difference, not a matched managed resource and not an instruction to replace, relocate, remove, or hand off ownership.
Target-path equality alone does not associate two records.

The report MUST label the comparison that supports each result.
It MUST NOT collapse Desired-to-Known, Known-to-Actual, and Desired-to-Actual facts into an unqualified `in sync` result.
At minimum, it reports these categories:

| Category | Required facts |
| --- | --- |
| `desired_only` | a Desired identity with no Known identity |
| `known_only` | a Known identity with no selected Desired identity |
| `definition_changed` | the same identity exists in both sets but their definitions differ |
| `recorded_and_expected` | equal Desired and Known definitions plus expected results for all required Actual observations |
| `drifted` | a completed Known observation reports a missing target, different link, regular-file content, or directory tree, other entry, unsafe path or tree, or unsatisfied task |
| unavailable observation | a required Actual observation could not complete or was unapproved |
| `desired_target_observation` | Actual observation of a Desired-only resource, explicitly labeled as non-ownership evidence |
| `active_operation` | a persisted operation and unfinished action statuses |
| `desired_unavailable` | valid state but an unavailable or invalid selected declaration before target observation |

The default text summarizes expected rows. See [CLI Output](cli.md#output) for the text detail and JSON report contracts.
Every displayed category MUST retain enough identity, path, observation, or diagnostic context for an operator to identify its subject.

## Directory Copy Comparisons

`validate` and Desired `resource list/show` validate the complete Source tree and bind Target lexically without opening Target or its parents, reading state, or reading an operation record. Known `resource list/show --known` reports the recorded effect and fingerprint from validated state. The stored manifest supplies comparison evidence and is internal to state and inspection.

`diff` observes the recorded Directory Copy Targets without loading current profiles or stores. `status` compares current Source with the last verified Known manifest whenever the same fully qualified ID is a Directory Copy on both sides. It reports that comparison independently of definition changes and the Known-to-Actual comparison at the recorded Target. A Desired-only observation provides no ownership.

Each complete Source or Target comparison uses the Known manifest as a baseline. Report added paths present only in the observation, removed paths present only in Known, and changed paths where a shared path differs in kind or file fingerprint. Include empty directory entries and sort by the [canonical component order](directory-copy.md#tree-observation-and-fingerprint). Label each comparison and report the paths and change kinds without file contents.

Missing or non-directory roots, unsafe trees, and unavailable observations are resource-level findings. Report the failing path when available. Entry-level differences require both complete manifests. A missing Known baseline, missing root, or incomplete observation cannot supply an empty manifest. Preserve the existing partial report and exit rules.

## Failure and Exit Status

Observed drift, a Desired-only resource, a Known-only resource, a definition difference, and an active operation are reportable facts, not an inspection runtime failure.
When all required reads and observations complete, inspection commands return status `0` even when the report requires operator attention.

Invalid arguments, an unknown requested ID, invalid declaration input, unsupported configuration or profile schema, unsupported state schema version, declaration-resolution failure, or an unavailable required default profile return status `2`.
Unreadable state or configuration files, malformed JSON, state invariant or unknown-field failures, and unrecoverable filesystem-observation failures return status `1`.
The command MUST perform no state, target, or store mutation for either outcome. A previously confirmed permanent task-observe approval may already have updated only the machine-local runtime file.

An unsafe parent or unexpected target entry that the no-follow inspector can classify is a reported observation, not an I/O failure.
If an observation cannot be established because of an I/O failure, the report identifies that resource as unavailable and returns status `1` after reporting any independently completed observations.

## Non-Goals

Inspection does not provide configuration editing, state repair, operation recovery, migration, import, target adoption, forceful takeover, a repair form of `diff`, a saved plan, or machine-readable output for `profile show` or `resource show`.

## Schema Gate

Before an inspection command observes a target, it validates every profile or state document in that command's read set against the [Current Profile Schema](profiles.md#current-profile-schema) and [Current State Schema](state-and-recovery.md#current-state-schema).
A schema-6 or earlier, or unknown profile/state document returns status `2` and prevents target or task observation; malformed state contents return status `1` and likewise prevent observation.
Both outcomes preserve the target tree, state file, and active operation.
In particular, `status` and Known-resource inspection do not inspect or adopt a target recorded by an older state file, and they do not recover its active operation. Inspection reports canonical resolved phase/dependency facts and durable operation graph/skip facts only as read-only data; it neither creates a plan nor interprets a dependency relation as ownership evidence.
