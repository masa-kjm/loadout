# Architecture Overview

## Purpose

Loadout is a portable local environment manager.
It converges a machine toward the desired resource set produced by one composed root profile while leaving source assets in their native files and formats.

Loadout owns profile composition, resource lifecycle planning, local state, conflict detection, and the safe mutation of supported resources.
It does not reimplement package managers, runtime version resolution, secret management, or the side-effect guarantees of arbitrary commands.

## v0.8.0 Core

v0.8.0 supports two closed effects for one regular file from a local store: a link or a content-owned copy at a target path, plus a directory symbolic link for one local-store real directory.
It retains read-only inspection of profiles, resources, and selected Desired/Known/Actual relations.
Profiles may declare closed typed parameters and compose explicitly named instances; resolution substitutes those values before it produces Desired state.
Profiles may additionally declare stable stages and direct prerequisites between canonical resolved resource instances. Task resources, remote stores, directory copying, parallel execution, numeric priorities, generic before/after relations, and declaration or include ordering controls are not part of the v0.8.0 executable surface.

The current contract does not expose an external resource-plugin API.

## Current Task Extension

The current contract also admits [tasks](../specs/task.md) alongside file effects. A task observes and changes an author-defined external effect through explicit processes, with no managed target path or exclusive ownership proof. An approved observation can have external effects, and an explicit permanent approval choice can update machine-local runtime configuration. The responsibility boundaries below apply to task actions with these task-specific exceptions.

## System Model

The architecture separates declarations, past confirmed effects, and current observations.

```text
Declared Configuration
        |
        v
Resolve and Validate
        |
        v
Resolved Desired ----+---- Known State Repository
                    |              |
                    |              v
                    +---- Actual State Inspector
                                   |
                                   v
                        Planner (pure decision)
                                   |
                                   v
                                  Plan
                                   |
                                   v
                         Executor and Filesystem
                                   |
                                   v
                         Verify and Commit State
```

The command layer invokes this flow, presents diagnostics, obtains confirmation when required, and maps results to output and exit status.
The application workflow coordinates the calls in the required [Lifecycle](../specs/lifecycle.md) order. Coordination may reside in command code or an internal use case, but it does not make resource-ownership, path-safety, planning, or durable-state decisions.

Inspection is a sibling query path.
Profile inspection reads declarations, Desired-resource inspection reads a resolved Desired set, Known-resource inspection reads validated state, and `status` combines typed Desired, Known, and Actual facts for one selected profile.
`diff` continues to compare Known and Actual state without resolving Desired state.
Neither command family invokes the planner, executor, preflight, recovery, or a mutable state-repository operation.

## Core Data Model

### Declared Configuration

Declared configuration is the user-authored configuration and profile input.
It includes profile IDs, explicit instance includes and typed bindings, resource declarations, store references, and user-facing path syntax.
It is not an input to the planner.

### Resolved Desired

Resolved Desired is the canonical desired resource set for a selected root profile.
It has resolved instances, stable fully qualified resource IDs, bound stores, and normalized paths.
It contains no YAML syntax, store ID, home-directory shorthand, relative path, profile-include traversal, or unresolved orchestration reference for downstream layers to interpret. Its orchestration facts use only canonical fully qualified resource and stage IDs.

### Known

Known state is the durable record of resource effects Loadout has successfully verified and committed or a task effect explicitly resolved by the user.
File-effect Known records applied facts needed for later ownership checks; task Known records the old execution and observation materials without proving exclusive external-effect ownership. Applied Lifecycle Topology retains only committed action facts.
Known state is evidence of a past operation or manual task resolution, not proof that the current environment still has the expected effect.

### Actual

Actual state is the current observation of a file resource target and its relevant parents, or the typed result of an approved task observation.
For a file-link resource it distinguishes the expected link from other links and entries; for a file-copy resource it distinguishes a regular file whose bytes match the recorded ownership fingerprint from another regular file, other entries, and unsafe paths; and for a directory-link resource it distinguishes the typed expected directory symbolic link from unmanaged links, file links, junctions, reparse points, other entries, and unsafe paths.
Actual state is not persisted as an assertion of ownership.

