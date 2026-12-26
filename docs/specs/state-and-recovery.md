# State and Recovery Specification

## Scope

This specification defines current durable state, operation records, exclusive locking, atomic commits, applied lifecycle topology, and recovery after interruption for file-link, file-copy, DirectoryLink, and task resource effects. [Tasks](task.md#closed-normalized-execution-and-known-records) owns the closed task Known format, [task actions](task.md#task-action-wire-format), [artifacts](task.md#artifact-bundle-wire-format-and-reference), and [manual audit](task.md#closed-manual-resolution-audit-record).

Normal commands use only the current state schema. The explicit schema-3-to-4-to-5-to-6-to-7 authoring operation is defined by [Migration](migration.md).

## Read by Task

Use these routes to locate the owning sections. For a resource mutation, also read its [resource specification](README.md#read-by-concern) and the [Lifecycle](lifecycle.md) contract.

| Task | Start here | Continue with |
| --- | --- | --- |
| State decoding or hash changes | [Current State Schema](#current-state-schema), [Current Canonical Hashes](#current-canonical-hashes) | [Applied Lifecycle Topology and Operations](#applied-lifecycle-topology-and-operations) for graph or topology fields. |
| Action-record shape or durable progress | [Operation Record](#operation-record), then [File Effect Action Records](#file-effect-action-records), [Directory-Link Operation Records](#directory-link-operation-records), [Directory Copy Operation Records](#directory-copy-operation-records), or [Tasks](task.md#durable-effects-and-execution) | [Applied Lifecycle Topology and Operations](#applied-lifecycle-topology-and-operations) for scheduled actions and topology facts. |
| State locking or publication | [Locking](#locking), [Commit Protocol](#commit-protocol) | [Mutation Result Classification](#mutation-result-classification) when a target mutation may have occurred. |
| Interrupted action or recovery | [Failure and Recovery](#failure-and-recovery), [Mutation Result Classification](#mutation-result-classification) | [Operation Record](#operation-record), the applicable [file](#file-effect-action-records), [directory-link](#directory-link-operation-records), [directory-copy](#directory-copy-operation-records), or [task](task.md#durable-effects-and-execution) record, and [Commit Protocol](#commit-protocol). |

## State Files

The state repository owns these files in the platform state directory defined by [Configuration](configuration.md):

```text
state.json
state.lock
```

`state.json` is UTF-8 JSON.
Task artifacts are immutable content-addressed bundles beneath the state directory; the [task artifact contract](task.md#artifact-bundle-wire-format-and-reference) governs their durability, references, and collection. They are not an alternative state file or ownership proof.
If it does not exist, Loadout starts with an empty current Known state.
The state directory and lock file may be created by a non-dry-run apply or interactive adoption.

If `state.json` is unreadable, invalid JSON, has an unsupported schema version, or violates an invariant, Loadout MUST abort before it inspects a managed target or creates a mutation.
It MUST NOT repair, migrate, or overwrite the state automatically.

## Current State Schema

Normal lifecycle and inspection commands use this schema for every state document they read.
`state.json` has `schema_version: 10`; every earlier version and every unknown future version are invalid.
The state repository rejects an invalid state version before target inspection, operation recovery, planning, state rewrite, or any target mutation.
It does not decode the older document for conversion, recalculate its hashes, reinterpret an active operation, or write a replacement state file.
Only the explicit migration operation in [Migration](migration.md) may parse a supported older state document.

An absent state file is an empty Known state.
An existing older state file is not an empty state: it is an error that preserves the file and prevents a new plan.
Its recorded effects and active operation are not ownership evidence and MUST NOT be observed, adopted, recovered, removed, replaced, or otherwise acted upon.

The logical Known-state structure is:

```json
{
  "schema_version": 10,
  "resources": {
    "base/nvim-config": {
      "definition_hash": "sha256:...",
      "effect": {
        "kind": "directory_link",
        "source_path": "/home/example/dotfiles/nvim",
        "target_path": "/home/example/.config/nvim",
        "link_target": "/home/example/dotfiles/nvim"
      }
    }
  },
  "applied_lifecycle_topology": { "current": [], "historical": [] },
  "active_operation": null,
  "manual_resolutions": []
}
```

`schema_version`, `resources`, `applied_lifecycle_topology`, `active_operation`, and `manual_resolutions` are REQUIRED.
Unknown fields are errors at every object level.
Each resource member contains exactly `definition_hash` and `effect`.
`effect.kind` is exactly `file_link`, `file_copy`, `directory_link`, `directory_copy`, or `task`.
A `file_link` records `source_path`, `target_path`, and `link_target`; a `file_copy` records `source_path`, `target_path`, and `content_fingerprint`; and a `directory_link` records `source_path`, `target_path`, and `link_target`.
[Directory Copy](#directory-copy-operation-records) records `source_path`, `target_path`, `content_fingerprint`, and the canonical `entries`. Each effect rejects fields that do not belong to its kind.
The closed task Known effect, immutable artifact reference, origin, managed data, and manual-resolution audit are defined by [Tasks](task.md#closed-normalized-execution-and-known-records). Task effects have no target path and do not receive file-effect ownership proof by implication.
Resource IDs are unique, normalized file-effect target paths are unique, and [Directory Copy subtree claims](directory-copy.md#ownership-and-path-conflicts) are disjoint. Stored absolute paths are platform-normalized without home shorthand or relative components, except task artifact references, which are validated state-directory-relative paths. Every definition hash and fingerprint has the required canonical form.
On Windows, every stored path and operation path uses the normal DOS or ordinary UNC representation in [Windows Path Representation](file-link.md#windows-path-representation).
A path alias or mismatched recorded hash is not repaired or reinterpreted to establish ownership.
File Known records verified post-conditions; a later destructive file action still requires current Actual ownership proof. Task Known may also originate from explicit manual resolution or adoption. The [task origin](task.md#closed-normalized-execution-and-known-records) records the basis of registration. A task Known record never proves exclusive ownership of an external effect.

`active_operation` is either `null` or a schema-10 action-graph operation record. Its resource-specific preconditions and postconditions retain the applicable [Directory-Link Operation Records](#directory-link-operation-records) safety shapes, [Directory Copy Operation Records](#directory-copy-operation-records), and [task action](task.md#task-action-wire-format) rules.
An unrecognized action kind, predicate, effect, field, status, or invariant is invalid state and is rejected before recovery or target inspection.

## Canonical Hashes

### Current Canonical Hashes

`definition_hash` and `desired_hash` are SHA-256 hashes of UTF-8 JSON Canonicalization Scheme (JCS; RFC 8785) values and use `sha256:<lowercase-hex>` representation.
They are not derived from source YAML or JSON serialization. Resolved paths receive no additional case, separator, or Unicode normalization while hashing.
A copy's source bytes are not a definition-hash input; its verified Known effect records the applied content fingerprint.
The exact per-effect definition value is the value owned by [File Links](file-link.md), [File Copies](file-copy.md), [Directory Links](directory-link.md#declaration-and-resolution), [Directory Copies](directory-copy.md#declaration-and-resolution), or [Tasks](task.md#hashes-and-observation).
The DirectoryLink definition is `loadout.resolved-directory-link.v1`; it includes `format`, `type`, `kind`, `operation`, `source_path`, and `target_path`, and excludes the resource ID, raw YAML, store ID, source-directory contents, metadata, and schema version.

The current desired hash is exactly the hash of this JCS value; orchestration facts are excluded:

```json
{
  "format": "loadout.resolved-desired.v8",
  "resources": [
    {
      "definition": {
        "format": "loadout.resolved-directory-copy.v1",
        "kind": "directory",
        "operation": "copy",
        "source_path": "/home/example/dotfiles/nvim",
        "target_path": "/home/example/.config/nvim",
        "type": "file"
      },
      "resource_id": "base/nvim-config"
    }
  ]
}
```

`resources` sorts lexicographically by fully qualified `resource_id`.
The resource ID is an input only to `desired_hash`; it is not an input to `definition_hash`.
Schema versions, YAML mapping order, profile discovery/include order, raw declaration syntax, store IDs, source file content, source-directory contents, and metadata are not hash inputs.
The `loadout.resolved-desired.v8` domain includes sorted file and task definitions, including Directory Copy. Directory Copy Source entries and fingerprints are separate Desired inputs excluded from this hash. Existing per-file definition hashes remain unchanged. Phase membership, dependency declarations, and their provenance are excluded. Older hash domains are not aliases and MUST NOT be accepted, recalculated, or compared to establish ownership by a normal command.

## Operation Record

An active operation records the selected work and the facts needed for recovery without rereading its original profile.
It has a newly generated opaque `id`, the [Canonical Hashes](#canonical-hashes) `desired_hash` of the original Resolved Desired set, and an `actions` object keyed by opaque action IDs.
Each action records typed resolved preconditions and postconditions, its kind, resource ID, and status; the operation also records the graph facts in [Applied Lifecycle Topology and Operations](#applied-lifecycle-topology-and-operations).
Unknown fields or invalid combinations are invalid state.

Each action status is one of:

| Status | Meaning |
| --- | --- |
| `pending` | The action has not started. |
| `running` | The start was committed, but completion is not known. |
| `succeeded` | The required post-condition was verified and the Known and authorized topology updates were committed. |
| `failed` | A definite failure was classified; prior Known facts remain unless an action-specific contract says otherwise. |
| `skipped` | The action was not attempted because a recorded dependency or global abort prevented it. |
| `uncertain` | Recorded observations cannot prove an authorized result. |
| `resolved` | A task action was closed by explicit manual resolution, not automatic success. |

`pending`, `running`, and `uncertain` are not successful states.
Only a task action may be `resolved`. It does not satisfy a successor's success premise. [Tasks](task.md#manual-resolution) defines the atomic audit, skip, Known, and topology update. Each audit retains the complete operation immediately before and after resolution and the applied topology before resolution. The normal reader validates current Known and unresolved active-action materials, then replays each audit against its retained graph, action facts, prior topology, and skip transition even after the operation closes. A `resolved` action retained in an active operation and its matching audit snapshot are historical: only their recorded missing old observe and physically missing artifact may be tolerated under that audit, when no current Known or unresolved action requires them. Present corrupt bundles remain invalid. The dedicated resolution reader's narrow exception also covers the same resource's current Known when it has the identical missing old observe or artifact reference, as defined by [Tasks](task.md#manual-resolution).

For `replace_link`, `remove_link`, and link `replace_ownership`, the precondition records the old expected link target.
For `replace_link`, and for link `replace_ownership` whose resolved link targets differ, the record also contains its unique action-local temporary sibling path and expected link target.
The temporary is not a declared resource target and is used only for the recorded replacement or safe cleanup.
A relocate action records both old and new targets and their required observations.
`replace_ownership` records `old_resource_id`, `new_resource_id`, complete old and final effects, and the applicable expected effect predicates; equal link targets have no temporary.

### File Effect Action Records

Every copy action records its effect kind, resolved source and target, planned source fingerprint, precondition, and postcondition.
A staged copy publication, every `replace_copy`, every copy `replace_ownership` with changed bytes, and every `link -> copy` effect handoff also records its action-local temporary path and fingerprint until publication completes.
For such an action, `temporary_staged` becomes true only after the temporary has been verified at its recorded path with its expected regular-file kind, fingerprint, and safe parent association.
The state repository MUST atomically persist `temporary_staged == true` before the executor performs any destructive old-effect mutation.
An eligible staged copy temporary requires that durable fact and a fresh no-follow observation of the recorded pathname, expected regular-file kind, expected fingerprint, and safe parent association.
An action MUST NOT clean up a temporary that lacks `temporary_staged == true`, even if its current pathname, kind, and fingerprint match the record.
Every copy action that creates or publishes a final copy, and every `copy -> link` effect handoff, records `publication_attempted`; it becomes true immediately before that final publication attempt.
Neither fact authorizes a Known update without the required postcondition observation.
For an action with a temporary, that temporary is part of the post-condition and must be missing before `succeeded` is committed.
A direct `create-no-replace` action has no temporary and records the final missing precondition and exact final-copy postcondition needed to classify an incomplete or otherwise unproved final entry as `uncertain`.
`replace_effect` and `replace_ownership` record both old and final effects and require the old effect's ownership predicate before any final-effect publication.

Every action contains `kind`, `resource_id`, typed `precondition`, typed `postcondition`, and `status`.
Copy publication actions additionally contain the boolean `publication_attempted`; staged copy actions additionally contain the boolean `temporary_staged`.
A `create_copy` action selected for a missing-target copy identity handoff additionally contains `superseded_resource_id`; no other `create_copy` action contains that field.
The complete `old_effect` and `final_effect` objects provide the corresponding Known-state update values; predicates repeat the exact target ownership facts needed for recovery.
`create_copy`, `replace_copy`, `relocate_copy`, `remove_copy`, `replace_effect`, and copy `replace_ownership` use the `file_copy` predicate with its fingerprint.
`create_link`, `replace_link`, `relocate_link`, `remove_link`, `replace_effect`, and link `replace_ownership` use the `file_link` predicate with its exact link target.
Staged copy publication, `replace_copy`, copy `replace_ownership` with changed bytes, and `link -> copy` have `temporary`; direct `create-no-replace`, `copy -> link`, remove, forget, and state-only identity actions do not.
Relocation additionally records distinct old and new typed effects.

| Action kind | Typed precondition | Typed postcondition | Known update |
| --- | --- | --- | --- |
| `create_link` | target missing | expected final link | record final link |
| `create_copy` | target missing | expected final copy, and temporary missing when staged | record final copy; replace a recorded superseded stale identity when present |
| `replace_link` | expected old link | expected final link and temporary missing | replace link effect |
| `replace_copy` | expected old copy | expected final copy and temporary missing | replace copy effect |
| `replace_effect` | expected complete old effect | expected complete final effect and temporary missing when final copy is staged | replace old effect with final effect |
| `relocate_link` / `relocate_copy` | expected old effect and missing new target | expected final new effect and missing old target | replace recorded target/effect |
| `remove_link` / `remove_copy` | expected old effect | target missing | remove effect |
| `forget_missing` | target missing | target missing | remove stale effect |
| `replace_ownership` | expected old effect | expected final effect | replace old identity with new identity |

`replace_ownership` records `old_resource_id`, `new_resource_id`, and complete old/final effects.
When its effects share the same target and prove the same expected link or copy fingerprint, it has no temporary and its `running` transition precedes the final ownership verification.
When both effects are copies at the same target but their fingerprints differ, it records the staged final-copy temporary, `temporary_staged`, and `publication_attempted`, then uses the sequential copy-replacement predicates and aftermath.
When both effects are links with different resolved targets, it uses the final link replacement temporary and the same strong recovery predicates as `replace_link`.
Mixed link/copy effects use `replace_effect`, not `replace_ownership`.
A `create_copy` selected for a missing-target identity handoff records `superseded_resource_id`; its successful Known update removes that stale record and records the final copy under the new resource identity.

### Directory-Link Operation Records

The [Current State Schema](#current-state-schema) defines `directory_link` as a third typed Known effect and its serialized schema version and exact JSON shape.
Its definition and ownership fields are the resolved source path, resolved target path, exact normalized link target, and definition hash in [Directory Links](directory-link.md#typed-actual-and-known-effects).

DirectoryLink action records permit only the resource-specific fields required below; the operation's common graph facts remain subject to [Applied Lifecycle Topology and Operations](#applied-lifecycle-topology-and-operations).
Every record contains `kind`, `status`, and its listed resource-specific fields.
`expected_directory_link` predicates have exactly `kind`, `target_path`, and `link_target`; `missing` predicates have exactly `kind` and `target_path`.
Every effect object is the exact `directory_link` effect defined by the [Current State Schema](#current-state-schema).

| Action | Required fields and predicates | Forbidden fields | Verified Known update |
| --- | --- | --- | --- |
| `create_directory_link` | `resource_id`, `final_effect`, `precondition: missing(final target)`, `postcondition: expected_directory_link(final target)` | `old_effect`, `temporary`, `old_resource_id`, `new_resource_id`, except `superseded_resource_id` below | Record `final_effect` under `resource_id`. |
| Missing-target identity-handoff `create_directory_link` | The ordinary create fields plus `superseded_resource_id` naming the stale DirectoryLink identity at that same target | `old_effect`, `temporary`, `old_resource_id`, `new_resource_id` | Remove `superseded_resource_id` and record `final_effect` under `resource_id` atomically. Failed or uncertain create retains the stale Known record. |
| `remove_directory_link` | `resource_id`, `old_effect`, `precondition: expected_directory_link(old target)`, `postcondition: missing(old target)` | `final_effect`, `temporary`, `superseded_resource_id`, `old_resource_id`, `new_resource_id` | Remove `resource_id`. |
| `forget_missing` | `resource_id`, `old_effect`, `precondition: missing(old target)`, `postcondition: missing(old target)` | `final_effect`, `temporary`, `superseded_resource_id`, `old_resource_id`, `new_resource_id` | Remove `resource_id` without a target mutation. |
| `relocate_directory_link` | `resource_id`, `old_effect`, `final_effect`, `precondition: {"old": expected_directory_link, "new": missing}`, `postcondition: {"old": missing, "new": expected_directory_link}` | `temporary`, `superseded_resource_id`, `old_resource_id`, `new_resource_id` | Replace `resource_id`'s old effect with `final_effect`. |
| State-only `replace_ownership` | `resource_id` equal to `new_resource_id`, `old_resource_id`, `new_resource_id`, `old_effect`, `final_effect`, and matching `precondition`/`postcondition: expected_directory_link(shared target)` | `temporary`, `superseded_resource_id` | Remove `old_resource_id` and record `final_effect` under `new_resource_id` atomically. |
| Source-changing `replace_ownership` | `resource_id` equal to `new_resource_id`, `old_resource_id`, `new_resource_id`, `old_effect`, `final_effect`, old expected precondition, compound final postcondition, and `temporary` | `superseded_resource_id` | Remove `old_resource_id` and record `final_effect` under `new_resource_id` atomically. |
| `replace_directory_link` | `resource_id`, `old_effect`, `final_effect`, old expected precondition, compound final postcondition, and `temporary` | `superseded_resource_id`, `old_resource_id`, `new_resource_id` | Replace `resource_id`'s effect with `final_effect`. |

For every DirectoryLink action, `resource_id` is the affected final identity except that `forget_missing` and `remove_directory_link` use the stale identity.
`old_effect.target_path` and `final_effect.target_path` must agree with every corresponding predicate path.
`old_effect` and `final_effect` are forbidden where the table does not require them, including for an ordinary create.
The status is exactly one of the state-record statuses defined above.

The relocate predicates have this exact shape, with no additional keys:

```json
{
  "old": { "kind": "expected_directory_link", "target_path": "/home/example/.config/nvim", "link_target": "/home/example/dotfiles/nvim" },
  "new": { "kind": "missing", "target_path": "/home/example/.config/nvim-next" }
}
```

For a state-only handoff, `old_effect.target_path`, `final_effect.target_path`, and both predicate target paths are equal, and the exact link targets are equal.
For a source-changing handoff, the target paths are equal and the old/final link targets differ.

For `replace_directory_link`, the complete record contains the old and final `directory_link` effects, the old expected-directory-link precondition, the compound final postcondition, and this exact `temporary` shape:

```json
{
  "path": "/home/example/.config/.nvim.loadout-tmp-opaque",
  "predicate": {
    "kind": "expected_directory_link",
    "target_path": "/home/example/.config/.nvim.loadout-tmp-opaque",
    "link_target": "/home/example/dotfiles/nvim-next"
  }
}
```

`temporary.path` and `temporary.predicate.target_path` MUST be byte-for-byte equal.
For both `replace_directory_link` and source-changing `replace_ownership`, `temporary.predicate.link_target` MUST equal `final_effect.link_target` byte-for-byte in its exact normalized representation.
No other temporary fields are permitted.
Any record that violates either equality is invalid state and is rejected before recovery or target inspection.
The compound final postcondition has exactly this shape:

```json
{
  "target": {
    "kind": "expected_directory_link",
    "target_path": "/home/example/.config/nvim",
    "link_target": "/home/example/dotfiles/nvim-next"
  },
  "temporary": {
    "kind": "missing",
    "target_path": "/home/example/.config/.nvim.loadout-tmp-opaque"
  }
}
```

`postcondition.target.target_path` MUST equal `final_effect.target_path`, `postcondition.target.link_target` MUST equal `final_effect.link_target`, and `postcondition.temporary.target_path` MUST equal `temporary.path`.
The complete postcondition is true only when both nested predicates and containment, safe-parent, and declared-path association for both names are proved.
The temporary is an action-local sibling under the final target's safe parent, is not a declared resource target, and is the only temporary name the executor or recovery may address.
The operation record is durable before temporary creation; `running` is durable before that mutation.

A source-changing `replace_ownership` has the same predicates and temporary record, and additionally records `old_resource_id` and `new_resource_id`.
Its success update removes the old Known identity and records the final DirectoryLink under the new identity atomically with `succeeded`.
A `replace_directory_link` updates the existing resource identity to the final effect atomically with `succeeded`.

#### Directory-Link Replacement Rechecks

Immediately before temporary creation, the executor rechecks final-source real-directory safety, containment, the shared safe parent, target `expected_directory_link` for the recorded old link target, temporary `missing`, and declared-path association for target and temporary.
After creation, it verifies the temporary against its exact recorded expected-directory-link predicate and rechecks the required path association.

Immediately before the atomic name replacement, it repeats final-source safety, containment, shared-parent safety, target old-effect ownership, temporary expected-link ownership, and target/temporary declared-path association checks.
It MUST NOT replace after a failed recheck, delete the old target before replacement, or create an unrecorded temporary.
If the platform or filesystem cannot provide atomic same-filesystem name replacement that preserves the expected old link when that replacement fails, preflight rejects the action before a new operation record or target mutation.

After any replacement attempt, the executor observes the recorded final target and temporary and classifies from those recorded predicates, not the operating-system result alone.
The exact final postcondition authorizes the Known update and `succeeded`, including after an error return.
If the old target precondition still holds, failure is definite only after required temporary cleanup is proven complete.
Every different, unsafe, unavailable, or otherwise unprovable target/temporary observation is `uncertain` and retains the old Known effect and active-operation barrier.

#### Directory-Link Temporary Cleanup and Recovery

Cleanup may address only the exact recorded temporary sibling after a fresh no-follow recheck proves its expected directory-link predicate, safe parent, containment, and declared-path association.
It MUST NOT scan siblings, remove a different link or entry, follow the temporary link, remove its referent, or remove a parent.
If the temporary is already safely proved missing, cleanup is complete.
After an eligible removal attempt, cleanup is complete only when the exact recorded temporary is safely proved missing; an operating-system success or error return does not establish completion.

During execution and recovery, a complete final postcondition marks the action `succeeded` and performs the corresponding Known update.
When the old precondition holds, recovery or execution marks the action `failed` only after cleanup is complete and leaves the prior Known effect unchanged.
A different temporary, unsafe or unavailable observation, denied removal, a removal result whose missing aftermath cannot be proved, or any final observation that proves neither recorded predicate is `uncertain`.
It preserves the observed entry, retains the active operation, and does not retry, replan, restore, or otherwise mutate a target.
Recovery observes only recorded predicates and may perform only this exact temporary cleanup; it never resumes the old plan.

### Directory Copy Operation Records

The persisted Known member has exactly `definition_hash` and `effect`. Its effect is exactly `{kind: "directory_copy", source_path, target_path, content_fingerprint, entries}`. The paths are absolute normalized strings using the current state path contract. The definition hash is the [Directory Copy definition hash](directory-copy.md#declaration-and-resolution) for those paths. The [canonical tree manifest](directory-copy.md#tree-observation-and-fingerprint) contains one directory root, unique valid component paths, and a directory entry for every direct parent. Entries are in canonical order. The decoder recomputes the tree fingerprint and requires equality with `content_fingerprint`. These checks cover every Directory Copy effect in Known, active actions, and schema-8, schema-9, and schema-10 audit snapshots before filesystem observation.

Every Directory Copy action has exactly the common fields `kind`, `resource_id`, `status`, `precondition`, and `postcondition`, plus the fields required in the table below. `resource_id` is the fully qualified ID affected by the action. Fields outside the selected shape and explicit null values are invalid. The existing operation-level `graph`, `schedule`, and `skip_reasons` retain their common rules.

- `old_effect` and `old_definition_hash` record the exact previous Known member identified by `resource_id`. Both occur together. `final_effect` and `definition_hash` record the exact final member to commit. All effect objects use the closed Known effect above. Old and final Target paths, when both present, are equal in the exact normalized representation.
- A missing predicate is exactly `{"kind":"missing","target_path":"<absolute path>"}`. An expected tree predicate is exactly `{"kind":"expected_directory_copy","target_path":"<absolute path>","content_fingerprint":"sha256:<lowercase-hex>"}`.
- `temporary` is exactly `{path, predicate}`. It reserves one distinct sibling of the Target. Its `predicate` is an expected tree predicate at that exact path with the final effect's fingerprint. A create or replace postcondition is exactly `{target, temporary}`, using the expected final tree at `target` and the missing predicate for the recorded temporary at `temporary`. Predicate paths match the referenced effect or temporary paths exactly. An expected tree predicate's fingerprint matches the corresponding recorded effect. Manifests occur in effect objects.
- Each boolean progress field named in the table is required and starts at `false`. The guard is required wherever listed and starts at `clear`.

| Action | Effect facts | Precondition and postcondition | Additional required fields | Verified Known update |
| --- | --- | --- | --- | --- |
| `create_directory_copy` | Final pair. Old pair required exactly when prior Known exists for this ID at that Target. | Missing Target; compound final postcondition. | `temporary`, `temporary_staged`, `publication_attempted`, `publication_verified`, `temporary_cleanup_guard` | Commit final pair under the same ID, including when a missing Target had prior Known. |
| `replace_directory_copy` | Old and final pairs. | Expected old tree; compound final postcondition. | `temporary`, `temporary_staged`, `removal_started`, `publication_attempted`, `publication_verified`, `temporary_cleanup_guard` | Replace the old Known member with the final pair. |
| `remove_directory_copy` | Old pair. | Expected old tree; missing Target. | `removal_started` | Remove the old Known member after durable withdrawal. |
| `forget_missing` for Directory Copy | Old pair. | Missing Target; missing Target. | None. | Remove the old Known member after safe absence, with no filesystem progress. |

Creation with a recorded old member preserves that member on every non-success outcome. Validate exact Known/action agreement at operation creation and at applicable commits. On active-state load the current Known must agree with the action's recorded old member or recorded initial absence until success, and with the authorized update after success. Historical snapshots validate against their recorded facts and audit replay, without depending on today's Known or historical filesystem paths.

Apply the [subtree conflict rules](directory-copy.md#ownership-and-path-conflicts) structurally to persisted Known Target claims and to old/final action and temporary claims, including when the paths are missing. Count an unchanged path of one resource as one claim. Reject a different-resource overlap or a conflicting temporary wherever a Directory Copy claim participates. The runtime guard separately checks physical associations and protected paths.

#### Progress and Guard States

Persist `running` before execution. Progress fields advance monotonically only while executing a running action. `temporary_staged` requires a durably staged and verified tree at the recorded name. For replacement, `removal_started` requires `temporary_staged`. `publication_attempted` requires `temporary_staged` and, on replacement, `removal_started`. `publication_verified` requires `publication_attempted`, a successful publication call, and the durable verified postcondition. A failed call cannot produce that checkpoint.

The cleanup guard takes only `clear`, `checking`, or `blocked`. The executor may durably move from `clear` to `checking` only while running with `temporary_staged`. The durable arm precedes the staged-root association check at the first old-tree delete, publication, and execution-time cleanup of a present temporary. Keep the guard armed through the mutation. Only the executing process can return `checking` to `clear` after the guarded step while it retains the required association proof. Observed substitution stops the mutation and atomically records `blocked` and `uncertain`; a failure to write that outcome leaves the durable `checking` as the fail-closed result. Loss of the required proof prevents the step and keeps the guard armed. `blocked` is permanent and forbids further execution progress. Recovery preserves the recorded guard value.

| Status | Required Directory Copy progress and guard facts |
| --- | --- |
| `pending`, `skipped` | Every applicable flag is false and any guard is `clear`. |
| `running` | Progress prerequisites hold. An applicable guard is `clear` or `checking`. |
| `uncertain` | Progress prerequisites hold. An applicable guard can be `clear`, `checking`, or `blocked`. |
| `succeeded` | Create/replace requires `publication_verified`. Remove requires `removal_started` and its durable absence proof. Forget has no flags. |
| `failed` | Create/replace has no verified publication. A recorded `checking` or `blocked` guard may be retained in `failed` only after later recovery proves safe absence and any required temporary parent sync. Remove and forget use their own failure predicates. |

Every `checking` or `blocked` value requires durable staging. `blocked` cannot coexist with `publication_verified` or `succeeded`. `resolved` is reserved for Tasks. Observations are required at transition time under [Directory Copy Cleanup and Recovery](#directory-copy-cleanup-and-recovery); the decoder checks recorded consistency without reproducing those observations.

### Task Update Operation Records

Schema 10 adds the closed [`update_task` record](task.md#task-update-action-records). An update operation consists exclusively of update actions. Every graph node has role `current_change`, empty topology authority and delta, and the operation has an empty stale topology snapshot. The graph records candidate-to-candidate precedence as direct edges, including paths through unchanged resources or empty stages. There are no barrier nodes in the projected graph. An action records the sorted unique IDs of all its prerequisites. Candidate IDs in that list must match the candidate ancestors in the graph. All prerequisite IDs must be present in Known while the operation is active. Progress follows the serial schedule. Succeeded actions form a prefix. A running or aborted action prevents any subsequent action from starting.

Before recording a new update operation, publish and verify each immutable update execution bundle. Before launch, persist the running status and launch attempt in sequence. Persist the verified exit and post-observation together before committing `succeeded`. Every transition preserves the recorded old Known and applied topology, including successful and manually resolved transitions. Use the task state replacement protocol with a durable directory flush on the supported filesystem.

Recovery of update progress uses the validated operation without launching observe or update. Commit a running action with a complete verified outcome as succeeded. Classify a running action without a launch attempt as failed. An attempted action lacking a complete outcome becomes or remains uncertain. Preserve earlier success and stop pending actions using the recorded reachability and abort reasons. A pending action abandoned before any launch or earlier abort may be classified as the prelaunch failure that stops the rest. The update command itself refuses any active operation. See [Failure and Recovery](#failure-and-recovery) for the order of ordinary apply recovery and approval.

## Applied Lifecycle Topology and Operations

`applied_lifecycle_topology` is a sorted object with `current` and `historical` arrays. It retains only topology facts committed with verified actions or an explicitly confirmed [adoption batch](adoption.md). A topology direct-edge fact is `{ "from": "<resource-id>", "to": "<resource-id>", "origin": "depends_on" }`; it sorts by `from`, `to`, and `origin` regardless of which declaration form produced it. A topology barrier fact is `{ "id": "stage/<selected-root-instance-id>/<phase-name>", "after": ["stage/<selected-root-instance-id>/<predecessor-phase>"], "members": ["<resource-id>"], "origin": "stage" }`; its arrays are sorted and duplicate-free and barriers sort by `id`. Every direct endpoint and barrier member in applied topology must name a present Known resource. An active operation's immutable stale snapshot may retain an ID removed from current Known by an earlier successful action in that operation. A fact's source-array-qualified identity is unique: an identical direct edge or barrier ID MUST NOT appear in both arrays. Unknown fields, duplicates, noncanonical sorting, malformed references, empty recorded membership, dangling Known references, or invalid cross-array identity are invalid state before recovery or target observation. Declaration location, include path, and reference spelling are not durable fact fields.

A schema-10 operation envelope contains exactly `schema_version`, `id`, `desired_hash`, `actions`, `schedule`, `skip_reasons`, and `graph`. The operation's own `schema_version` is the required integer `10`, even for an operation with no Directory Copy actions. The active-state decoder rejects an absent or different operation version. `actions` maps action IDs to their typed action records. The `graph` contains `actions`, `direct_edges`, `barriers`, `schedule`, and `stale_topology_snapshot`. A graph action contains `id`, `resource_id`, `role`, `topology_authority`, and `topology_delta`; it corresponds to exactly one action record with the same ID and resource ID. The two schedules match exactly. `direct_edges` contains ordered action-ID pairs with `origin: "depends_on"`. Each barrier has stable ID `stage/<selected-root-instance-id>/<phase-name>`, sorted `after` barrier IDs, sorted input and output action-ID sets, and provenance containing only canonical resolved IDs. Empty scheduling barriers may exist in an operation graph but cannot become empty durable topology facts. The `skip_reasons` map contains a value for every action with status `skipped` and no other action. Each value is exactly `{ "kind": "dependency", "blocking_action_id": "<action-id>" }` or `{ "kind": "global_abort", "initiating_action_id": "<action-id>" }`. The state decoder rejects an unknown ID, missing action or barrier reference, duplicate ID or incidence, non-permutation schedule, invalid role/edge legality, status/reason mismatch, unsorted or duplicate collection, absent authority fact, or graph cycle before recovery or target observation.

Before a non-dry-run mutation, the repository durably records the complete graph, schedule, action pre/postconditions, statuses, skip facts, and planner-selected topology authority/delta. After the exact post-condition is verified, it atomically publishes only the action's Known update, `succeeded` status, and authorized topology delta. It cannot derive, add, merge, reorder, or transfer topology. Ordering-only changes have no action and therefore create no operation, topology update, or state rewrite.

A topology delta contains only sorted `add_current`, `remove_current`, `add_historical`, `remove_historical`, `advance_current_barriers`, `advance_historical_barriers`, `replace_current`, and `replace_historical` arrays plus its authorizing action ID. An advance or replacement is `{ "before": <exact-barrier-fact>, "after": <exact-barrier-fact> }`; `before` must occur in the named source array, and `after` retains the same barrier ID and origin. No delta may name one barrier ID or direct fact in more than one add, remove, advance, or replacement position. Authority and every delta item contain exact facts; a removal may name only a fact present in its named source array. The resulting complete topology must validate atomically.

A successful current output-member action or an eligible adoption output member may authorize an advance. Its `after.members` is either the exact `before.members` or that array plus the action's resource ID, and its `after.after` contains every existing predecessor plus only planner-proved predecessor IDs. At least one of those arrays must strictly grow. An unchanged recorded member may therefore authorize a new proved relation through an output action without adding another member. Before adding a new member, the operation schedule must place its output after every existing recorded predecessor membership, including transitive recorded predecessors, even when that relation is absent from current Desired. A predecessor with a current action must have a prior successful Known/action commit; a predecessor already recorded as unchanged Known is satisfied without an action. A stale predecessor or unprovable role combination blocks the new member before mutation. The action's pre-recorded authority names the exact `before` fact; the operation records the exact `after` fact. A failed, uncertain, skipped, or unstarted action publishes neither change.

A successful stale action may authorize a shrinking replacement. It may remove only the stale member owned by that action, retaining all other members, or remove only `after` references to predecessor barriers emptied and removed in the same atomic delta, or do both. At least one array must strictly shrink; neither may grow. A replacement's `after.members` remains nonempty. When removal empties a predecessor barrier, the same delta must remove that barrier and replace every surviving successor barrier that names it with the exact same members and `after` minus that predecessor. This reference cleanup may affect a barrier containing current members; it creates no stale scheduling edge or new ordering fact. A failed or uncertain stale action retains the original barrier and references. Recovery uses only the recorded authority and delta and never selects a different cleanup.

A schema-9 or schema-10 state-only file-link or DirectoryLink `replace_ownership` may authorize one replacement in its recorded stage output. The replacement substitutes exactly the action's old Known ID with its new ID, retaining the source array, barrier ID, origin, predecessor IDs and every unrelated member. The action must satisfy the recorded predecessor order, including transitive predecessors. The action's exact recorded barrier fact authorizes the replacement. Commit the verified Known substitution, barrier replacement and `succeeded` status atomically. Failed, uncertain, pending and skipped actions publish no substitution. The record uses the existing replacement arrays with this action-specific validation. Readers predating the transition can reject an active record that contains it. Older audit snapshots keep their original validation rules.

A direct edge is published only by its successor action after the predecessor's required post-condition is represented by a prior atomic Known/action commit in this operation or pre-operation Known state. Before execution, the planner fixes each action's exact authority and delta in the operation record. A barrier membership is published only for a resource whose action succeeds or whose membership was already recorded; a newly declared phase never assigns an unchanged Known resource to durable topology. A barrier relation is published only by a successful output-member action when its predecessor and successor membership endpoints are proved by successful actions or pre-operation recorded Known facts. A new input-member action with only unchanged Known output members does not publish a new relation. For each successful output-member action, its barrier records every recordable predecessor phase whose membership is proved by a successful action or a pre-operation recorded Known fact and whose relation to the output is not already implied by another proved predecessor relation. The planner removes a predecessor from that output barrier's `after` only when recorded topology already proves a path from it through another retained predecessor; proposed phase relations alone cannot justify removing it. An empty intermediate phase has no durable membership and is bypassed in this proof. A populated intermediate phase does not suppress an earlier predecessor whose relation to that intermediate phase was never recorded. An operation may schedule through an empty barrier but never publishes that barrier as a fact. Partial success retains only independently verified memberships and relations. A stale operation stores an immutable sorted `stale_topology_snapshot`: all committed current and historical facts whose members or direct-edge endpoints are stale, together with the exact incident facts for each stale action. It reverses only selected all-stale relations from that snapshot and never derives stale ordering from changed declarations.

For phases `A → B → C`, if `B` has no recorded member, successful `A/a` and `C/c` actions can authorize a compact recorded `A → C` relation; an unsuccessful `C/c` cannot. If `B/b` is an unchanged Known resource with recorded B membership and `A/a` and `C/c` succeed, C's barrier records both `A` and `B` in `after`: `A → C` preserves the successful A-before-C order, and `B → C` records the order from existing B membership to the successful C action. A new `A → B` relation is not published because B has no successful output-member action. Later stale removal reverses the two recorded relations without inventing an order between A and B. If `B/b` instead has a successful action after `A/a` and before `C/c`, its output action may publish `A → B`, and `C/c` may publish `B → C`; recorded `A → B → C` then makes an `A → C` shortcut unnecessary. If recorded `A/a → C/c` opposes newly declared `C/c → A/a`, the old and new reachability conflict even when both resources are unchanged Known; neither a new membership nor a reverse relation may be published. The rebuild graph for this example connects `A/a` and `C/c` through their recorded barriers, and includes any other members connected to either barrier. It does not store a pairwise expansion.

The planner assigns exactly one recorded removal owner for each snapshot fact, and recovery never transfers that authority. A direct edge is owned by its `to` endpoint's stale action; a multi-member barrier is owned successively by its member actions in reverse schedule order. A mixed fact incident to one stale action and one or more current resources has that stale action as sole owner and creates no stale scheduling edge. Each such barrier delta records the exact `before` and next `after` fact, replacing it while members remain and removing it only for the final member; removing a final member also performs the exact successor-reference cleanup specified above. A successful stale action atomically commits only its owned deletion or replacement, required reference cleanup, verified Known update, and `succeeded`; failed or uncertain actions retain their topology facts and authority.

Recovery classifies an active operation from its recorded graph, predicates, authority, durable temporary/publication facts where applicable, and required current observations only. It does not read changed declarations, replan, or resume the old schedule. The [append-only handoff recovery rule](#append-only-handoff-recovery) covers one recorded authority defect. An unprovable outcome blocks a fresh plan. A later apply recovers first and then creates a fresh plan.

## Locking

Every non-dry-run apply MUST acquire an exclusive operating-system lock associated with `state.lock` before it reads state for execution.
It holds the lock until it has closed or retained the active operation record after the apply attempt.

If the lock cannot be acquired, apply MUST fail without inspecting a managed target, launching a task observe, recording progress, or mutating a target.
The lock implementation must not rely on a stale-file heuristic.
Process termination releases the operating-system lock according to platform semantics.

Adoption holds the same exclusive lock from before state validation through confirmation, final recheck, and the state publication outcome. It refuses active operations without attempting recovery.

`validate`, `diff`, `plan`, and dry-run apply do not acquire this exclusive lock.
Read-only inspection commands also do not acquire it, create a lock file, recover an operation, or write state.

## Commit Protocol

On Unix, every state-writing session creates missing state-directory components from the nearest existing parent down. Publish each new directory atomically with the reserved internal marker `.loadout-state-directory-pending`. Flush its containing directory before clearing the marker or using the new component. Every state writer checks existing components for this marker, including on retry after another command stopped immediately after directory publication. Unmarked existing components need only be traversable. An invalid marker or failed flush blocks the write session before a state replacement, operation recovery, or target mutation. Read-only commands leave markers in place.

Every state update, including an operation status transition, MUST be an atomic replacement of the complete state file:

1. Write the complete new state to a unique temporary file in the state directory.
2. Flush the temporary file.
3. Re-open, parse, and validate the written state.
4. Atomically replace `state.json` with the temporary file.
5. Flush the state directory when the platform supports it.

If the replacement fails, the previous `state.json` remains authoritative.
Loadout removes only its own temporary state file when cleanup is safe.
It MUST NOT remove target files, source files, profile files, or other user-visible artifacts as failure cleanup.

The state repository writes `running` before a resource mutation. A task process action separately persists `launch_attempted` immediately before launch and a complete `verified_outcome` before a successful Known commit.
After a mutation, the executor verifies the resource post-condition; the repository atomically commits the Known-state update together with that action's `succeeded` status only after the action-specific durable success evidence exists. A task manual-resolution Known update instead uses the explicit audit and `resolved` transition.
It does not update Known state before verification.

For a state-only `replace_ownership` action, the repository writes `running` before final no-follow verification and performs no target mutation.
When verification proves recorded old ownership and the shared expected link, copy, or DirectoryLink effect, it atomically replaces the old Known identity with the new one and marks the action `succeeded`.

### Adoption Publication

[Adoption](adoption.md) publishes exact Known additions and authorized topology changes in one complete state replacement. It requires immutable task artifacts to be durable before final recheck. The repository validates the complete candidate and compares the authoritative state bytes again immediately before replacement. A changed snapshot rejects the batch as a failed premise. A failed write or replacement leaves previous Known and topology authoritative. If replacement succeeds but the required directory flush fails, the published batch is complete with durability unconfirmed. No adoption-specific operation or recovery record is created.

## Mutation Result Classification

The filesystem observation and temporary-entry rules in this section apply to existing file link, file copy, and directory link effects. [Directory Copy Cleanup and Recovery](#directory-copy-cleanup-and-recovery) defines Directory Copy execution and recovery classification. Task process actions use the [task execution and recovery table](task.md#durable-effects-and-execution); they cannot be classified as `failed` merely because a later observe matches the old precondition after launch.

After an executor attempts a mutation, it MUST perform the action's no-follow post-mutation observation before deciding the operation result.
The observation, rather than the operating system call's success or error result alone, decides whether Known state may change.
For a create attempt that returns an error, the execution-time exception below takes precedence over the general post-condition row.

| Observation after an attempted mutation | Required result |
| --- | --- |
| The recorded post-condition holds exactly and the action's required success evidence is durable | Atomically commit the matching Known-state update and mark the action `succeeded`. |
| The recorded precondition still holds exactly | Mark the action `failed`; leave Known state unchanged. |
| Neither condition holds exactly, or observation is unsafe or unavailable | Mark the action `uncertain`; leave Known state unchanged. |

An action has no additional success evidence unless its action-specific contract defines it.
For sequential copy replacement and effect handoff, the required success evidence is `publication_attempted == true`.

During execution, a failed `create_link` or `create_copy` attempt followed by its expected final effect MUST remain `uncertain`, with Known unchanged. The observed effect can have been created externally after the final recheck, so its matching value does not establish successful creation by this attempt. This includes an already-existing-entry error and errors whose physical effects cannot be distinguished from external creation. A failed create whose recorded missing precondition still holds remains `failed`; unsafe or unavailable observations remain `uncertain`. This exception does not alter removal or replacement result classification.

The [external filesystem concurrency contract](file-link.md#external-filesystem-concurrency) applies to execution and recovery observations and cleanup. The state lock does not exclude unrelated filesystem mutation. After a removal race, `missing` at the recorded target can be indistinguishable from ordinary success: when every required recorded postcondition and path association holds, the result is `succeeded`, Known is removed, and apply can ultimately exit 0. This does not prove which entry was deleted and does not require a race diagnostic based on information unavailable to production observations.

Required observations include the recorded path association, not just the contents of a retained parent handle. They are not a globally atomic snapshot. If required facts cannot be established, retain uncertainty; postcondition verification does not restore atomic entry-identity or continuous-containment guarantees.

This rule covers permission, sharing, lock, read-only-filesystem, process-interruption, and other platform errors that occur after an action has been marked `running`.
It also applies if an operating system call reports an error but a later observation proves the recorded post-condition, subject to the failed-create execution exception above.
For a multi-step action such as `relocate_link`, the recorded precondition and post-condition include every required target observation; a partial relocation is therefore `uncertain`.

A `replace_link` action, and a `replace_ownership` action whose resolved link targets differ, also requires its recorded temporary sibling path to be `missing` as part of the complete post-condition.
When its old-target precondition still holds and the recorded temporary path is the exact temporary link, the executor or recovery may remove that temporary entry only after a fresh no-follow safety recheck.
It may mark the replacement `failed` only after that temporary path is `missing`.
An observed unexpected or unsafe temporary entry MUST NOT be removed. An unremovable temporary or unprovable cleanup aftermath makes the replacement `uncertain`. Cleanup is limited to the exact recorded path, with no sibling scanning, and shares the recheck-to-syscall limitation. A failed recheck after temporary creation does not imply that no mutation occurred; existing effects are classified using the recorded predicates.

When an action-specific copy classification requires eligible staged-temporary cleanup before it can become `failed` or `failed` with a conflict, cleanup is complete only when the recorded temporary pathname is freshly proven `missing`.
The temporary may already be missing, or it may become missing after a permitted removal attempt; an operating-system success or error result alone does not decide completion.

| Required staged-temporary cleanup observation | Required result |
| --- | --- |
| Recorded temporary is safely observed missing before cleanup, or is safely observed missing after an eligible removal attempt | Cleanup is complete; apply the recorded final-target classification. |
| Eligible removal is denied or reports an error, and missing cannot be proven afterward | `uncertain`; retain the action and Known state. |
| An eligible removal attempt reports success but the recorded temporary is not proven missing afterward | `uncertain`; retain the action and Known state. |
| The recorded temporary is present but different, ineligible, unsafe, or unavailable | Do not remove it; mark `uncertain` and retain the action and Known state. |

An `uncertain` cleanup aftermath retains the active operation as a global barrier.
An operator may correct the exact recorded temporary artifact manually, after which recovery re-observes the recorded temporary and final-target predicates; it does not infer cleanup from a prior removal attempt.

For sequential copy replacement and effect handoff, the preceding general table is refined as follows during both execution and recovery. A `replace_copy`, copy `replace_ownership` with changed bytes, or `link -> copy` action whose final copy postcondition holds and whose recorded `publication_attempted` fact is true is `succeeded`. If its old-effect precondition still holds, it is `failed` after eligible-temporary cleanup. If its final target is safely observed as missing, it is `failed` after eligible-temporary cleanup; Known remains the old effect and a fresh plan may create the desired copy at the missing target. If the final target is a safely observed entry matching neither predicate, it is `failed` with a conflict and does not mutate that entry. Unsafe or unavailable observation remains `uncertain`.

The same final-observation classification applies to `copy -> link`, except that it has no staged copy temporary. Its final-link postcondition with `publication_attempted` is `succeeded`; its old-copy precondition or a safely observed missing final target is `failed`; a safely observed different entry is `failed` with a conflict; and unsafe or unavailable observation is `uncertain`.
A safely observed different-final conflict does not itself require staged-temporary cleanup; an unexpected or ineligible temporary is preserved and makes the action `uncertain` whenever cleanup is required.
These sequential actions do not restore an old effect, back it up, or roll it back. This exception does not change `replace_link` or source-changing `replace_ownership`, whose temporary cleanup and old-effect-preservation rules remain in force.

## Failure and Recovery

Before a non-dry-run apply creates its fresh plan, it collects any task observation approvals required for an old operation while holding the exclusive lock, then reconciles the operation. Missing approval stops recovery. A durable task `verified_outcome` commit needing no further observation needs no new approval.
The exception is a running update action with a complete durable verified outcome. Under the exclusive lock, validate the state and finalize that outcome before requesting observe approval for fresh apply. After closure, collect fresh approvals using the actual retained Known and current Desired. An approval refusal leaves published recovery progress intact. An update without a complete durable verified outcome follows ordinary approval ordering. When recovery runs, it classifies update actions from recorded progress and preserves the global barrier for any uncertain outcome.

File-effect recovery observes only the paths recorded in that operation record; it does not execute the old plan or mutate a declared resource target. Task recovery uses only recorded observe definitions and artifacts, never a current profile or store substitute, and never relaunches an uncertain task action.
Its only Target-area mutation is exact recorded-temporary cleanup authorized by [Mutation Result Classification](#mutation-result-classification) or [Directory Copy Cleanup and Recovery](#directory-copy-cleanup-and-recovery). Apply the shared [physical disjointness guard](lifecycle.md#mutation-safety-context) to each existing file-effect cleanup using that effect's own authority.

### Recovery Preparation

When recovering a current active operation with file-effect actions, adapt [apply preparation](lifecycle.md#apply) under the existing state lock so that any file-effect temporary cleanup can enforce Directory Copy claims. Keep the state, configuration, and profile schema gates, root selection and composition, and combined Task observe approval before recovery. Defer full file-effect Source validation, including existence and fingerprint checks for the current selected root, until recovery closes the old operation and fresh planning can proceed. Task approval preparation follows the existing [task contract](task.md#command-and-outcome-boundaries). Old Task recovery still uses its recorded inputs and required approvals.

Apply preparation obtains the current declarations' file-effect Target claims through the same profile composition, typed parameter substitution, and lexical Target path resolution used for Desired. This claim collection requires no Source existence checks, Source content reads or fingerprints, Target tree observation, or Task predicate execution. Bind the configured store root pathnames for protection without resolving resource Sources. Establish any required physical store-root associations when checking cleanup disjointness. Pass the [mutation safety context](lifecycle.md#mutation-safety-context) to the cleanup boundary as a guard. The recovery classifier uses recorded predicates and required current observations. Current declarations supply neither a replacement predicate nor authority to mutate.

Evaluate the recorded criteria for running or uncertain file actions even if the cleanup context is unavailable. An otherwise eligible action with an already safely missing temporary can be classified using its recorded-path and durability rules without collecting competing claims. The same holds for actions with no temporary. A failure that prevents a required initial apply gate still stops preparation. If a present temporary requires cleanup and the applicable context or physical disjointness cannot be established, preserve it, report the missing safety proof, and classify the action as `uncertain`. The global recovery barrier still applies.

### Classification of Existing File Effects

For each unfinished existing file-effect action, recovery applies the evidence rules below. Directory Copy uses its own ordered table.

| Action status and observation | Recovery result |
| --- | --- |
| `pending` | Mark `skipped`; leave Known state unchanged. |
| `running`; recorded post-condition holds exactly and the action's required success evidence is durable | Commit the corresponding Known-state update and mark `succeeded`. |
| `running`; recorded precondition still holds exactly | Mark `failed`; leave the prior Known state unchanged. |
| `running`; neither condition holds exactly, or inspection is unsafe | Mark `uncertain`; retain Known state unchanged. |

An unfinished `create_link` or `create_copy` is an exception to the recorded-postcondition row. Whether its status is `running` or `uncertain`, an observed expected final effect remains `uncertain` and Known remains unchanged. That observation cannot prove that Loadout created the effect: it is indistinguishable from external creation after the final recheck, including when the create syscall returned success before the process stopped. If the recorded create target is `missing`, recovery marks the action `failed`; every other observation remains `uncertain`. This deliberately sacrifices automatic recovery of a successful create whose Known commit was interrupted in order to preserve the rule that Loadout does not adopt an unmanaged matching effect.

For `relocate_link`, both required final observations must hold to prove success.
A partial relocation, such as both old and new links existing, is `uncertain`.

`relocate_copy` is also a two-target action. It succeeds only when its complete recorded new-copy and old-target-missing postcondition holds, and fails only when its complete recorded precondition still holds. Any partial relocation remains `uncertain`; the single-target missing-final exception for sequential copy replacement does not apply.

For a running state-only `replace_ownership` action, recovery commits the recorded identity handoff only when the old Known resource identity remains present and Actual observation proves the recorded shared expected effect.
That recovery performs no target mutation.
This covers equal resolved file-link or DirectoryLink targets and copy effects with the same target and applied fingerprint.
For a copy `replace_ownership` action with changed bytes, recovery instead uses the sequential copy-replacement classification, including `temporary_staged`, `publication_attempted`, and the old-to-new Known identity update on success.
Any other observation follows the normal recorded-precondition and post-condition classification.

### Append-only handoff recovery

An affected schema-9 or schema-10 operation can contain a running or uncertain state-only link handoff whose recorded delta adds the new member while retaining the old member. Apply may close the operation with the exact member substitution when all of these facts hold:

- The action and its graph pass their existing validation. Its only topology delta and authority are one exact live stage-barrier advance and its before fact in the same source array. The advance adds exactly the new ID to the recorded stage containing the old ID and leaves the predecessor IDs unchanged. The action is an output of that stage.
- The recorded old Known effect still matches and the new ID is absent from Known. Replacing the member leaves every live barrier member and direct edge endpoint backed by Known. A fresh safe, no-follow observation proves the shared effect at the recorded target.
- All other actions are terminal or unstarted, and the operation has no manual-resolution audit. Previously committed effects, existing skips and unrelated closed audit records are preserved.

Recovery derives the exact substitution solely from the recorded facts. Under the lifecycle lock, publish the new Known identity, the preserved topology with the substituted member, and closure of the old operation in one atomic state replacement. Report the recovered action as succeeded and the unstarted actions as skipped. This terminal closure has no persisted intermediate graph or synthetic skip initiator. An unstarted action's recorded delta is never applied, including when it names the buggy append result as its before fact. After closure, perform fresh planning. Recovery does not modify the target or create a temporary.

When the proof fails, retain the operation and report the operation, action, identities and failed proof. An operator may restore a safely verifiable recorded effect and retry when observation is the missing proof. For an unresolvable record, preserve the state file and targets and report the failure with the Loadout version and diagnostic.

When state validation rejects a missing or mismatched old Known effect, an already registered new ID, or a mismatched topology premise, it includes the failed premise, operation ID, action ID and old and new resource IDs when those are identifiable from the typed interrupted handoff. This also applies when the two identities claim the same target and violate Known target uniqueness. Validation stops before target observation or recovery and directs the operator to preserve the state and target and report the failure.

Schema-7 active operations remain unsupported in current readers. Migration requires a closed state file. Preserve the state file and targets from a stuck schema-7 ownership handoff and report the failure with the Loadout version. Normal commands cannot establish recovery authority from that record.

### Directory Copy Cleanup and Recovery

Classify execution failures and unfinished running or uncertain actions from recorded facts and fresh observations. Apply the following table in order. During execution a required sync failure after mutation or a staged-root substitution takes precedence and leaves the action uncertain. An armed guard that loses the required association proof remains armed for later recovery. The execution path cannot use subsequent absence to downgrade the substitution outcome to failed. Pending actions follow the common skip rules. Recovery uses only recorded ownership predicates. It never reads Source, finishes a partial Target deletion, publishes the staged tree, or restores old contents.

For Directory Copy, perform temporary cleanup only when a failure row's other predicates hold. A present temporary is eligible only if `temporary_staged` is durable and a fresh no-follow observation proves its recorded path, safe parent, and complete expected tree. During execution, start from a `clear` guard and follow the [staged-root verification protocol](directory-copy.md#staged-root-substitution). During recovery, require a durable `clear` guard for any cleanup of a present temporary. A durable `checking` or `blocked` guard preserves any present entry and keeps the action `uncertain`, even when its tree matches the recorded digest. Recovery never clears the guard or uses content equality to re-establish staged-root identity. If the recorded temporary is safely missing, the normal absence and durability rules apply, including after the operator moves the entry away.

Use the inventory from the same matching observation and apply the withdrawal and mutation safety rechecks to each entry. Cleanup can check other paths' associations for disjointness without inspecting their trees. A partial, changed, unrecorded, ineligible, unsafe, or inaccessible temporary is preserved. Recovery never scans for sibling artifacts. An interrupted cleanup can leave a partial temporary and require operator intervention.

#### Durability and Classification

For a failure row, establish safe absence of the recorded temporary, including after any eligible cleanup. If `temporary_staged` is durable, sync the verified temporary parent and perform the post-sync recheck below before treating the temporary as resolved. This also covers a retry that finds the temporary already missing after an earlier cleanup or sync interruption.

Withdrawal recovery may sync the verified final parent when `removal_started` is durable and the Target is safely missing. This sync makes the observed absence durable without deleting any entries. Withdrawal success requires the post-sync recheck below. Create and replace require an already durable `publication_verified` checkpoint for success. Recovery cannot establish publication provenance by syncing a matching final tree or reconstructing the checkpoint.

For either required sync, establish the declared parent chain from a trusted anchor before syncing and retain the verified directory identities. After syncing, walk it again from the trusted anchor one component at a time using the same no-follow, mount-boundary, and exact-name rules as the original observation. Compare every required ancestor and the parent with the retained identities. Reject a substituted or unprovable component, including a mount or reparse point that leads to the same endpoint. Only then verify the recorded name's safe absence relative to the rechecked parent. A failed sync or recheck leaves the action `uncertain` with Known and applied topology unchanged.

| Action | Durable facts and fresh observations | Classification |
| --- | --- | --- |
| Create or replace | `publication_verified`, complete expected final tree, temporary safely missing | `succeeded` |
| Create | No verified publication, Target safely missing, temporary resolved | `failed` |
| Replace | No verified publication, complete expected old tree, either no `publication_attempted` or different old and new fingerprints, temporary resolved | `failed` |
| Replace | No verified publication, `removal_started`, Target safely missing, temporary resolved | `failed` |
| Remove | `removal_started`, successful sync of the verified final parent, Target safely missing after sync | `succeeded` |
| Remove | Complete expected old tree still present | `failed` |
| Forget | Target safely missing and recorded Known still present | `succeeded` |
| Forget | A safely observed present Target | `failed` |
| Any | Other observations or unprovable required evidence | `uncertain` |

`failed` ends the recorded action and preserves Known and applied topology. It guarantees neither filesystem durability nor restoration of the pre-operation tree. If a replacement encounters a durability failure after removing the old Target, execution leaves the action `uncertain`. On a later recovery pass, the missing-Target failure row applies if `removal_started` is durable, `publication_verified` is absent, the Target is freshly and safely observed as missing, and the temporary is resolved, including its required parent sync. This row requires no separate durability proof of old Target removal. An observed partial old tree or an unexpected Target blocks automatic recovery. A matching new tree without `publication_verified` remains uncertain, including when old and new fingerprints are identical after `publication_attempted`.

An uncertain action retains the active operation and enforces the [global recovery barrier](#failure-and-recovery). After recovery closes the operation, complete current Desired resolution, observe the filesystem afresh, and follow the normal [plan and preflight sequence](lifecycle.md#apply). Recovery observations and classification authorize no new action. For example, a fresh Plan may create a replacement tree at a Target that it independently observes as missing.

Diagnose the recorded resource, Target, temporary when applicable, progress, and the predicate that prevents classification. Direct the operator to preserve unproven entries before moving them out of the managed paths or restoring a recorded tree. For example, an interrupted create without verified publication can be reclassified as failed after the final and temporary paths are safely missing. A partially removed replacement can be reclassified as failed after the old tree is restored and the old-tree failure predicate holds, or after its Target is safely missing if `removal_started` is recorded and publication is unverified. Either path also requires the temporary to be resolved. An action with verified publication requires the recorded final tree and a missing temporary. Recovery re-observes these predicates on the next apply. The existing file-effect rules govern state, and hand-editing state is outside this workflow.

### Closure and Global Barrier

After every action has a final status of `succeeded`, `failed`, `skipped`, or task-only `resolved`, the repository removes `active_operation` in a final atomic commit.
An action already marked `skipped` retains its recorded reason when recovery later proves the initiating file action succeeded. A file action named as the skip initiator must precede the skipped action in the recorded schedule. Recovery does not restart the skipped action.

If any action is `uncertain`, the repository retains the operation record and apply returns a blocking diagnostic without creating a new plan.
An active operation containing `uncertain` is a global barrier: it prevents every fresh plan and every new planned target mutation, including work for resources not named by the uncertain action.
Read-only inspection may report the active operation but MUST NOT reconcile it or use it to permit a partial apply.

An operator may correct the filesystem manually.
A later apply re-runs recovery and proceeds only if every formerly uncertain action can then be proven successful or failed by its recorded conditions. For `create_link` and `create_copy`, only the recorded missing precondition can close an uncertain action; a matching final effect remains open.

Verified actions from before a failure remain in Known state; recovery does not roll them back.
