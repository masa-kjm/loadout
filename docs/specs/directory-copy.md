# Directory Copy Specification

## Scope

Directory Copy materializes a dedicated directory below the user's home from a real directory in a configured local store. The store is read-only throughout the lifecycle. Loadout treats the complete tree as one resource for ownership, drift decisions, scheduling, and Known state. Updates replace the whole tree. Removing the declaration withdraws the whole tree when the recorded ownership is freshly verified. A Source entry deleted since the last apply disappears from Target on successful replacement. A manual addition, change, or deletion inside Target blocks replacement and withdrawal, including when Source has also changed. Inspection reports which relative paths changed within the tree.

Initial scope excludes reverse sync, merge, incremental updates, descendant ownership, metadata synchronization, relocation, effect and identity handoffs, rollback, and operator commands for state repair. The existing Directory Link effect keeps its own contract. An implementation may optimize how it establishes a complete observation without changing the equality or ownership rules.

## Declaration and Resolution

Schema 8 adds `(directory, copy)` to the closed set of file property pairs. All fields below are required and unknown fields are errors. Profile composition, parameter substitution, fully qualified identity, and ordering declarations follow [Profiles](profiles.md). Store binding and path syntax follow [Configuration](configuration.md) and the shared [file path contract](file-link.md#source-resolution).

```yaml
schema_version: 10
id: workstation
resources:
  editor-config:
    type: file
    properties:
      kind: directory
      operation: copy
      source:
        store: dotfiles
        path: editor
      target: ~/.config/editor
```

The Source root and all required ancestors from the physical store root must be real directories. The resolver validates and fingerprints the complete Source tree and resolves Target to an absolute candidate. The resolver performs lexical Target checks without observing Target or its parents. Target must be strictly below canonical home and its parents must already exist. Observation and execution must establish physical containment and association with the declared path. Loadout never creates a Target parent for this feature.

At the start and completion of Source observation, verify that the configured store path still resolves to the bound physical store root. A changed or unprovable association makes the observation unavailable even when the previously bound tree is still present.

The resolved definition is a closed JCS object with `format: loadout.resolved-directory-copy.v1`, `type: file`, `kind: directory`, `operation: copy`, `source_path`, and `target_path`. `definition_hash` is the SHA-256 of that JCS object. The observed Source manifest and its fingerprint are separate Desired inputs. Fully qualified IDs enter `desired_hash`, which uses `loadout.resolved-desired.v8` with the existing sorted resource representation and includes the new definition type. Source bytes, entries, fingerprints, phase membership, and dependencies are excluded from both definition and Desired hashes. Existing per-effect definition hashes retain their domains and inputs.

## Tree Observation and Fingerprint

The same tree equality rules apply to Source, final Target, and the staged tree. Every observation must start at a safely associated real directory. Traverse without following links, and accept only real directories and single-link regular files. Reject symbolic links, junctions, reparse points, special files, multiply linked regular files, and mount boundaries, including same-filesystem bind mounts where applicable. Reject whenever a required safety property cannot be proved. An empty directory is valid. Traversal or read errors make the observation unavailable. A partial tree observation cannot yield an expected predicate or authorize any mutation.

Whole-tree observation is a complete traversal under the [external filesystem concurrency contract](file-link.md#external-filesystem-concurrency). Membership, path association, kinds, and bytes are checked at the points where they are observed. Reject any observed change that invalidates a required fact. A complete fingerprint can combine observations from different instants and gives no atomic snapshot or guarantee against changes after a check. Before each mutation and when verifying its postcondition, recheck the applicable associations with the declared paths and canonical home. A retained handle can still refer to a directory that has been moved. The apply lock serializes cooperating Loadout sessions. External writers can change or substitute entries between a recheck and its filesystem operation, and Loadout can miss such a change or affect the substituted entry.

Use exact UTF-8 relative path components in the fingerprint. Preserve case and Unicode bytes. Each component must be a single nonempty native name other than `.` or `..` and contain no NUL or native separator. Validate Windows components against the existing [Windows representation rules](file-link.md#windows-path-representation). Check for aliases and collisions using applicable filesystem name semantics, including case or normalization equivalence where relevant. The destination must represent every component distinctly and with the exact intended spelling. Prove this before destructive work, including by exclusive staging and full verification where only the destination filesystem can establish the fact. Validation establishes Source facts without probing Target naming behavior.

Structural validation rejects components beyond the applicable native upper bound. Linux/ext4 permits at most 255 UTF-8 bytes. Windows/NTFS permits at most 255 UTF-16 code units. On macOS the 64-bit Darwin directory-entry interface gives a structural bound of 1023 UTF-8 bytes. The actual APFS volume's naming limits still require native verification. These checks apply to observed and recorded manifests.

`TreeManifest` is the canonical `entries` array from a complete observation. Include the root directory with `path: []`. Include every descendant as `{ "path": [<components>], "kind": "directory" }` or `{ "path": [<components>], "kind": "file", "content_fingerprint": "sha256:<lowercase-hex>" }`. File content hashes cover the exact primary-stream bytes. Sort entries lexicographically by their sequences of UTF-8 component bytes, with a prefix ordered before its extensions.

`TreeFingerprint` is `sha256:<lowercase-hex>` over the UTF-8 JCS bytes of the closed object with fields `format: "loadout.directory-tree.v1"` and `entries`. Every SHA-256 value uses exactly 64 lowercase hexadecimal digits after `sha256:`. File kind, directory kind, empty directories, and component boundaries all affect the digest. Use the fingerprint for whole-tree equality and the manifest for entry-level comparison.

`RemovalInventory` is the transient set of entries authorized for one removal. It comes from the same fresh observation that established the applicable whole-tree predicate. Execution uses it with immediate per-entry rechecks as specified below.

### Metadata Policy

- **Equality.** The fingerprint excludes timestamps, ownership, ACLs, and permission bits, including the executable bit. Changes limited to these fields do not cause content drift.
- **Materialization.** New entries receive destination metadata without copying those fields from Source. New Unix entries use owner-only permissions with directories searchable and files non-executable. New Windows entries use the destination's normal security inheritance. Replacement can reset Target metadata.
- **Safety.** Reject additional user payload outside the primary stream, including NTFS named data streams and user extended attributes such as resource forks. Check directories and files wherever the platform supports such payloads. The platform must be able to distinguish additional user payload from system metadata excluded from equality. Block if that distinction or any required safety check cannot be established, including when permissions prevent a complete observation.

On Linux/ext4, reject `user.*` attributes on files or directories. The kernel's administrator-only `trusted.*` namespace falls outside the protected user-payload scope, including when the process can inspect it. Recognized filesystem-managed ACL attributes are excluded metadata. A query failure or an attribute whose classification cannot be proved blocks the observation.

On Windows/NTFS, treat extended attributes in the [kernel-managed `$Kernel.` namespace](https://learn.microsoft.com/en-us/windows-hardware/drivers/ifs/kernel-extended-attributes) as system metadata. Do not copy or fingerprint them. Accept an entry only after checking its full EA list. A user EA or a named data stream blocks the observation, as does an incomplete or unclassifiable EA result.

## Ownership and Path Conflicts

The [Known effect](state-and-recovery.md#current-state-schema) represents the last verified final Target. Ownership attaches to the resource's entire Target tree. A destructive step requires recorded ownership and fresh proof of the applicable expected tree or entry. A matching tree without matching Known is unmanaged, even when its digest equals the Source fingerprint.

The state reader validates the complete [canonical manifest and fingerprint](state-and-recovery.md#directory-copy-operation-records) structurally. The inspector still establishes physical association, alias, and safety facts when an action uses the tree.

Treat a Directory Copy Target as a subtree claim. Block identical paths and ancestor or descendant overlap with any other file-effect Target, including stale Known, current Desired, and the old and new paths considered during a definition change. This rule applies when either claim is Directory Copy and includes currently missing targets. The same resource's unchanged Target is one claim. An identity or effect change at a claimed Target is a conflict even if it is missing. State and action validation reject lexical overlaps among persisted claims where a Directory Copy is involved. Keep existing behavior for pairs of effects that contain no Directory Copy.

Reject a Directory Copy Target that equals, contains, or lies within a protected store, runtime configuration directory, or state directory. Reject a Target equal to or containing a protected runtime configuration, environment configuration, or discovered profile file. Protect the same areas against all temporary paths and mutations. Detection compares path components. Static validation rejects provable lexical conflicts. Lifecycle inspection and preflight detect additional physical conflicts and aliases under destination name semantics. Read-only queries use only the claims and filesystem observations in their command's read set. If relevant physical safety or disjointness cannot be established, block. Temporary paths must also be disjoint from other resource claims and must be checked before creation or cleanup.

The [mutation safety context](lifecycle.md#mutation-safety-context) fixes the protected and competing claims for each apply pass.

[Explicit adoption](adoption.md) requires complete equality of the canonical Source and Target manifests and the same lexical and physical claim checks.

## Planning Transitions

The pure planner uses typed paths and observations. Target observations are `missing` under proven safe parents, `expected_directory_copy` when the exact Known tree is observed, an unexpected entry or tree, an unsafe path or tree, or `unavailable` when a full observation cannot be established. A missing child under an existing Target makes its tree unexpected. A missing or unsafe parent never establishes a missing Target.

Check collisions, prohibited handoffs, and prohibited relocation before applying this table. When either Desired or Known for an ID is a Directory Copy, block if the other side has a different effect, including a Task, even when their targets are disjoint or absent. When both sides are Directory Copies at that ID, their Target paths must agree. Apply these checks before either effect selects an action. Use the existing scheduling roles for create, replace, remove or forget, and no-op under [Lifecycle](lifecycle.md#execution-order). One Directory Copy action remains contiguous in the action graph.

| Desired | Known | Actual | Result |
| --- | --- | --- | --- |
| Present | Absent | Missing | `create_directory_copy` |
| Present | Absent | Any other observation | Block |
| Present | Present | Missing | `create_directory_copy` |
| Present | Present | Expected and both definition and Source fingerprint unchanged | `noop` |
| Present | Present | Expected and definition or Source fingerprint changed | `replace_directory_copy` |
| Present | Present | Any other observation | Block |
| Absent | Present | Expected | `remove_directory_copy` |
| Absent | Present | Missing | `forget_missing` |
| Absent | Present | Any other observation | Block |

Removal and forget use the recorded Target and do not require the prior Source, store, or declaration to remain accessible. To move a resource or change its effect or identity at the same Target, first remove its old declaration and complete withdrawal or forget, then apply the new declaration. Failures and unsupported capabilities use the existing whole-Plan and preflight behavior.

For replacement, use `source_changed` when the Source's resolved path or fingerprint changed. An exact Known observation yields `noop` only if both the definition and Source fingerprint match. Use the established `target_missing`, `stale_resource`, `stale_resource_target_missing`, and `already_satisfied` reasons for create, remove, forget, and no-op respectively.

## Execution and Durable Evidence

Whole-tree replacement is non-atomic. An interruption during removal can leave a partial old tree, and the Target can be absent between removal and publication. The failure and recovery rules below govern both cases.

Use the existing apply lock, full preflight, confirmation, durable action graph, and per-action success commits. Preflight rechecks Source and Target predicates, applicable path and collision constraints, and the required capabilities on the actual filesystem without writes or trial mutations. Capability checks establish that the required traversal, removal, durability, and publication primitives are supported for the planned action. Checks that require materializing the exact tree, including proving that every name is distinct and preserves its spelling, run during staging. A staging validation failure stops before old-tree removal or publication and is classified using the recorded temporary predicates.

After confirmation the operation records the exact Target, old and final predicates, authorized Known and topology updates, and, for create or replace, a unique temporary sibling path with its expected new digest. Persist `running` before the first mutation. Every operation addresses one verified parent and entry at a time, rechecks required path association and safety immediately before each mutation, and stops at the first observed mismatch. The executor does not replan.

The recorded final effect for create or replace includes the planned manifest and fingerprint. Validate it with the same rules as the Known effect and require its fingerprint to agree with the final and temporary predicates. The exact final manifest and fingerprint are committed to Known together after verified publication, including when recovery commits an already verified action. Recovery verifies the recorded predicates against the filesystem and uses the recorded final effect for the Known update.

1. **Stage for create and replace.** Recheck the planned Target precondition before staging. Exclusively create the recorded temporary directory and children. Read Source without following links or crossing mount boundaries. Verify bytes and tree shape against the planned Source fingerprint and apply new-entry permissions. Establish durability of staged contents and all required directory entries, including the temporary root's recorded name in its parent. Verify the full staged tree at the exact recorded sibling path and prove its distinct name on the destination filesystem. Persist `temporary_staged` only after that durability and verification, before old-tree removal or publication. Re-observe Source before authorizing old-tree removal and again before publication.
2. **Remove for replace and withdrawal.** Build the transient inventory of exact relative paths, kinds, and file fingerprints from the same complete observation whose digest matches the recorded Known fingerprint. That inventory is the only set of entries authorized for removal. Persist `removal_started` before the first delete. As part of the immediate recheck before that delete in a replacement, re-establish the recorded temporary path's association with the staged root verified in step 1 and re-observe the complete staged predicate. If the temporary has changed, disappeared, been substituted, or cannot be verified, stop before any old-tree deletion. Remove only inventoried entries, deepest first, with a fresh retained-parent no-follow proof of association, expected kind, and file contents for each removal. Verify affected directory membership against the remaining inventory where it is traversed or removed. An addition discovered during a recheck stops removal. Remove directories only when empty. Never pass a Target or temporary tree to an unchecked recursive deletion primitive. Re-observe the final Target as safely missing after removing the root. Replacement may proceed to publication only after this verified absence.
3. **Publish for create and replace.** Persist `publication_attempted` before the final recheck of the full staged predicate, required paths, and missing Target. Publish the staged root to the final name with retained-parent, same-filesystem, no-replace semantics. An entry appearing at the final name must be preserved. After the primitive reports success, make the final parent directory change durable, then prove the final Target matches the complete planned tree and the temporary name is safely missing. Record `publication_verified` durably before committing Known. A failed or already-exists publication cannot set `publication_verified`, even if subsequent contents happen to match.
4. **Commit.** Create and replace publish the new Known effect only after verified publication. Remove drops Known only after the recorded removal, durable change to the final parent directory, and safe absence postcondition. If the executor cannot establish required filesystem durability after a mutation, it keeps Known unchanged and leaves the action uncertain for recorded-state recovery. `forget_missing` requires a fresh safe absence proof and changes only state. Commit the authorized Known and topology changes atomically with the action outcome. Earlier committed actions retain their state after any later failure.

The state repository owns the closed [action records, guard, and progress transitions](state-and-recovery.md#directory-copy-operation-records). An interrupted publication before the verified checkpoint can leave a matching final tree without sufficient durable provenance.

### Staged Root Substitution

Create and replace record `temporary_cleanup_guard` with initial value `clear`. After `temporary_staged`, the executing process must durably set the guard to `checking` before rechecking whether the recorded name still identifies the root verified during staging. Apply this at the first old-tree delete, publication, and any execution-time cleanup of a present staged tree. Verify the root association as part of the immediate recheck and keep the guard armed through the guarded mutation. If the original process completes the check and guarded step without observing a substitution or losing required root association, it may durably return the guard to `clear`. For publication, record `publication_verified` only with its existing required evidence. The guard supplies no publication evidence.

If execution observes a substituted root, even with identical contents, it must preserve the entry, stop the guarded step, and durably record `blocked` and the `uncertain` outcome. This uncertain outcome takes precedence over ordinary execution classification, including if the name becomes missing after the substitution is detected. Only later recovery can use that absence to close the action. If the outcome cannot be committed, `checking` remains the fail-closed evidence for the next invocation. A process that cannot durably arm the guard must stop before the guarded step. `blocked` is permanent for the recorded action and precludes further execution progress. Validate that `checking` and `blocked` occur only on staged create or replace actions and that `blocked` cannot coexist with `publication_verified`. These guard transitions are separate from the monotonic progress flags.

[State and Recovery](state-and-recovery.md#directory-copy-cleanup-and-recovery) owns failure classification and recorded-temporary cleanup.

## Platform Gate

The intended combinations are local Linux/ext4, macOS/APFS, and Windows/NTFS. Before enabling an action, require native conformance for traversal, names, payloads, mount and path association, retained staging and removal, and the required durability and no-replace publication primitives on the actual platform and filesystem. Determine the capabilities required by the particular action at write-free preflight. Forget requires proof of safe absence and applicable disjointness and changes only state. Unsupported or unprovable capabilities block the affected action before a new operation or Target mutation. [Platform conformance](../development/testing.md#platform-conformance) defines the evidence and reporting requirements.

For v0.11.1, Directory Copy supports Linux/ext4 and Windows/NTFS only. macOS/APFS is not a supported Directory Copy platform. The hosted macOS runner validated the feature on disposable case-sensitive and case-insensitive APFS images with `nodev`. Its ordinary APFS Data volume lacked `nodev` and the candidate refused Directory Copy observation and mutation before writes. Other macOS volume types, mount options, and configurations remain unverified. File Copy and Directory Link retain their separately documented platform support.

The [inspection contract](inspection.md#directory-copy-comparisons) defines entry-level comparisons. It uses the same whole-tree observation rules and leaves ownership and action selection to this specification.