### Plan

A Plan is an immutable, deterministic decision derived from Resolved Desired, Known, and Actual state.
It contains executable resource actions, compact barrier units, direct action edges, a fixed deterministic schedule, planner-selected topology authority/deltas, their reasons, and blocking diagnostics.
Conflicts are diagnostics that make a plan non-executable; they are not executable actions.

### Resource Execution Plan

A Resource Execution Plan is the executor-ready payload for one planned action.
It identifies any resolved target, the expected precondition, the required post-condition, and the state update and topology delta that become eligible only after action-specific success verification.

## Lifecycle Flow

### Validate

Validation parses and resolves declarations, checks their semantic consistency, and reports diagnostics without mutating the managed environment.
It validates only what can be established from declarations and safe configuration resolution.

### Plan

Planning receives Resolved Desired, Known, and Actual state and produces a deterministic Plan.
The planner does not read the filesystem, access stores, mutate state, invoke commands, or render terminal output.

### Apply

Apply acquires the state lock before it observes mutable state for execution.
It prepares the selected declarations and required approvals before recovering an earlier operation. Once recovery closes, it completes Source validation, obtains resulting Known and fresh Actual state, plans and preflights new work, and records and executes the confirmed operation. It then verifies each result and commits the authorized Known facts. [Apply](../specs/lifecycle.md#apply) specifies the separate recovery and execution claim inputs.

The executor rechecks safety-sensitive file preconditions or task execution inputs immediately before mutation or launch because the environment may have changed after planning.
If a recheck fails, the executor aborts the action; it does not reinterpret the action or select a replacement action.

### Determinism

Apply is sequential in v0.8.0. The planner first classifies lifecycle actions, then validates one combined DAG of typed legal lifecycle relations, canonical direct prerequisites, compact stage barriers, and permitted stale topology relations. Execution order is its recorded topological schedule. Independent ready actions use fully qualified resource ID only as a tie-breaker. YAML mapping order, include order, declaration position, source order, and lexical renaming are not ordering controls.

## Responsibilities

| Subsystem | Responsibility |
| --- | --- |
| Command adapter | Parse command input, invoke or coordinate the application workflow, request confirmation, render diagnostics and reports, and choose exit status. |
| Configuration loader | Locate and parse machine-local configuration and portable profiles. |
| Resolver and validator | Compose profiles, bind paths and stores, normalize declarations, and reject invalid desired state. |
| Actual state inspector | Observe managed file targets and safety-relevant filesystem facts, and run only approved task observations. |
| Planner | Classify Resolved Desired, Known, and Actual state into a deterministic Plan. |
| Executor | Perform planned actions, recheck immediate mutation safety, and verify post-conditions. |
| State repository | Own the state lock, operation records, durable Known state, and atomic commits. |
| Migration facade | Register private adjacent-generation routes, plan the complete mixed inventory, prove compatibility, bind and compare the confirmed snapshot, and sequence separate internal state and profile migration responsibilities; expose only request, presentation, and outcome data to the command adapter. |
| Filesystem implementation | Perform platform-specific filesystem observation and mutation behind the executor's contract. |
| Inspection query | Assemble typed reports from declarations, Resolved Desired, Known state, and Actual observations without making a lifecycle decision; task approval is handled at the command boundary. |

## Resource-Type Evolution

Each resource type belongs to the same lifecycle: parse, resolve, inspect, plan, execute, verify, and commit.
Adding a type may add a handler at those boundaries, but it must not cause command code to duplicate planning or ownership decisions.
No handler may write durable state directly, render terminal output, or accept unresolved configuration syntax.

This is a controlled internal extension boundary; shared abstractions must serve a boundary used by supported resource types.

## Platform Isolation

The planner is platform-agnostic after resolution.
Platform-specific code is limited to path resolution, filesystem observation, resource creation, replacement behavior, and durability primitives.
An unsupported or unsafe platform condition is a blocking diagnostic before a managed target is changed.

The specifications define the exact Unix and Windows behavior, including path containment and link semantics.
