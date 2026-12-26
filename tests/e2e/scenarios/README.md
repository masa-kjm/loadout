# Scenario Set

These scenarios are the initial contract for an automated CLI acceptance runner. Each scenario must create fresh temporary home, configuration, state, and local-store directories, copy the shared fixture inputs, and remove only directories it created.

| Scenario | Expected evidence |
| --- | --- |
| `validate` | A valid environment and profile pass validation without inspecting or mutating the target. |
| `plan` | An empty Known state and missing target produce an executable create plan without mutation. |
| `apply` | The file link is created, verified, and recorded in Known state. |
| `apply-again` | Repeating apply produces only `noop` behavior and leaves target, state, and store content unchanged. |
| `diff` | Managed, missing, wrong-link, and other-entry observations are reported without mutation. |
| `dry-run` | Apply dry-run leaves target, state, store, and control files byte-for-byte unchanged. |
| `blocked-unmanaged-target` | An unmanaged target blocks the plan and is not removed, replaced, or adopted. |
| `blocked-unsafe-parent` | A symbolic-link parent on Linux or a junction parent on Windows blocks the plan without a new operation record or target mutation. |
| `imports` | The guest can read and edit a local copy of staged files and directories. |
| `migration` | v0.10.4 creates schema-7 Known in the guest. The current binary explicitly migrates the profile and state to schema 10, preserves Known and target/store snapshots, and plans only a no-op. |

The runner should use `--yes` for non-interactive apply and assert exit-status classes from the [CLI specification](../../../docs/specs/cli.md). It should assert behavior and filesystem/state snapshots rather than exact human-readable wording.

## Compatible fixtures

- `current` uses the shared [schema-10 fixture](../../fixtures/config/valid) with the version from the working tree's Cargo manifest.
- `schema7` substitutes the [v0.10.4 profile](../fixtures/schema7/workstation.yaml) and uses the same portable configuration and store. The release's file-link CLI coverage uses JSON report version 1. The working-tree binary uses report version 3.
- `auto` selects the fixture from the observed version or migration scenario. For migration, select `auto` or `schema7` and supply the working-tree version as the primary binary. An unsupported scenario, fixture, and binary version combination fails during initialization. Manual mode and the standalone imports case can use other binaries.
