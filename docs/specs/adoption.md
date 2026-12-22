# Resource Adoption

`loadout adopt` registers an explicitly selected batch of unmanaged effects as Known. Every selected effect must exactly satisfy its declaration in default Resolved Desired. The batch establishes ownership for subsequent lifecycle operations. Importing resources into declarations is a separate workflow. Ordinary `plan`, `apply`, and recovery continue to reject unmanaged matches.

## Eligibility

Each fully qualified resource ID must be unique, present in default Desired, and absent from Known. The complete batch must pass declaration, state, path-safety, and ownership-claim checks. An unavailable, missing, unsafe, unobserved, or conflicting effect blocks the batch.

| Effect | Required proof |
| --- | --- |
| [File link](file-link.md#observation) | The existing link has the exact expected link representation and target. |
| [File copy](file-copy.md#actual-and-ownership) | The regular file has the expected content fingerprint. |
| [Directory link](directory-link.md#typed-actual-and-known-effects) | The existing directory link has the exact expected link representation and target. |
| [Directory copy](directory-copy.md#tree-observation-and-fingerprint) | Complete no-follow observation proves the exact canonical Source manifest at the Target. |
| [Task](task.md#hashes-and-observation) | The approved Desired observe returns `satisfied`, apply declares no capture fields, managed-data references resolve, and a valid immutable artifact and complete Known effect can be prepared. |

File claims must be lexically and physically disjoint from competing selections, other Desired resources, all Known resources including stale claims, and protected paths. Task effect keys must pass the existing identity and conflict checks, including against unselected Desired and Known. Observation of a task does not establish exclusive ownership, provenance, or removal safety.

Adoption requires native no-follow claim primitives for every file effect it verifies. An unavailable primitive fails eligibility. Artifact and state publication require the platform's supported durability operations.

## Ordering

Use the existing [direct dependencies and stage barriers](lifecycle.md#execution-order) to compute deterministic order. A prerequisite must either be eligible in the selected batch or be unchanged Known with a freshly verified expected effect. This covers direct dependencies, effective phase predecessors, and transitive recorded predecessor memberships inherited through barriers. An unchanged Known resource whose declaration newly names a phase gains no membership from that declaration alone. Verify Known task prerequisites using their approved recorded observe and validated durable artifact.

Only the selected members authorize adding direct relations, barrier membership, and permitted advances. Existing unrelated topology is preserved. Every endpoint and member must exist in the resulting Known set. Stale prerequisites, ordering conflicts, cycles, and unproved ordering block adoption. Recorded ordering authorizes future lifecycle sequencing without asserting when or in which order the effects were created.

## Confirmation and Publication

1. Acquire the exclusive lifecycle lock before reading state for execution or observing an effect. Validate state and reject any active operation without performing recovery.
2. Resolve default Desired and establish the required observations, including Known task prerequisites. Apply the existing [observe approval](task.md#hashes-and-observation) contract before launching any unapproved observe. Prepare every Known addition, artifact reference, and topology change.
3. Present the ordered resource IDs, effect identities, authorized topology changes, and future removal consequences. Obtain separate affirmative adoption confirmation. Subsequent normal lifecycle operations may update effects or remove them after they leave Desired. A task's declared remove may subsequently execute.
4. Durably publish the immutable artifacts. Re-resolve and revalidate state, declarations, artifacts, path claims, conflicts, and topology. Freshly observe every selected effect and Known prerequisite. Approval must match the exact environment configuration, resource ID, and observe hash. Reject changed or unproved premises.
5. Under the same lock, the state repository validates and atomically replaces the complete Known and topology together under the [commit protocol](state-and-recovery.md#commit-protocol). Adoption records no active operation and Loadout performs no managed-target mutations or task apply/remove launches.

With implicit configuration selection, re-read the machine-local selection after confirmation and again before publication. If the selection resolves to a different configuration path or cannot be verified, reject the batch. An explicit `--config` keeps its own selection.

Cancellation and failure before replacement leave previous Known and topology authoritative. Failure after replacement but before the required directory flush reports the complete batch as published with durability unconfirmed. The repository does not roll back replacement and validates the surviving complete state at startup. Published unreferenced artifacts are eligible only for ordinary artifact GC.

Loadout writes are limited to the lifecycle lock and state infrastructure, task observation and artifact handling, and explicitly permanent observe approval. Approved observe commands are author-controlled and may have external effects. The lock excludes other Loadout lifecycle writers and carries only the existing [external filesystem concurrency guarantees](file-link.md#external-filesystem-concurrency).

## Known and Subsequent Lifecycle

File effects use their existing Known formats and definition hashes. For tasks, generation 9 records `origin: "adoption"`, valid durable artifact, old observe, removal mode, and `managed_data: {}`. The effect has no resolution ID, capture data, or successful execution record. [Task state validation](task.md#closed-normalized-execution-and-known-records) governs historical records and [inspection](inspection.md#known-resources) surfaces the provenance.

After publication, adopted resources use ordinary matching, drift, replacement, removal, and persistent release rules. Any later mutation requires the ordinary lifecycle's safety and ownership checks.
