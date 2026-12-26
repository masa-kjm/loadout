# Lifecycle Specification

## Scope

This specification defines the current lifecycle for validating declarations, inspecting drift, producing a plan, and applying a plan.
It owns planning decisions and the Desired/Known/Actual transition table.
The File Links and State and Recovery specifications define the filesystem and durable-state mechanics used by those decisions.

## Inputs

The planner is a pure function:

```text
Resolved Desired + Known + Actual -> Plan
```

Its inputs have distinct meanings:

- **Resolved Desired** is the canonical resource set for the selected root profile.
- **Known** is the durable record of verified effects.
- **Actual** is a no-follow observation of the current target and relevant parent paths for file effects, or the typed result of an approved task observe.

The planner MUST NOT access the filesystem, read a store, write state, acquire a lock, execute a process, or format terminal output.

## Validate

Profile validation parses the environment configuration and discovered profiles, resolves exactly the selected root and its closure, and performs the static checks defined by Configuration and Profiles. Without an explicit root it selects the configured default. Document-only discovery is not proof that a profile can resolve as a root.
It does not inspect resource targets and makes no mutation.
For tasks it validates declarations and fixed source material without launching observe or requesting approval.

## Diff

Diff compares Known state with Actual state for every resource recorded in Known state.
It uses the same effect-specific Actual observation contract as planning, but it does not resolve Desired state, invoke the planner, reconcile an active operation, or mutate state, target, or store entries. For task Known it reads runtime approval data and uses the Known environment configuration ID, even if runtime now selects a different configuration. Only an explicit permanent-approval choice may create or update the runtime file and its safe parent.

Diff reports observation results and unfinished operation status only.
It does not classify drift into repair actions; plan is the command that derives actions from Resolved Desired, Known, and Actual state.
The CLI specification owns the `diff` command syntax, output, and exit-status behavior.

## Plan

A Plan contains a deterministic sequence of planned actions, action reasons, and diagnostics.
It is either:

- **executable**, when it has no blocking diagnostics; or
- **blocked**, when any conflict, invalid precondition, or unsupported platform condition prevents safe execution.

A blocked Plan is a successful planning result, but apply MUST NOT mutate from it.
Conflicts are not actions.

### Planned Actions

