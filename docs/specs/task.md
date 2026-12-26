# Task Resource Specification

## Scope and trust

`type: task` describes a local process effect with no managed target path. The task author is responsible for a side-effect-free and accurate `observe`, repeatable `apply`, and complete `remove`. Loadout cannot prove these properties, exclusive ownership of the external effect, isolation, rollback, or detection of secrets. Task commands may themselves modify Loadout control paths or other resources. `Known` means a verified Loadout execution or an explicit manual resolution, not exclusive ownership. Task output and approval prompts must state these limits. File resource ownership and definition hashes retain their existing contracts.

The task author must pass parameter values in positions the receiving program treats as data and validate allowed values as needed. The receiver interprets each argument under its own rules. For example, a shell invoked through `process` interprets the argument after `-c` as a command, and a package manager may interpret a value beginning with `-` as an option. The author is responsible for ensuring that any declared `effect_key` identifies the external effect addressed by the commands. Loadout compares resolved keys for exact equality. See [Planning](#planning).

## Declaration and resolution

Task `properties` is a closed object with required `observe`, `apply`, and exactly one of `remove` or `persistent: true`. Optional `effect_key` accepts a string literal or a [parameter reference](#parameter-references). The key must contain 1 to 256 Unicode scalar values. Literal keys are checked during declaration decoding. Null, unknown fields, `persistent: false`, and two removal modes are invalid. `observe` and `remove` are closed objects containing `run` and common execution fields. `apply` additionally permits `capture`. Schema 10 adds optional `update`, a closed execution object with the same common fields. Task identity, instance composition, effective phase, and dependencies follow [Profiles](profiles.md). A task has no `target`. Effect-key collision checks are separate from file target-path collision checks.

Each closed `run` has exactly one of:

| Form | Required fields | Launch |
| --- | --- | --- |
| `process` | `executable: string`, `arguments: list<Argument>` | Direct executable and exact arguments. |
| `shell` | `executable: string`, `arguments: list<string>`, `command: string` | Explicit shell arguments followed by the command as one argument. |
| `script` | `source: {store, path}`, `helpers: list<{store, path}>`, `interpreter: {executable, arguments}`, `arguments: list<Argument>` | Interpreter arguments, fixed bundle script path, then exact script arguments. |

Every execution requires an explicit existing `working_directory` resolved from an absolute or `~/` path. `inherit_env` defaults to an empty, duplicate-free list of variable names. An unset named variable rejects launch, rather than becoming an empty value. Bare executables require explicitly inherited `PATH`. The same executable specification must resolve to the same normalized absolute path at whole-plan preflight and just before an apply, remove, or update launch. Each observation checks its executable resolution immediately before launch. External executable bytes are not pinned. `stdin` defaults to `closed` and may be `inherit` for apply, remove, or update. Observe requires closed stdin. Loadout performs no implicit shell launch, argument splitting, or environment expansion. On Windows it rejects `.bat` and `.cmd` as direct executables, including when executable resolution reaches a batch file. Unlisted environment variables are not passed to the child. Observe timeout defaults to 15 seconds and may be 1–3600. Apply, remove, and update have no default Loadout deadline and may specify 1–86400 seconds.

`Argument` is a string literal or a [parameter reference](#parameter-references). A remove process or script argument may also be the closed mapping `{managed_data: <key>}`. Loadout resolves this mapping from a declared string capture in the recorded Known effect during remove preflight. Remove preflight rejects a missing, lost, or non-string managed value and rejects any resulting argument that contains NUL (U+0000). Scripts and helpers must be regular files under a configured store, without traversing a symlink, junction, or reparse point. Resolution pins each relative bundle name and content hash. Preflight and launch recheck store contents. An immutable bundle contains the fixed files needed for later execution.

Ordinary resolution validates update syntax, binds its parameters and paths, and defers checking update script and helper contents or launch conditions until update preflight. Only selected update candidates require those checks. An update invocation also verifies its pinned inputs after confirmation and before launch.

Apply may declare at most 16 capture fields. Each specifies `source: stdout_json`, JSON Pointer, `type: string | integer | boolean`, `secret: false`, and for strings `max_bytes` from 1 to 1024. Captured stdout must be a single JSON object of at most 16 KiB. Captured integers must fit a signed 64-bit JSON integer, and string limits count UTF-8 bytes. Missing fields, wrong types, non-scalars, excessive lengths, and `secret: true` fail post-execution verification. Only selected scalar values enter `managed_data`; without capture it is `{}`. Secret values in declarations, commands, scripts, and captured data are forbidden by the author contract, but Loadout cannot detect a false `secret: false` declaration.

### Parameter references

The closed mapping `{ parameter: name }` can occupy the entire `effect_key` value or one element of a process or script argument list in `observe`, `apply`, `remove`, or `update`. Other task fields accept only their existing declared forms. Task string literals, including strings containing `{ parameter:`, are interpreted as written.

Each task reference must resolve to an already-bound `string` parameter in the instance that defines the task. An undeclared parameter or a non-string type or value makes resolution fail. The resolver validates all task references before pinning any source for that task. An argument obtained from a reference must be free of NUL (U+0000), including when its only use is in `remove`. It occupies one argument at its declared position, including when the value is empty or contains whitespace or quotes. An `effect_key` obtained from a reference is checked against the same 1-to-256-character limit at resolution.

OS process arguments cannot contain NUL. Literal task arguments retain their existing decoding and resolution rules. A literal argument containing NUL causes an observe launch failure or an apply, remove, or update preflight rejection when that execution is attempted. A NUL in a literal used only by `remove` can therefore first surface at removal.

After validation, each reference becomes an ordinary string in the normalized execution or effect key. Resolved values are used in the same way as equivalent literals for hashing, approvals, artifact manifests, and persisted state. [Profile schema compatibility and rollout](profiles.md#current-profile-schema) apply to the declaration syntax.

## Hashes and observation

Task `definition_hash` and `observe_hash` are SHA-256 hashes of the JCS bytes of the exact objects below. Both exclude resource ID, raw YAML, phase, dependencies, provenance, store IDs and roots, current environment values, artifact paths, and external executable bytes. Apply, removal, and effect-key changes do not revoke observe approval; observe changes do. The Desired hash uses `loadout.resolved-desired.v8` with the complete file and task definition set ordered by fully qualified resource ID. Existing per-file definition hashes are unchanged. All hashes use `sha256:<lowercase-hex>`.

The task definition, observe, and ordinary Desired hashes exclude `update`. An update plan separately binds the normalized update execution, including resolved arguments, working directory, inherited variable names, stdin, timeout, and pinned script and helper paths and hashes. Adding, changing, or removing an update declaration preserves the ordinary apply classification and any matching saved observe approval.

The exact JCS input objects are closed:

```json
{
  "format": "loadout.resolved-task.v1",
  "type": "task",
  "effect_key": "example:key",
  "observe": {"run": {"process": {"executable": "/bin/check", "arguments": []}}, "working_directory": "/work", "inherit_env": [], "stdin": "closed", "timeout_seconds": 15},
  "apply": {"execution": {"run": {"process": {"executable": "/bin/install", "arguments": []}}, "working_directory": "/work", "inherit_env": [], "stdin": "closed"}},
  "removal": {"kind": "persistent"}
}
```

`effect_key` is omitted when undeclared. `observe` is exactly the normalized observe execution, `apply` is exactly the artifact manifest's closed `{execution, capture?}` object, and `removal` is exactly its `{kind: "persistent"}` or `{kind: "remove", execution}` object. The script form inside any execution uses normalized `{path, hash}` source and helpers as defined below; its containing `observe`, `apply`, or `removal` field supplies the role. The definition hash is SHA-256 of the JCS bytes of this object, with no wrapper or additional fields. For the same example, the complete observe-hash input is:

```json
{
  "format": "loadout.task-observe.v1",
  "observe": {"run": {"process": {"executable": "/bin/check", "arguments": []}}, "working_directory": "/work", "inherit_env": [], "stdin": "closed", "timeout_seconds": 15}
}
```

It contains no apply, removal, or effect key. The task `definition` entry in the [Desired-hash resources array](state-and-recovery.md#current-canonical-hashes) is the entire definition object above, paired with its fully qualified `resource_id`. Neither hash uses artifact `files`, artifact path, or manifest hash as another field; script/helper path and content hashes already occur inside the normalized executions.

The environment configuration ID is the normalized absolute path of the selected portable `config.yaml`, whether selected by runtime or `--config`. Task Known and operation records retain the ID used for their old observe. A new path requires new approval even for the same observe hash. Replacing bytes at the same path does not invalidate an otherwise equal approval. Neither the ID nor the hash proves file or executable immutability. Approval prompts and observation results identify the write scope of Loadout and the possible external side effects of the observation. They state that the approval hash excludes current environment variable values and external executable contents.

An allowed observe returns typed `Actual`: exit 0 is `satisfied`, exit 1 is `unsatisfied`, exit 2 is `inspection_error(conflict)`, and other nonzero exits are `inspection_error(command_error)`. Launch failure is `inspection_error(unavailable)` and timeout is `inspection_error(timeout)`. A nonapproved observe is never launched and is `unobserved`. The runner never infers conflict from stderr. The author must ensure exit 1 means only unsatisfied; an external conflict not reported as exit 2 may go undetected.

Before `plan`, dry run, `status`, `diff`, or normal apply launches any unapproved required observe, the CLI presents one combined list covering relevant Desired, Known, and active-operation observes. Each row identifies resource ID, environment configuration ID, observe hash, launch content, saved-approval match, and the author's trust duties. The three interactive choices are deny (leave those observations `unobserved`), allow this invocation (no runtime write), and allow permanently (atomically save the listed approval triples before launch). An existing matching permanent approval needs no new prompt. `--allow-observe` is an explicit one-invocation grant for the listed observations and never writes runtime configuration. In noninteractive use without saved or explicit permission, the observations remain `unobserved`; independently available results are still reported. `--yes` never grants observation permission. The same invocation's permission covers immediate and post-execution reobservations only while their triple remains equal.

The runner drains both output streams, retains at most the first 64 KiB of each for ephemeral diagnostics, and marks truncation. It stores no raw output in state or operation. After a recorded task action takes effect, apply, update, and recovery persist the action outcome and any resulting Known and topology update before writing that action's observation and execution diagnostics. If persistence fails, the CLI reports the state error on standard error and discards the buffered diagnostics for that action. `--show-task-output` displays only those prefixes. It does not sanitize secrets. Apply/remove timeout, termination, or lost exit result can leave an external effect.

## Planning

The following ordered rows apply to each resource ID. An earlier matching row wins. Invalid input or a blocked Plan creates no new operation or task mutation. Recovery of an earlier operation, when permitted, is reported separately.

| Priority | Desired | Known | Condition | Result |
| --- | --- | --- | --- | --- |
| 1 | Any | Any | Invalid schema, state, active operation, required old observe, or artifact | Stop; do not substitute current definitions. |
| 2 | Any | Any | Equal declared effect key across distinct IDs in all Desired and all Known tasks | Block the whole Plan. |
| 3 | Any | Any | Required observe unapproved | Report `unobserved`; block. |
| 4 | Any | Any | Required observe is `inspection_error` | Report reason; block. |
| 5 | Absent | Absent | No observation | No action. |
| 6 | Present | Absent | `satisfied` | Block adoption of existing effect. |
| 7 | Present | Absent | `unsatisfied` | `run_task`; require immediate reobserve and post `satisfied`. |
| 8 | Present | Same definition | `satisfied` | No action; retain Known. |
| 9 | Present | Same definition | `unsatisfied`, no unresolved operation | `run_task`; replace Known only on verified success. |
| 10 | Present | Different definition | No observation needed | Block automatic update. |
| 11 | Absent | Remove mode | Old `satisfied`, valid artifact | `remove_task`; require post `unsatisfied`. |
| 12 | Absent | Remove mode | Old `unsatisfied` | Block; retain Known. |
| 13 | Absent | Persistent mode | Old `satisfied` or `unsatisfied` | `release_task`, with no external command. |

Compare effect keys by exact resolved UTF-8 bytes before observation, across the union of Desired and stale or current Known. One ID contributes both old and new keys without conflicting with itself. A stale old ID and new Desired ID with one key block even if the old observe is unsatisfied or its removal is persistent. Removal or release must complete in a separate Plan before new use of that key. Undeclared keys cannot detect overlap. Re-adding a released persistent task whose effect still satisfies observe hits row 6. A post-remove `unsatisfied` following exit 0 is an author-backed success condition; pre-remove `unsatisfied` alone does not prove complete removal.

A task with different Desired and Known definition hashes is excluded from the plan's approval and observation requests. This check also uses any Known effect that a durable outcome will establish during recovery.

Initial `run_task`, repeat `run_task`, and `remove_task`/`release_task` use the existing `current_create`, `current_change`, and `stale_remove` action roles respectively. There is no cross-resource task handoff. The existing combined action graph, phase barriers, direct dependencies, recorded stale order, deterministic schedule, success-only topology publication, and skip rules apply to mixed file/task plans.

### Parameterized task example

This Unix example uses a configured `tools` store containing an author-provided `brew-tool.sh`. The shared profile takes a formula and the key for its external effect.

```yaml
schema_version: 10
id: brew-tool
parameters: { formula: string, effect-key: string }
resources:
  package:
    type: task
    properties:
      effect_key: { parameter: effect-key }
      observe:
        working_directory: "~/"
        inherit_env: [PATH]
        run:
          script:
            source: { store: tools, path: brew-tool.sh }
            helpers: []
            interpreter: { executable: /bin/sh, arguments: [] }
            arguments: [observe, { parameter: formula }]
      apply:
        working_directory: "~/"
        inherit_env: [PATH]
        run:
          script:
            source: { store: tools, path: brew-tool.sh }
            helpers: []
            interpreter: { executable: /bin/sh, arguments: [] }
            arguments: [apply, { parameter: formula }]
      remove:
        working_directory: "~/"
        inherit_env: [PATH]
        run:
          script:
            source: { store: tools, path: brew-tool.sh }
            helpers: []
            interpreter: { executable: /bin/sh, arguments: [] }
            arguments: [remove, { parameter: formula }]
```

```yaml
schema_version: 10
id: workstation
includes:
  - id: brew-tool
    as: fd
    with: { formula: fd, effect-key: "homebrew:fd" }
  - id: brew-tool
    as: ripgrep
    with: { formula: ripgrep, effect-key: "homebrew:ripgrep" }
resources: {}
```

The script takes a fixed operation and a formula as separate arguments. The author validates the formula against the supported names before passing it as a package-manager operand and uses an option terminator if supported. The configuration pairs each formula with the key for that same package effect. The aliases produce the independent resource IDs `workstation/fd/package` and `workstation/ripgrep/package`. Equal resolved keys on these distinct IDs block the Plan.

After apply, changing an argument or the key under the same alias changes the definition hash and blocks automatic update. Using a new alias with the same key also blocks while the old Known entry holds the key.

1. Omit the old include and apply a Plan before adding the replacement. Under the applicable planning conditions, `remove_task` uses the recorded removal definition, or a persistent task uses `release_task` to drop its Known entry.
2. After the old Known entry is gone, add the updated include and apply a separate Plan. If a persistent release leaves an effect that satisfies the new observe, apply blocks adoption.

[Explicit adoption](adoption.md) can register an already satisfied task after permission to observe and separate batch confirmation. It requires a capture-free apply definition, resolvable managed data, a complete immutable artifact, and an unambiguous effect key. A Known task prerequisite is verified with its recorded observe and artifact. An explicitly permanent grant may be saved even if adoption later fails.

## Durable effects and execution

State schema 10 requires the `manual_resolutions` array in addition to resources, applied topology, and active operation. A closed task Known effect records environment configuration ID, observe hash, normalized old observe, optional effect key, mandatory `{hash, path}` artifact, removal mode, `managed_data`, and `origin: execution | manual_resolution | adoption`. Manual origin requires a matching audit `resolution_id`.
Adoption origin requires an empty `managed_data` map, no `resolution_id`, and a valid artifact whose apply definition has no capture fields.
It is permitted in schema-9 and schema-10 Known and its pre-operation copies, including the pre-resolution Known delta and old effects in both audit snapshots.
A new task action result and the post-resolution Known delta retain their execution or manual-resolution provenance respectively.
Schema-7 and schema-8 history reject adoption origin.

A persistent task also retains old observe and an artifact. A bundle contains old observe, old remove if any, and fixed execution/script/helper material. Its content hash and state-directory-relative path must match. It is durable before execution, independent of current profile/store; referenced bundles are never GC'd. Only unreferenced bundles may be collected, and GC failure does not undo a successful state commit.

Apply task actions are `run_task`, `remove_task`, and `release_task`. Their closed records are defined below. Schema 10 also accepts `update_task` in dedicated [update operations](state-and-recovery.md#task-update-operation-records). The existing operation ID, Desired hash, graph, schedule, and statuses remain. `resolved` is an additional terminal status only for manual task resolution. Missing old materials are invalid and must not be replaced from current profile/store.

### Closed normalized execution and Known records

All persisted task objects reject unknown fields and explicit `null` except where this section requires null. Optional fields are omitted, not serialized as null. A persisted execution is the closed object `{run, working_directory, inherit_env, stdin, timeout_seconds?}`. `working_directory` is a normalized absolute path; `inherit_env` is a sorted duplicate-free array of variable names; `stdin` is `closed` or `inherit`; observe must use `closed` and has required effective `timeout_seconds` (15 if omitted in the declaration). Apply/remove omit `timeout_seconds` when no deadline is declared. `run` has exactly one of `process`, `shell`, or `script`. Process and shell have exactly the fields in [Declaration and resolution](#declaration-and-resolution); normalized script has exactly `{source: {path, hash}, helpers: [{path, hash}, ...], interpreter: {executable, arguments}, arguments}`.

Persisted executable specifications and string arguments preserve their exact values without environment expansion. Persisted argument lists contain strings and, for remove process or script arguments, may also contain the closed `{managed_data: <key>}` mapping. Parameter references are resolved to strings before persistence.

Each script `path` is its normalized relative name within the source store, using the `/`-separated [source path syntax](file-link.md#source-resolution) on every platform, and `hash` is the source bytes' `sha256:<lowercase-hex>`. Store IDs are not persisted or hashed. Each script/helper pair must occur in the referenced artifact. After resolution, identical repeated helper declarations with the same role, normalized path, and bytes coalesce; the persisted helper list is sorted by `(path, hash)` and duplicate-free. A helper or script source using the same role and path with different bytes is invalid before bundle creation or launch. A capture declaration, when present, is the closed map from unique field name to `{source: "stdout_json", pointer, type, secret: false, max_bytes?}`; `max_bytes` is required exactly for string fields. No capture definition appears in observe or remove. Persisted execution and capture values have the same validation as their resolved declaration; declaration defaults are made explicit before hashing or persistence.

The `resources.<resource-id>` task member has exactly `definition_hash` and `effect`. Its effect is the closed object below. The optional `effect_key` and manual-only `resolution_id` are omitted when inapplicable. `managed_data` is a closed mapping from declared capture field name to a JSON string, signed 64-bit integer, or boolean of exactly the declared type; it is `{}` when no fields were captured. A string obeys its declared UTF-8 byte limit. Null, arrays, objects, floating-point numbers, out-of-range integers, undeclared keys, incomplete capture sets, and raw stdout/stderr are invalid. The referenced artifact and its apply capture declaration validate each value. `origin: "manual_resolution"` requires `resolution_id`; both execution and adoption forbid it. The referenced audit item must be an `applied` choice whose `known_delta.after` is this same complete Known member. No task Known exists without a valid artifact, including a persistent task.

```json
{
  "definition_hash": "sha256:<64 lowercase hex digits>",
  "effect": {
    "kind": "task",
    "environment_config": "/absolute/path/config.yaml",
    "observe_hash": "sha256:<64 lowercase hex digits>",
    "observe": {"run": {"process": {"executable": "/bin/check", "arguments": []}}, "working_directory": "/work", "inherit_env": [], "stdin": "closed", "timeout_seconds": 15},
    "effect_key": "example:key",
    "artifact": {"hash": "sha256:<64 lowercase hex digits>", "path": "resources/root/item/sha256-<64 lowercase hex digits>"},
    "removal": {"kind": "remove"},
    "managed_data": {},
    "origin": "execution"
  }
}
```

The angle-bracket values above are explanatory placeholders, not literal valid hashes or paths. `removal` is exactly `{kind: "remove"}` or `{kind: "persistent"}`. The task effect's `observe` and removal mode must equal the artifact's normalized values, and its observe hash must recompute from that observe and pinned file hashes. The `definition_hash` must recompute from the artifact's observe/apply/removal definitions and the effect's optional effect key. A later profile is never used to validate or recompute old Known.

### Artifact bundle wire format and reference

The artifact is an immutable directory at `resources/<fully-qualified-resource-id>/sha256-<manifest-hash>` beneath the state directory. The fully qualified ID is split into its validated identifier components; no `.` or `..`, absolute path, alternate separator, or symlink/reparse component is accepted. The state reference is exactly `{hash: "sha256:<manifest-hash>", path: "resources/<fully-qualified-resource-id>/sha256-<manifest-hash>"}`. The directory contains exactly `manifest.json` and a `files` directory. For every manifest file entry `{role, path, hash}`, the bundle contains one regular byte file at `files/<role>/<path>`, where `role` is `observe`, `apply`, or `remove` and `path` is the normalized source-store-relative name. Role directories exist only when their entries require them; the `files` directory exists even for an empty file list. Intermediate directories are ordinary directories. Every component and final file is checked without following symbolic links, junctions, or reparse points and must have the expected kind and safe association. No undeclared entry or alias is accepted before use or GC.

`manifest.json` is the UTF-8 JCS serialization of the closed object `{format: "loadout.task-artifact.v1", observe, apply, removal, files}`. `observe` is the normalized execution; `apply` is `{execution, capture?}` with the normalized apply execution and optional closed capture map; `removal` is either `{kind: "persistent"}` or `{kind: "remove", execution}` with the normalized old remove execution. `files` is sorted by `(role, path)` and contains exactly one `{role, path, hash}` for each distinct role and path referenced by a script source or helper in those executions. Within one role, repeated declarations of the same path and bytes coalesce; the same path with different bytes is invalid before bundle creation or process launch. Different roles may retain different bytes at the same path. Each `files/<role>/<path>` file's bytes must hash to the entry's `hash`; no listed file may be missing. The manifest hash is SHA-256 of the exact `manifest.json` bytes. The bundle path's digest, reference hash, manifest hash, role/path entries, and every file hash must agree. The bundle is fully written, flushed, reopened, and validated before a task operation can reference it; its final name is published without replacing an existing entry. Failure before durable publication cannot create a new operation or launch a task. A changed or unprovable bundle blocks normal reading/recovery and is never repaired from a profile or store.

For example, a process-only persistent task has `files: []` and `removal: {"kind":"persistent"}`. A script task includes each normalized `{path, hash}` used by its source and helpers with the matching role in the manifest, and copies their bytes to `files/<role>/<path>`. To launch a script, the runner passes the fixed absolute path `<validated-bundle>/files/<role>/<source.path>` as the one script-path argument after interpreter arguments and before script arguments. A script can locate declared helpers by paths relative to its own directory within the same role tree. Its explicit `working_directory` remains the child process's current directory; a script's cwd-relative helper references remain the author's responsibility. The runner does not add helper paths or environment variables. Desired observe before a durable apply uses the same verified role-scoped layout in a disposable off-managed temporary bundle; it leaves state, target, store, and runtime configuration unchanged except for an explicitly chosen permanent approval. For an old Known task, observe and remove always use its validated durable bundle, including after the original profile or store has been removed; they never fall back to current store bytes. Artifact creation precedes execution; the old Known reference changes only after a verified run and atomic state commit. The repository may collect only a bundle referenced by neither Known nor an active operation, and must recheck that absence and the exact owned bundle before deletion. A failed collection never rolls back a committed Known update.

For Windows script launches, Loadout passes an ordinary drive path when a bundled script's extended drive path has a supported ordinary spelling within the Win32 path length limit. Before using that spelling, it verifies the path without following links or reparse points and checks that both spellings identify the same file. Script verification and the stored bundle representation use their original paths.

A process-only persistent bundle has this complete manifest shape; the directory name is computed from the JCS bytes of this object:

```json
{
  "format": "loadout.task-artifact.v1",
  "observe": {"run": {"process": {"executable": "/bin/check", "arguments": []}}, "working_directory": "/work", "inherit_env": [], "stdin": "closed", "timeout_seconds": 15},
  "apply": {"execution": {"run": {"process": {"executable": "/bin/install", "arguments": []}}, "working_directory": "/work", "inherit_env": [], "stdin": "closed"}},
  "removal": {"kind": "persistent"},
  "files": []
}
```

### Task action wire format

A task action is one entry in the existing operation `actions` map and retains the common graph-selected action role, topology authority/delta, status, and skip reason defined in [State and Recovery](state-and-recovery.md#applied-lifecycle-topology-and-operations). Its flat action object additionally has the following closed task fields. `old_effect` is only the complete task Known **effect** copied from pre-operation Known; it does not contain `definition_hash`. `old_definition_hash` is present exactly when `old_effect` is present and equals the pre-operation Known definition hash. `final_effect` is a **static template**, containing exactly the task effect fields shown above except `managed_data`, `origin`, and `resolution_id`; it is not a Known record until verified capture values are durable. Both effect objects retain their own environment IDs and old observe definitions. `artifact` is the reference for the execution this action needs; it must equal the final effect's artifact for `run_task` and the old effect's artifact for removal/release. `definition_hash` identifies the desired definition for a run and becomes the new Known definition hash on success; for removal/release it equals `old_definition_hash`. The precondition/postcondition objects are closed `{kind: "task_observation", source: "old" | "desired", result: "satisfied" | "unsatisfied"}` or, for release postcondition only, `{kind: "known_absent"}`. `source: "old"` uses `old_effect.observe`; `source: "desired"` uses `final_effect.observe`. The precondition stores the exact observed result selected by planning; executor rechecks it without changing action kind. The action's recorded topology delta uses the existing closed state schema, never a newly inferred delta.

| Kind | Required task fields and predicates | Forbidden task fields |
| --- | --- | --- |
| `run_task` | `environment_config`, `definition_hash`, `final_effect`, `artifact`, `execution` (normalized apply), optional `capture` declaration, `precondition: desired/unsatisfied`, `postcondition: desired/satisfied`, `launch_attempted`, `verified_outcome`; `old_definition_hash` and `old_effect` exactly when Known existed at planning. | File target/source/temporary fields, superseded or handoff IDs, and either old field for first run. |
| `remove_task` | `environment_config`, `definition_hash`, `old_definition_hash`, `old_effect`, `artifact`, `execution` (normalized old remove), `precondition: old/satisfied`, `postcondition: old/unsatisfied`, `launch_attempted`, `verified_outcome`. | `capture`, `final_effect`, file target/source/temporary fields, superseded or handoff IDs. |
| `release_task` | `environment_config`, `definition_hash`, `old_definition_hash`, `old_effect` with persistent removal, `artifact`, `precondition: old/satisfied` or `old/unsatisfied` as observed, `postcondition: known_absent`, `launch_attempted: false`, `verified_outcome: null`. | `execution`, `capture`, `final_effect`, every process-launch or file target/source/temporary field, superseded or handoff IDs. |

A first-run `run_task` action therefore has no `old_effect`; its `final_effect` contains the fixed artifact and old-observe definition but no `managed_data` or `origin`. It records `precondition: {"kind":"task_observation","source":"desired","result":"unsatisfied"}`, `postcondition: {"kind":"task_observation","source":"desired","result":"satisfied"}`, `launch_attempted: false`, and `verified_outcome: null` when pending. A `release_task` action instead records the complete persistent `old_effect`, `postcondition: {"kind":"known_absent"}`, and neither `execution` nor a `final_effect`.

For all three kinds, `resource_id`, `kind`, `status`, the typed predicates, and the common graph/topology fields are required. The action `environment_config` equals the final effect's ID for a run and old effect's ID for removal/release. For a repeated run, `{old_definition_hash, old_effect}` must equal the complete pre-operation Known member, while `definition_hash` must equal the desired final definition hash; neither fact authorizes replacing Known before success. For remove/release, `{old_definition_hash, old_effect}` must equal the complete pre-operation Known member for the same resource ID, and `definition_hash` must equal `old_definition_hash`. The action `execution` is fixed before launch and equals the apply or remove execution in its referenced artifact. A run's optional `capture` declaration equals the artifact's apply capture map; remove forbids it. Only names of managed-data references, never resolved values, may occur in remove execution arguments. Runtime environment values, stdin contents, and raw process output are forbidden in every record.

`verified_outcome` is null or the closed object `{exit_code: 0, post_observation, managed_data}`. `post_observation` is exactly `{kind: "satisfied"}` for run or `{kind: "unsatisfied"}` for remove, derived from the recorded observe; the object contains no diagnostic text or output. `managed_data` is the complete validated capture map for run and `{}` for remove. Capture values are absent from all action fields before a verified outcome is durably stored; an empty or partial capture result is not a provisional Known. On `run_task` success the repository composes final Known from `definition_hash`, the immutable `final_effect` template, `verified_outcome.managed_data`, and `origin: "execution"`, in the same atomic commit as action success and topology delta. A later observation never reconstructs a lost outcome or capture value. On `remove_task` success it removes old Known and its authorized topology facts. No template or outcome is recomputed from current profile/store during recovery.

| Action kind and status | Allowed progress fields | Required state relationship |
| --- | --- | --- |
| Process action `pending` or `skipped` | `launch_attempted: false`, `verified_outcome: null` | Old Known, if any, is retained; no task effect committed. |
| Process action `running` | `launch_attempted: false` or `true`; outcome null, or `true` with complete durable outcome | Outcome-bearing running state awaits atomic success commit; no outcome-bearing action is retried. |
| Process action `failed` | `launch_attempted: false`, outcome null | Proven prelaunch failure; old Known retained. |
| Process action `uncertain` | `launch_attempted: true`, outcome null | Old Known retained; no automatic rerun. |
| Process action `succeeded` | `launch_attempted: true`, complete durable outcome | Recorded Known/topology update has committed atomically. |
| Process action `resolved` | `launch_attempted: false` or `true`, outcome null; or `true` with a complete pre-existing durable outcome | Exactly one matching manual audit item exists. Any pre-existing outcome remains unchanged, including when the user's choice is `removed` or `forget-known`; it never turns `resolved` into automatic success. |
| `release_task` `pending`, `running`, `failed`, `skipped`, `uncertain`, `succeeded`, or `resolved` | `launch_attempted: false`, outcome null | `succeeded` has removed old Known with exact topology delta; `resolved` has one matching manual audit item; every other status retains old Known. |

Invalid kind/field/status combinations, a nonnull outcome without durable launch attempt, a succeeded process action without complete outcome, a failed process action after launch attempt, an outcome whose observation contradicts the kind, a capture map inconsistent with the artifact, or a Known/topology state inconsistent with progress is invalid state before observation or recovery. A completed `verified_outcome` may be committed during recovery without a new observe permission; no outcome-bearing action can be classified from a later observation alone.

Preflight checks all action inputs, approvals, artifacts, executable resolution, and state writability before a new operation. The executor reobserves recorded conditions and rechecks path/store inputs immediately before each action. A changed condition rejects the action; it does not select another. The state repository durably sets `launch_attempted` immediately before process-launch attempt; `false` proves no attempt, while `true` does not prove successful launch. `verified_outcome` is null or a closed durable fact with exit 0, required post-observation (`satisfied` for run, `unsatisfied` for remove), and validated managed data. Only that fact permits atomic Known, progress, and topology commit. No post-observation alone can fabricate a lost exit result. `release_task` commits recorded state-only removal atomically after its recheck.

| Recorded condition | Classification and durable effect |
| --- | --- |
| Preflight/confirmation rejection or proven failure before launch | No new operation before recording; recorded action fails and old Known stays. |
| Exit 0 plus durable verified outcome | Commit recorded Known, progress, and topology atomically; replace old Known only now. |
| Post-launch nonzero exit, bad postcondition, or invalid capture | `uncertain`; retain old Known and active operation; stop later actions. |
| Post-launch timeout, stop, or exit result lost before durable outcome | `uncertain`; never infer success from observe alone or retry automatically. |
| Prelaunch unapproved, timed out, unavailable, or conflicting observe | Block launch; retain active recovery barrier when relevant. |
| Postlaunch unapproved, timed out, unavailable, or conflicting observe | `uncertain`; retain old Known and operation. |
| Missing or invalid required old observe/artifact | Stop as inconsistent state; retain old facts for manual resolution. |
| Confirmed `release_task` with matching state premise | Commit Known/topology/progress removal without process; recover from recorded facts only. |

An uncertain task blocks fresh apply. Earlier verified actions are not rolled back. Normal drift reapplication is possible only in a fresh Plan after all unresolved operation barriers are closed.

### Task update action records

An `update_task` action is a [schema-10 operation record](state-and-recovery.md#task-update-operation-records). It requires the common task fields `kind`, `resource_id`, `environment_config`, `definition_hash`, `old_definition_hash`, `old_effect`, `artifact`, `execution`, both predicates, `launch_attempted`, `verified_outcome`, and `status`. It also requires `update_artifact` and `update_prerequisites`. These fields and the kind are exclusive to schema-10 update operations. Both definition hashes equal the complete old Known definition hash. The old effect and `artifact` match Known exactly, with an empty managed-data map, a valid old observe, and an artifact with no apply capture. The action's environment configuration ID selects approval for the recorded old observe and can differ from the old Known effect's configuration ID. `execution` is the normalized update execution. Both predicates are `{"kind":"task_observation","source":"old","result":"satisfied"}`. The record forbids `capture`, `final_effect`, managed data arguments, and file-effect fields.

`update_artifact` uses the same validated reference path scheme as the old artifact but names a separate immutable bundle. Its exact JCS manifest is `{format:"loadout.task-update-artifact.v1",execution,files}`. The execution equals the action's execution. The `files` array contains the exact sorted source and helper inventory with the single role `update` and regular files at `files/update/<path>`. For a process or shell execution this array is empty. The same no-follow path, hash, exact-tree, synchronization, and no-replacement rules apply as for the existing bundle. The repository verifies both references before accepting active update records and retains both through closure. After closure it may collect a bundle referenced only by historical audit snapshots. An absent historical-only bundle is allowed. A present malformed or mismatched historical bundle is rejected.

A verified outcome is `{"exit_code":0,"post_observation":{"kind":"satisfied"},"managed_data":{}}`. A pending, skipped, or failed action has no launch attempt or outcome. A running action may have no attempt, an attempt with no outcome, or an attempt with a verified outcome. An uncertain or resolved action requires an attempt and no verified outcome. Succeeded requires an attempt and a complete durable verified outcome. Every active status requires the same exact old Known. A satisfied observe alone cannot establish a lost result.

## Manual resolution

`resolve` addresses one `running` or `uncertain` task action in the current operation. Without `--as`, it previews recorded premises and postconditions, typed current observation or reason unavailable, old Known, and artifact state without a lock or Loadout write. With `--as`, it locks and rechecks the exact operation and action IDs, record, state, observation, and choice. A change rejects publication. It presents the intended state delta and requires confirmation or `--yes`. It runs only the applicable observe under saved or one-time approval. Neither form saves approval. `--yes` without `--as` is an argument error and never grants observation permission.

| Choice | Eligibility and update |
| --- | --- |
| `applied` | Unresolved `run_task` with complete final effect and artifact; any declared capture values must exist in a complete durable `verified_outcome`. Record final Known and authorized topology. |
| `removed` | Unresolved `remove_task` with matching old Known and ID; remove old Known and authorized topology. |
| `forget-known` | An unresolved run, removal, or release, including a first run without old Known. After explicit user judgment remove any old Known and its topology and leave possible external effects unmanaged. |
| `keep-known` | An unresolved `update_task` with a recorded launch attempt and no durable verified outcome. Require exact old Known, verified recorded material, and a satisfied observation under the recorded update approval. Preserve Known and applied topology exactly. |

`keep-known` is the only choice available for an update. Use the recorded update environment configuration ID together with the old Known observe hash and the resource ID for approval. The operator must confirm that management can continue under the existing removal contract.

The repository atomically appends an immutable `manual_resolutions` audit item with opaque resolution ID, operation/action IDs, choice, typed observation or unavailable reason, user-judgment origin, and exact Known/topology delta, without raw output. It marks the selected action `resolved`, never `succeeded`. In the same update it skips all remaining pending actions: those reachable from it through direct graph edges or stage barriers, including empty stages, use `dependency` and its action ID; independent pending actions use `global_abort` and its action ID. Schedule order alone does not imply dependency. Existing skips and succeeded/failed actions and effects remain. Other running/uncertain actions keep the operation active. Remove it only when every action is succeeded, failed, skipped, or resolved; a later apply makes a fresh Plan.

### Closed manual-resolution audit record

`manual_resolutions` is an append-only array of closed records. Each item has exactly `{id, operation_id, action_id, resource_id, choice, observation, origin, known_delta, topology_delta, resolution_context}`. IDs are nonempty opaque strings; `id` and the `(operation_id, action_id)` pair are each unique across the complete array, including entries from closed operations. `choice` is `applied`, `removed`, `forget-known`, or schema-10 `keep-known`; `origin` is exactly `user_judgment`. `observation` is exactly one of `{kind: "satisfied"}`, `{kind: "unsatisfied"}`, `{kind: "unobserved"}`, `{kind: "inspection_error", reason: "command_error" | "timeout" | "conflict" | "unavailable"}`, or `{kind: "unavailable", reason: "missing_old_observe" | "missing_artifact"}`. It carries no diagnostic output, environment value, command exit text, or invented success claim.
If both the old observe and its artifact are missing, the audit uses `missing_old_observe`; this reason also permits the historical artifact-absence check below.

New schema-10 items have the closed `resolution_context` object `{operation_schema_version, operation_before, operation_after, topology_before}`, with integer `operation_schema_version: 10`. Both snapshots use the closed schema-10 operation with its own required integer `schema_version: 10`. Preserve the exact predicates, effects, guard and progress facts, and recorded graph and schedule.

Historical schema-8 and schema-9 contexts retain their recorded integer operation schema version and two closed snapshots with the same required integer version. Preserve their recorded Desired hashes and existing choice and record validation rules.

An unversioned context is the closed historical object `{operation_before, operation_after, topology_before}`. Both snapshots lack an operation `schema_version` field and use strict schema-7 historical action, predicate, progress, graph, and schedule validation, with the original `loadout.resolved-desired.v7` hash domain and without Directory Copy. Preserve migrated snapshots and their recorded hashes exactly. Omission chooses only this historical form. Reject null or unknown version values and any snapshot whose operation version or shape disagrees with the context, including a mixed pair with no Directory Copy actions. The historical operation decoder has no active-operation entry point and supplies no current ownership proof.

Each `operation_id` has one generation across the entire audit array, including nonadjacent items and closed operations. Compare the generation selected for every item sharing that ID as part of continuity validation. If an active operation has that ID, its generation must agree with every matching item. Reject any mismatch before observation or recovery. This applies even when all three version fields have been removed from one item and that item passes schema-7 validation in isolation.

For a closed operation represented by a single item with all three version fields absent, a complete valid schema-7 shape and successful replay and reference validation suffice for historical acceptance. When an operation without Directory Copy fits that shape after all three fields have been removed, the reader cannot distinguish it from migrated schema-7 history using that item alone. `desired_hash` stores only the digest, which carries no readable generation marker. This compatibility rule grants only historical acceptance.

In every generation, `operation_before` is an exact copy of the complete `active_operation` immediately before this resolution, including every recorded action, status, skip reason, graph, and schedule. `operation_after` is the complete operation after the selected action becomes `resolved` and pending actions are classified, before any all-terminal operation closure removes it from `active_operation`. `topology_before` is an exact copy of `applied_lifecycle_topology` immediately before resolution. The selected action in `operation_before` must be `running` or `uncertain` and match the audit operation, action, resource, and `known_delta.before` facts. The snapshots contain no runtime environment values, raw process output, or current profile/store material. They remain immutable historical evidence after the active operation closes.

`known_delta` is the closed object `{resource_id, before, after}`. `before` and `after` are each null or one `resources[resource_id]` Known member, and every nonnull member must match `resource_id`. `after` is always complete; `before` is complete except for the selected action's recorded missing old observe under the `missing_old_observe` audit reason. `applied` requires a `run_task`, complete final `after` with `origin: "manual_resolution"` and `resolution_id` equal to this audit item's `id`, and `before` equal to the pre-resolution Known member or null for first run. `removed` requires a `remove_task`, matching old `before`, and null `after`. `forget-known` requires an unresolved run, removal, or release, matching old `before` when one exists, and null `after`. A first-run forget has both null. `topology_delta` uses the existing closed [state delta schema](state-and-recovery.md#applied-lifecycle-topology-and-operations) and records the exact delta applied. `applied` and `removed` use only the selected action's authorized planned facts. First-run forget publishes no topology fact. An old-Known forget uses a distinct manual-resolution delta that removes only that Known member and its related recorded topology facts, including any required empty-barrier cleanup; it never publishes the action's planned additions. The repository validates the delta against the choice, old Known, and current applied topology before the atomic update.
`keep-known` requires a matched `update_task`, complete equal `before` and `after` Known members, `{kind:"satisfied"}` observation, and an empty topology delta. An attempted unresolved launch is required. A durable outcome must be finalized by recovery. No missing-material exception applies while the update operation is active. If replacement succeeds but the directory flush fails, report that the audit and resolution were published and their durability could not be confirmed.

An `applied` resolution for a run with declared capture requires a complete durable `verified_outcome` holding every capture value; its `after.effect.managed_data` must equal those values exactly. A missing, partial, or reconstructed capture is never accepted. A run without capture uses `{}`. This restriction applies even if the user observes a satisfied effect after launch.
Manual resolution never creates or changes `verified_outcome`. A `removed` or `forget-known` choice may close an otherwise eligible unresolved task action whose validated outcome was already durable; the choice-specific Known/topology delta, rather than that outcome, determines the state update. The audit retains the user's choice, and the action remains `resolved` rather than `succeeded`.

The update appends the audit item, marks the selected action `resolved`, applies its Known/topology delta, and skips remaining pending actions in one atomic state replacement. While its operation remains active, exactly one audit item with matching operation/action/resource IDs must exist for each `resolved` action, and no audit item may claim a different choice or delta. A later closed operation leaves its audit entries in the array; their `operation_id` and `action_id` remain historical identifiers rather than references to a current operation. Any current Known with manual origin must have a resolution ID resolving to exactly one `applied` audit item whose `known_delta.after` equals that Known member. Every historical old Known with manual origin must refer to an earlier `applied` audit for the same resource. This includes `known_delta.before` and every action's `old_effect` and `old_definition_hash` in the retained operation snapshots. The Known facts must match the earlier audit's `after`, allowing only the recorded missing-old-observe exception. An audit `after` that was later replaced or removed remains valid historical evidence; it need not still appear in current Known. For every audit, the reader validates the copied operation's closed action and graph records, checks the selected action against the audit's Known delta, and replays the choice's exact authorized topology delta from `topology_before`. Historical audit snapshots and `resolved` actions retained in an active operation have two narrow exceptions: their recorded old observe may be absent when the matching resolution audit records `missing_old_observe`, and an artifact referenced only by those historical records may be physically missing. A present but changed or malformed bundle remains invalid. Current Known and unresolved active actions must still have complete old observes and valid retrievable artifacts, even if they share a reference with a `resolved` action. Duplicate IDs, mismatched references, unsupported choice/action pairs, impossible before/after shapes, unauthorized topology changes, and raw output fields are invalid state before observation or recovery.

The reader recomputes direct and barrier reachability from `operation_before` and requires `operation_after` to equal the result of marking the selected action `resolved` and classifying every pending action, while preserving every other recorded action fact and prior skip reason. In a mixed schema-8, schema-9, or schema-10 operation this preserves every Directory Copy predicate, manifest, guard and progress fact, and all non-pending Directory Copy outcomes. The only changes to pending Directory Copy actions are the authorized skip statuses and reasons. Validate both snapshots structurally and replay the audit without observing historical file Targets or temporary paths. If the operation remains active, its current facts must agree with the latest applicable `operation_after` except for later validated progress. If it closes, the audit snapshots retain the same check without requiring an active operation. The reader validates manual topology changes in audit append order and uses each pre-resolution snapshot to place automatic commits relative to those changes.

For example, a first-run `forget-known` record has `choice: "forget-known"`, `known_delta: {"resource_id":"root/item","before":null,"after":null}`, `origin: "user_judgment"`, and an empty authorized topology delta. Its observation may be `{kind: "unavailable", reason: "missing_artifact"}`. The user judgment does not assert that the external effect is absent.

Missing old observe or artifact never permits substitution from current definitions. For a run, removal, or release, the dedicated resolution reader may relax only a missing old observe or physically missing referenced artifact for the selected action. If current Known for that same resource ID has the same missing old observe or references the exact same missing artifact, the reader may defer only that Known member's corresponding check; it still validates all other fields, hash syntax, ID, equality of the remaining action/Known facts, audit references, and every other state invariant. A different missing reference, changed bundle, malformed manifest, or unrelated Known/action remains invalid. Preview reports the deferred absence, and a confirmed `forget-known` removes that Known and its authorized topology facts atomically so the normal reader can validate the result. `applied` still requires a complete valid final artifact and durable data; `removed` requires matching old Known and may use this narrow exception after explicit user judgment. The atomic resolution may leave the selected `resolved` action's missing old observe or artifact in an active operation only as audit-linked history; no current Known or unresolved action may depend on it. On a first-run interrupted action with missing capture or artifact, the next Plan treats it as Known-absent: `unsatisfied` permits a new run, `satisfied` blocks adoption, and unknown observation blocks. Manual resolution is not general state repair.

## Command and outcome boundaries

[CLI](cli.md), [Inspection](inspection.md), and [Configuration](configuration.md) own syntax, approval storage, and output details. `plan`, dry run, `status`, and `diff` may write only the machine-local runtime file when the user explicitly chooses permanent observe approval. `validate` never runs observe or seeks approval. Any authorized observe program may itself have side effects, which must be distinguished from Loadout's own writes. Before ordinary apply recovers an old operation, it gathers approval for all required old and new observes; no approval blocks recovery and new work. A durable verified-outcome commit that needs no new observe needs no new approval. Apply finalizes a running update with complete durable verification before collecting fresh-plan approvals. A running update without that evidence follows the ordinary approval ordering. For fresh planning, the approval list uses the Known task observations that durable outcomes will leave after recovery. It includes the final observation of a verified run and excludes the superseded observation of a verified run or removal. For a running release, the approval list includes its recorded old observe for recovery and the Desired observe needed if the release succeeds and fresh planning proceeds. After recovery, apply replans, preflights, and separately confirms execution. `--yes` covers execution confirmation only.

Blocked plan/dry run and apply without approval return 2; task execution failure or uncertain returns 1; status/diff report partial observations and return 1 if any needed observe is unavailable. Failed permanent-approval publication returns 1 and launches no affected observe. Static invalid `validate` returns 2. Resolution success is 0, invalid input or declined confirmation is 2, and state-publication failure is 1. Diagnostics distinguish command launch from observation, exit/timeout/truncation, author trust limits, and Loadout's own write scope.
