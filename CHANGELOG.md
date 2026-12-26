# Changelog

## Unreleased

- Added interactive `loadout adopt` to register an explicitly selected batch of existing effects that exactly match the default profile. Adoption records ownership and dependency order together without changing the effects. Later `apply` runs can update or remove adopted effects.
- Added `loadout update` to run optional `properties.update` commands for eligible managed tasks in the default profile. Updates run in dependency order and preserve Known state and applied ordering.
- Added schema 10 and JSON v4 reports.
- `loadout apply` can recover a verified update without rerunning it. `status` and `diff` show interrupted updates, and `loadout resolve <operation-id> <action-id> --as keep-known` can close an eligible uncertain update while preserving Known and recording the operator's decision.
- Fixed ownership handoffs for managed file and directory symlinks. Renaming an include alias can preserve the existing symlink and its recorded stage order when the resource stays in the same effective stage. Plans that cannot preserve recorded ordering are blocked before applying changes.
- `loadout apply` now recovers eligible interrupted symlink ownership handoffs before planning new changes. When recovery cannot verify the handoff, it retains the operation and reports why it is blocked.

## v0.11.1

- Fixed Directory Copy on Windows when NTFS entries have kernel-managed extended attributes.
- Fixed Windows configuration selection for relative paths starting with `./` or `.\`, including `--config` and `config use`.

## v0.11.0

- Added schema 8 Directory Copy resources for managed directory trees. Existing schema 7 profiles and state migrate with `loadout migrate --config <path>`.
- Added schema 8 JSON v2 reports.
- Directory Copy supports Linux/ext4 and Windows/NTFS. macOS/APFS is not supported in this release. Hosted macOS CI verified Directory Copy on disposable APFS images mounted with `nodev`, while the ordinary APFS Data volume rejected it before writes. Other APFS volume types and mount configurations are unverified.

## v0.10.4

- Fixed Windows PowerShell execution for bundled task scripts by using a verified ordinary drive path when available. This lets PowerShell run local scripts whose extended drive paths it would otherwise treat as remote.
- Simplified task output in `plan` and `apply --dry-run`, placed verbose phase and dependency details below the corresponding task action, and preserved observation diagnostics on stderr when planning fails.

## v0.10.3

- Fixed bundled task scripts on Windows so Loadout can run PowerShell observations and execute apply and remove commands.

## v0.10.2

- Added string profile parameter references for task effect keys and individual process or script arguments in `observe`, `apply`, and `remove`.
- Reject NUL characters in parameterized task arguments during resolution and in captured strings used as removal arguments during removal preflight.

## v0.10.1

- Added versioned JSON reports to `plan`, `status`, `diff`, `profile list`, `resource list` (including `--known`), and `config list`. Use `--format json` for complete reports with lossless native path encoding.
- Made the default text output for `plan`, `apply`, `status`, and `diff` more concise. Use `--verbose` to show the full details. When an observation fails, `status` and `diff` retain independently available results and any active operation.
- Added explicit migration hints for supported legacy profile and state schemas. Unsupported state schemas and missing configuration files in `config list` now return exit code `2`.

## v0.10.0

- Added schema-7 task resources with separately approved observation, planned apply and removal commands, and ordering alongside file resources.
- Added durable task execution and recovery, bounded task diagnostics, and audited manual resolution of running or uncertain task actions with `loadout resolve`.
- Added schema-6-to-7 migration for profiles and state. Upgrade existing schema-6 environments with `loadout migrate --config <path>` before running lifecycle commands. Migration preserves recorded file ownership and applied ordering.

## v0.9.0

- Added schema-6 ordering across included profiles with root stages, include stage assignments, and cross-instance resource dependencies.
- Recorded and recovered verified ordering facts with lifecycle actions, and reported conflicts with recorded order and the resources that need rebuilding.

## v0.8.3

- Allow profiles to bind `source.path` from a string parameter.
- Allow parameterized includes to omit `as`, defaulting to the included profile ID and rejecting conflicting bindings under the same instance name.

## v0.8.2

- Replaced `migrate state` and `migrate profiles` with one confirmed `loadout migrate --config <path> [--to-schema 4|5] [--yes]` command.
- Added continuous schema-3-to-4-to-5 migration for mixed state and profile inventories, including target generation 4, complete preflight, confirmed-snapshot checks, and resumable partial publication.

## v0.8.1

- Added compact, deterministic lifecycle action-graph scheduling with fail-closed relation validation, durable applied lifecycle topology, and recovery-aware operation records.
- Added explicit schema-4-to-5 state and profile migration for existing v0.7.0 installations.

## v0.7.0

- Added composable schema-4 profiles with typed parameter bindings and stable resource identities for profile instances.
- Added explicit state-first schema-3-to-4 migration for profiles and durable Known state, including complete inventory preflight and safe publication.

## v0.6.0

- Added `directory`/`link` resources for local-store real directories, with typed DirectoryLink ownership, no-follow observation, deterministic lifecycle transitions, durable recovery, and native Unix and Windows conformance evidence.

## v0.5.0

- Added content-owned `file` copy resources with exact-byte fingerprint ownership, no-replace publication, verified staged replacement, link/copy effect handoff, and durable recovery classification.

## v0.4.0

- Added read-only `status`, `profile`, and `resource` inspection commands for declared profiles, Resolved Desired resources, validated Known records, active operations, and no-follow Actual observations.

## v0.3.0

- Added portable environment initialization and explicit configuration authoring commands.
- Added `config path`, `config list`, and `config get` for read-only configuration inspection.
- Added `config use` for validated machine-local portable configuration selection and `config set` for presentation-preserving edits of supported configuration fields.

## v0.2.0

- Rebuilt Loadout as an incompatible v0.2.0 release; v0.1 configuration, state, commands, resources, and behavior are not supported.
- Added composed profile configuration, validated local stores, deterministic planning, and conflict detection for local file-link resources.
- Added the `validate`, `diff`, `plan`, and `apply` commands, including confirmation and dry-run support.
- Added ownership-aware file-link create, remove, replace, relocate, and managed identity-handoff lifecycles that reject unmanaged target takeover.
- Added durable state, exclusive locking, atomic state commits, and recovery of interrupted operations.