The transition tables in this document, [File Copies](file-copy.md#planning), [Directory Links](directory-link.md#planning-transitions), and [Tasks](task.md#planning) define the selectable actions for each effect. Cross-effect file handoffs use `replace_effect` as specified in [File-Copy and Cross-Effect Planning](#file-copy-and-cross-effect-planning).

Each action identifies its fully qualified resource ID, any resolved target or targets, expected precondition, required post-condition, and reason.
The executor completes every step required by one action's post-condition before it begins another action.
An action is indivisible for scheduling and execution.

### Transition Table

The following table fixes the required planning decisions for a file-link resource.
`expected` means an `expected_link` matching the Known-state record.
`unexpected` means `matching_unmanaged_link`, `other_link`, `other_entry`, or `unsafe_path`.

| Desired | Known | Actual | Required result |
| --- | --- | --- | --- |
| Present; no previous identity | Absent | Target missing | `create_link` |
| Present; no previous identity | Absent | Any target entry | Blocked conflict; never adopt it |
| Present; unchanged definition | Present | Expected | `noop` |
| Present; unchanged definition | Present | Target missing | `create_link` |
| Present; unchanged definition | Present | Unexpected | Blocked conflict |
| Present; source changed, same target | Present | Expected | `replace_link` |
| Present; source changed, same target | Present | Target missing | `create_link` |
| Present; source changed, same target | Present | Unexpected | Blocked conflict |
| Present; target changed | Present | Old target expected and new target missing | `relocate_link` |
| Present; target changed | Present | Any other old or new target observation | Blocked conflict |
| Absent | Present | Expected | `remove_link` |
| Absent | Present | Target missing | `forget_missing` |
| Absent | Present | Unexpected | Blocked conflict |
| New identity claims a target held by a stale identity | Old identity present | Old target expected | `replace_ownership` |
| Multiple desired identities claim one normalized target | Any | Any | Blocked conflict |

For `replace_ownership`, the old resource must be stale, the new resource source must validate, and the target must be the old resource's expected link.
The action records the old and new fully qualified resource IDs and their resolved link targets.
When those link targets are equal, it is a state-only managed identity handoff; when they differ, it replaces the old managed link with the new expected link.
In either case, it updates Known state from the old resource ID to the new one only after the required link post-condition is verified.
The File Links and State and Recovery specifications define the corresponding mutation, no-mutation, and recovery-record requirements.

A source file content change at the same resolved source path does not create a file-link action; [File Links](file-link.md) do not fingerprint source content.

## Preflight

Apply performs preflight after creating a fresh plan and before recording an action as running.
Preflight MUST verify all planned actions, including file resources reported as already satisfied, without mutation:

- the plan is executable;
- every current source still satisfies its effect-specific source contract and, for a copy, still has the planned content fingerprint;
- every target and target parent satisfies the planned precondition;
- no target collision exists;
- the platform supports each planned mutation;
- each task action has valid required approval, immutable artifact, fixed script/helper content, executable resolution, working directory, and complete recorded execution input;
- the state repository is writable; and
- the exclusive state lock is held.

Task preflight may assemble and verify new execution material in a disposable directory outside managed state, stores, and targets. Publish the durable artifact only after confirmation and before recording the operation.

If preflight fails, apply reports blocking diagnostics and does not create a new operation record or perform new target mutation. Recovery of a prior operation occurs before this preflight and may already have performed its explicitly permitted cleanup or state commits.

## Apply

A non-dry-run apply MUST perform this sequence:

1. Acquire the exclusive state lock.
2. Load and schema-validate state, the selected configuration, and the complete discovered profile inventory. Select and compose the root and validate parameter bindings and the Task inputs needed for approval without observing targets or launching tasks. When an old operation contains file-effect actions, prepare the fixed recovery claim inputs through [claim-only file resolution](state-and-recovery.md#recovery-preparation); defer full current file Source validation until recovery closes. Otherwise resolve the selected root normally.
3. Enumerate every observe required by the old operation, pre-recovery Known, and current Desired. Present all unapproved triples once and obtain task-observe permission. If permission needed for old-operation recovery is missing, stop before recovery.
4. Reconcile an incomplete prior operation from its recorded facts and approved old observes under [Failure and Recovery](state-and-recovery.md#failure-and-recovery). Supply the fixed recovery claim inputs to the file-effect cleanup guard. A durable verified-outcome commit needing no new observe requires no new approval.
5. After recovery closes, complete current file Source validation, load the resulting Known state, inspect relevant Actual state with the permission already collected, and generate a fresh Plan. Assemble its independent execution safety context.
6. Run preflight.
7. Present the executable Plan and obtain confirmation as defined by the CLI specification.
8. Validate the exact action temporary names and complete the fixed execution safety context, then persist the new operation record.
9. Execute actions sequentially.
10. Verify the post-condition and durable action-specific success evidence of each completed action.
11. Atomically commit the authorized Known-state update and resource progress.
12. Close the operation record when every action has a final status.

When the old operation contains a running update with complete durable verification, finalize that recorded result under the lock before collecting approval for the fresh plan. Recovery needs no observe for this update and publishes progress while preserving Known. After closing the operation, derive the fresh approval set from retained Known and current Desired. Approval denial leaves the completed recovery durable. See [Managed Task Updates](update.md#durable-results-and-recovery).

Apply MUST NOT resume a prior plan by its stored action sequence.
After recovery, it always plans from current Resolved Desired, Known, and Actual state.
If recovery retains any `uncertain` action, it MUST stop before observation for a fresh plan, preflight, confirmation, a new operation record, or any new planned target mutation. The prior declaration resolution in step 2 supplies claim inputs and authorizes no execution.
This is a global barrier, not resource-scoped continuation or partial apply.

Confirmation is requested only after successful preflight.
If confirmation is declined or unavailable, apply creates no new operation record and performs no new target mutation; this does not undo permitted earlier recovery effects.

The executor must recheck file-effect filesystem safety or task execution inputs and recorded observation immediately before each mutation or task launch.
A failed recheck prevents the next mutation step and records failure or uncertainty from the recorded predicates; it never causes the executor to choose a different action. Earlier verified actions remain committed, and earlier steps such as temporary creation or relocation creation may have effects requiring classification. The [external filesystem concurrency contract](file-link.md#external-filesystem-concurrency) applies to all checks and attempts; rejection of observable changes does not exclude a race after the last recheck.

### Mutation Safety Context

Protected pathname inputs come from the validated runtime and selected environment configuration, state location, all configured local store roots, and all discovered profile files in the selected environment. Include stores and profile files outside the selected root's include closure. Competing pathname claims come from all Known file effects, including stale entries, and the file-effect Targets of the selected root. Include the old and final file-effect paths and recorded or reserved temporary paths for the operation being executed or recovered. Check a temporary against its own action's Target as well as other claims.

Under the apply lock, fix the configuration and declaration inputs and pre-recovery Known and operation claims for the recovery pass. Use those inputs if cleanup is required. After recovery, assemble the new execution context from the current validated configuration and Desired, the resulting Known, and the new Plan. Use that context for preflight. Add and validate the exact action temporary paths before recording the operation. Keep the resulting pathname and claim set fixed through execution and its failure cleanup. Preflight performs no Directory Copy trial mutation. Check action-specific capabilities on the actual filesystem and defer exact destination-name verification that requires the staged tree to [staging](directory-copy.md#execution-and-durable-evidence). A later apply takes its own inputs. Progress within a pass or operation does not release a competing claim from that set.

Before each Directory Copy mutation, apply the [architecture's immediate recheck](../architecture/boundaries.md#filesystem-mutation) to the affected Target and temporary paths and their physical disjointness from the applicable protected paths and competing claims. This includes staging the root and its descendants, deleting each inventory entry, publishing from the temporary name to the final name, and cleaning up a temporary.

At the same boundary, every other file-effect action checks the affected old, final, and temporary paths against applicable Directory Copy Target and temporary subtree claims. This covers each create, replace, move, remove, and temporary cleanup step, including cleanup during old-operation recovery. Check both operands of a rename. Apply the guard even when the old operation contains no Directory Copy action and the claim comes from current Known or the selected root. When absence of applicable Directory Copy claims is established, existing checks suffice. A rejected step uses the action's existing failure and recovery rules.

Require current proof of the relevant physical associations and destination name semantics. An implementation may reuse lexical comparisons and prior evidence whose relevant physical associations it revalidates at the immediate check. Unprovable disjointness prevents the next mutation. The existing [external filesystem concurrency limits](file-link.md#external-filesystem-concurrency) apply between the recheck and the filesystem operation.

## Execution Order

Apply is sequential. The planner first classifies normal lifecycle actions, then constructs and validates one combined DAG. The relation contains only typed legal lifecycle/replacement relations, canonical direct prerequisites from either declaration form, compact root-phase barriers, and permissible historical stale-removal topology. The planner rejects every combined cycle before operation creation or target mutation. An unsupported action-role pair is a blocking diagnostic with no fallback.

The only action roles are `current_create`, `current_change`, `current_handoff`, `stale_remove`, and `forget_missing`. Current-to-current direct and forward-stage relations are legal. `stale_remove` and `forget_missing` are stale actions and may relate only by reversing a selected applied-topology edge whose endpoints are stale. Current-to-stale, stale-to-current, and every unspecified pair are illegal. Resource-specific replacement or handoff predicates remain additional required safety predicates and never override this closed legality table.

The Plan stores unique actions, sorted direct action edges with `origin: "depends_on"`, compact barrier units, and a schedule that is a permutation of the action IDs. A barrier has stable ID `stage/<selected-root-instance-id>/<phase-name>`, sorted `after` barrier IDs, sorted input/output action-ID sets, and provenance containing only canonical resolved IDs. Empty phases remain graph nodes for transitive reachability without synthetic actions or n-by-m action edges. Direct edges, barrier incidences, action IDs, and schedule members are unique and canonical. A graph with an unknown reference, duplicate or noncanonical collection, invalid status/reason relation, invalid role relation, missing scheduled action, or cycle is invalid before recovery or target observation.

The schedule is a deterministic sequential topological order. Independent ready actions use fully qualified resource ID only as a tie-breaker. YAML mapping order, include order, declaration order, collection order, source order, and lexical renaming are not ordering APIs. An ordering-only declaration change creates no resource action, active operation, applied-topology update, or state rewrite. An unstaged resource creates no barrier membership. A satisfied prerequisite creates no synthetic action.

A successful current output action may advance an existing recorded barrier by adding its own member, independently proved predecessor relations, or both. It may add a proved relation while its member was already recorded and remains unchanged. When a new member would inherit an existing recorded `after` relation absent from current Desired, the planner also schedules that output behind the recorded predecessor membership, including its transitive recorded predecessors. A predecessor with a current action must succeed first; an unchanged recorded Known predecessor satisfies the relation. A stale predecessor or any relation that cannot be proved under the closed action-role table blocks the new member action before an operation or target mutation. The planner fixes the exact before and after facts before execution; unsuccessful actions publish neither. A successful stale action removes only its assigned recorded facts. If removing the final member empties a predecessor barrier, its same atomic topology delta also removes that barrier's references from surviving successor barriers, including barriers with current members. This cleanup does not create a stale scheduling edge or infer a new relation. The exact delta and recovery rules are in [State and Recovery](state-and-recovery.md#applied-lifecycle-topology-and-operations).

A failed or uncertain action stops every later planned mutation. Every unstarted action reachable from an unsatisfied or non-success terminal predecessor records a dependency skip naming that blocking action. Every other unstarted action records a global-abort skip naming the first failed or uncertain action that stopped execution. Verified earlier effects are not rolled back.

### Recorded-order conflicts

Before selecting a new topology delta, the planner compares resource-level reachability implied by the selected root's new direct edges and phase graph with reachability proven by both current and historical recorded topology for the same Known resource IDs. A path in one direction in recorded topology and a path in the opposite direction in proposed ordering is a conflict even if neither resource needs an action and even when phase names differ. The read-only Plan reports the endpoint IDs, old and proposed directions, and their recorded and declaration sources. It does not treat a newly declared phase as recorded membership for an unchanged Known resource.

The conservative rebuild set is computed from an undirected graph of recorded direct edges, barrier memberships, and barrier relations. It contains every connected component touching either conflicting endpoint, including all recorded members in those components. This expansion is diagnostic only and is never stored as pairwise topology edges. Any action that would publish the contradictory new relation is blocked before a new operation record or target mutation. Ordering-only changes alone create no operation or state rewrite. A non-dry-run apply may already have recovered an old operation; its effects are reported separately.

For old `A → B` and proposed `B → A`, the Plan reports both directions and the recorded component containing `A` and `B` as the minimum conservative rebuild set. If a recorded `C → A` shares the component, `C` is included. When an alias has changed, the recorded direction and rebuild set use the old IDs, while the proposed direction and rebuild instructions identify the current Desired IDs. Temporarily remove the listed current resources and any declaration references to them. Apply stale removal under recorded order until every recorded member and its old ordering facts are gone, then restore the new declarations and replan. An incomplete removal or uncertain operation cannot be presented as completed rebuilding. Stale removal follows only recorded topology, never the contradictory new declaration.

### Topology during an identity handoff

A state-only file-link or DirectoryLink handoff may replace the old ID in the same effective stage when the planner can prove the retained ordering. The planner uses the proved identity substitution when comparing recorded and declared ordering and scheduling inherited predecessors. The exact stage replacement preserves the recorded predecessor IDs and requires the same stage on both sides. An incident recorded direct edge, a different recorded stage or a required new predecessor on the same barrier blocks the substitution. Other identity-removing actions must also preserve all live ordering references to Known.

The planner projects each action's Known identity change and authorized topology delta together in execution order. After each projected success, every current and historical applied barrier member and direct edge endpoint must name a projected Known resource. Apply rejects an invalid projection before confirmation, a new operation record or any new planned target mutation. An identity-handoff topology diagnostic names both resource IDs and the affected stage or direct edge. Previously completed recovery is reported separately.

## Explicit Adoption

[Resource Adoption](adoption.md) uses the default Desired and the same no-follow observations and applied ordering model. Its verified selected members authorize current-output topology publication in dependency order, with fresh evidence for all required unchanged Known effects. Adoption has a separate prompt and atomic batch state update. It creates no lifecycle action, apply Plan, or recovery operation.

## Dry Run

`apply --dry-run` performs resolution, validation, observation, and planning only. Approved task observe processes may have author-controlled external effects.
It reports the same Planned Actions and blocking diagnostics as a non-dry-run apply at the point of observation.
It MUST NOT acquire an exclusive state lock, create an operation record, write state, create state or target directories, create temporary files in managed paths, or mutate a target. An explicit permanent task-observe approval may create the machine-local runtime parent directory and `loadout.yaml` under [Configuration](configuration.md#runtime-configuration); no other Loadout write is permitted.

## File-Copy and Cross-Effect Planning

The planner receives source fingerprints as part of Resolved Desired copy values.

The actions are `create_link`, `replace_link`, `relocate_link`, `remove_link`, `create_copy`, `replace_copy`, `relocate_copy`, `remove_copy`, `replace_ownership`, `replace_effect`, `forget_missing`, and `noop`.
`replace_effect` is the managed same-target handoff between `link` and `copy`.
It requires current Actual proof of the old Known effect and uses the final effect's publication contract; it never adopts an unmanaged entry.

| Desired effect | Known effect | Actual | Required result |
| --- | --- | --- | --- |
| Copy at unchanged target | Link | Expected old link | `replace_effect` with `old_effect: file_link`, `final_effect: file_copy` |
| Link at unchanged target | Copy | Expected old copy | `replace_effect` with `old_effect: file_copy`, `final_effect: file_link` |
| Copy at unchanged target under a new resource identity | Copy under a stale resource identity | Expected old copy | `replace_ownership` with `old_effect: file_copy`, `final_effect: file_copy` |
| Copy at unchanged target under a new resource identity | Copy under a stale resource identity | Missing | `create_copy` that supersedes the stale identity on success |
| Either final effect | Either old effect | Missing | Corresponding final-effect create; old Known remains until that action's normal state update rules apply |
| Either final effect | Either old effect | Any unexpected or unsafe observation | Blocked conflict |

For a handoff, the typed precondition is the complete old Known effect and the typed postcondition is the complete final effect. Neither handoff is state-only or adopts an unmanaged entry. [Link-to-Copy Effect Handoff](file-copy.md#link-to-copy-effect-handoff) and [Copy-to-Link Effect Handoff](file-link.md#copy-to-link-effect-handoff) own their respective mutation and failure aftermath; [State and Recovery](state-and-recovery.md#file-effect-action-records) owns the action record and atomic Known update.

A managed identity handoff requires a stale old resource identity, exactly one new Desired identity at the same normalized target, and current Actual proof of the old Known effect.
For `file_copy` effects, the new Desired source is resolved and fingerprinted before planning.
When the final copy fingerprint equals the old applied fingerprint, `replace_ownership` is state-only: after a final expected-copy observation, it replaces the old Known identity with the new one without allocating a temporary or mutating the target.
When the fingerprints differ, `replace_ownership` uses the [copy replacement lifecycle and recovery contract](file-copy.md#mutation-and-recovery), including its failure aftermath rather than the stronger link-replacement guarantee.
When the shared target is missing, the planner uses `create_copy` with the stale identity recorded as superseded state.
That create still has ordinary no-adoption create semantics, and only its verified success atomically removes the stale old Known identity while recording the new one.

The [file-link transition table](#transition-table) and [copy transition table](file-copy.md#planning) own ordinary create, noop, replace, relocate, remove, and forget-missing selection. Both effects block unmanaged and unsafe observations. Every selected action is scheduled through the combined DAG in [Execution Order](#execution-order).

## Directory-Link Effect

DirectoryLink uses the same planner boundary and combined-DAG scheduling contract. [Directory Links](directory-link.md#planning-transitions) owns its complete transition table, including contiguous relocation, same-effect identity handoff, and blocked mixed-effect handoff.

## Directory Copy Effect

[Directory Copies](directory-copy.md#planning-transitions) defines claim conflict precedence and the complete transition table. Its create, replace, remove, and forget use the existing scheduling roles. Each tree action is contiguous and publishes only its authorized Known and topology delta after verification.

## Schema Gate

Before a normal lifecycle command observes a target, reconciles an active operation, produces a plan, rewrites state, or mutates a target, it validates every profile and state document in that command's read set against the [Current Profile Schema](profiles.md#current-profile-schema) and [Current State Schema](state-and-recovery.md#current-state-schema).
For non-dry-run apply, acquiring the exclusive lock may precede this gate, but the gate precedes recovery and every other mutable state-repository operation.

If any required document has an unsupported schema version or invalid schema shape, the command reports invalid input and performs none of those actions.
In particular, it does not recover an older-schema active operation, inspect a target that matches an older-schema Known effect, or create a replacement state document. The explicit [Migration](migration.md) authoring operation is outside this lifecycle and is the only conversion path.
An absent state file is the only state input that the current contract treats as an empty Known state.

Inspection commands apply the same gate only to documents their read-only contract names.
They remain prohibited from acquiring the apply lock, recovery, state rewrite, and target mutation.
