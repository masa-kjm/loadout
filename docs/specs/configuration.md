# Configuration Specification

## Scope

This specification defines the current machine-local runtime configuration, portable environment configuration, local stores, and path syntax.
It does not define profile files or resource behavior; see [Profiles](profiles.md), [File Links](file-link.md), and [File Copies](file-copy.md).

## Runtime Locations

Loadout uses the following platform locations when a path is not supplied explicitly:

| Platform | Runtime configuration directory | State directory |
| --- | --- | --- |
| Linux and WSL | `$XDG_CONFIG_HOME/loadout`, or `~/.config/loadout` | `$XDG_STATE_HOME/loadout`, or `~/.local/state/loadout` |
| Windows | `%APPDATA%\\loadout` | `%LOCALAPPDATA%\\loadout` |

The runtime configuration file is `loadout.yaml` in the runtime configuration directory.
The default portable environment configuration file is `config.yaml` in the same directory.
The state directory is owned by Loadout and is not configurable by an environment configuration file.

## Runtime Configuration

`loadout.yaml` is machine-local.
It selects the portable environment configuration and must not contain resources, profiles, or state.

```yaml
schema_version: 2
config_path: /home/example/dotfiles/loadout/config.yaml
task_observe_approvals: []
```

`schema_version` is REQUIRED and must be `2` for new runtime writes. A schema-1 runtime file remains readable with no task observation approvals; it is never upgraded implicitly.
`config_path` is optional.
When omitted, Loadout uses the default portable environment configuration file.

The path is resolved relative to the directory containing `loadout.yaml` when it is relative.
An absolute path and a home-relative path beginning with `~/` are also allowed.
Unknown fields are errors.

Schema 2 adds optional `task_observe_approvals`, defaulting to an empty array. Each closed entry has `environment_config` (the normalized absolute selected portable configuration path), fully qualified `resource_id`, and `observe_hash` in canonical `sha256:<lowercase-hex>` form. Duplicate triples and unknown fields are invalid. Approvals are machine-local and are never stored in portable `config.yaml`. The exact approval and observation contract is [Tasks](task.md#hashes-and-observation).

Among task-observation commands, only an explicit interactive choice to allow the listed observations permanently may create or update `loadout.yaml`. `config use` has its separate explicit runtime-selection write contract in [Configuration Authoring](config-authoring.md#runtime-selection-write). A permanent-approval update preserves `config_path` and existing approvals, deduplicates additions, safely rechecks the destination, and publishes atomically from the same directory before the observations run. If the runtime parent is absent, its creation follows the no-follow component and failure-retention rules in [Runtime Parent Creation](config-authoring.md#runtime-parent-creation). It upgrades schema 1 to 2, or creates schema 2 with omitted `config_path` if absent. Before replacing an existing runtime file for an approval, Loadout retains that file through a verified same-directory hard link. If it cannot retain the file, it stops before replacement. Loadout creates the same-directory publication marker `.loadout-runtime-publication` and pending marker `.loadout-runtime-publication-pending` exclusively before rechecking the source. It synchronizes the directory with both markers in place where supported, before publishing the candidate. Other Loadout readers and publishers encountering either marker report a runtime error. Readers check the marker paths directly and verify that the opened runtime file is still the file at the configured path. After verifying and synchronizing the candidate, Loadout removes the publication marker and synchronizes that removal where supported while the pending marker still blocks access. A new approval becomes available when Loadout clears the pending marker after that synchronization succeeds. Loadout then attempts to synchronize removal of the pending marker as cleanup. If cleanup is not durable, an interruption may leave a pending marker that blocks access to a confirmed runtime file. If approval publication fails before clearing the pending marker, including failure of the synchronization after removing the publication marker, Loadout skips observation and reports the failure. It restores the prior file or prior absence after checking that it still owns the candidate at the same parent. It preserves externally changed entries and reports failed restoration or unconfirmed durability separately. An interrupted publication or unconfirmed restoration can leave one or both markers and block access. To recover, establish that no publisher is active, verify or restore the last confirmed runtime file, then remove any remaining publication and pending markers before retrying. Read-only commands never create either marker. External tools must coordinate their own writes. Denial, one-time permission, and `--allow-observe` do not write runtime configuration. To revoke saved permission, locate the file with `loadout config path --system` and remove only the selected triple or set `task_observe_approvals: []`; keep schema 2 and `config_path`. Loadout does not prune old approvals.

## Environment Configuration

The portable environment configuration identifies profiles and local stores.
It may be stored in any repository and is selected by `loadout.yaml` or the CLI `--config` option.

For `--config`, a relative path is resolved from the current working directory.
An absolute path and a home-relative path beginning with `~/` are also allowed.
The CLI option takes precedence over `loadout.yaml`.

### Initial Portable Bundle

`loadout init` creates a portable environment bundle at `./.loadout` below the current working directory.
Its exact layout and creation safety contract are defined by [Initialization](init.md).
The generated environment configuration uses `..` as the local-store root, so native assets remain beside rather than inside the Loadout control directory.
Initialization does not select the generated configuration; use `--config ./.loadout/config.yaml` when invoking a declaration command.

```yaml
schema_version: 2
default_profile: workstation

profile_discovery:
  paths:
    - ./profiles

stores:
  dotfiles:
    type: local
    properties:
      path: .
```

`schema_version` is REQUIRED and must be `2`.
`profile_discovery` and `stores` are REQUIRED.
`default_profile` is optional.
Unknown fields are errors at every object level.

### `profile_discovery`

`profile_discovery.paths` is a non-empty ordered list of directories.
Each path is resolved relative to the environment configuration file when it is relative.
Each resolved directory must exist and be a directory.

Loadout discovers regular files with a `.yaml` extension directly in each directory.
Discovery is not recursive, and Loadout does not follow a symlink, junction, or reparse point while scanning a discovery directory.
All discovered profile IDs must be unique across every discovery directory.

The path order does not establish override priority.
A duplicate profile ID is an error that reports every defining file.

### `stores`

`stores` is an object keyed by store ID.
A store ID uses the same identifier grammar as a profile ID.
The only current store type is `local`.

```yaml
stores:
  dotfiles:
    type: local
    properties:
      path: ~/src/dotfiles
```

Every store declaration has a REQUIRED `type` and a REQUIRED `properties` object.
`properties` is type-specific: unknown fields are errors, and a property valid for one type is not implicitly valid for another type.
Unknown store types are errors.

For `type: local`, `properties.path` is REQUIRED and identifies an existing directory.
The store path may be absolute, home-relative, or relative to the environment configuration file.
It may contain `..` because it is a configuration-level root path.

The resolved store root is used only to read source assets.
Loadout MUST NOT modify its contents while resolving, planning, applying, or recovering a resource.

The [Configuration Authoring](config-authoring.md) specification defines the separate commands that inspect or deliberately edit configuration.
Those commands do not change the schema or make store contents writable.

## Path Syntax

Configuration-level paths are `config_path`, `profile_discovery.paths[*]`, and `stores.*.properties.path` for a local store.
They accept absolute paths, `~/` paths, and paths relative to the environment configuration file or runtime configuration file as specified above.
Environment variables other than the leading `~/` form are not expanded.
On Windows, an absolute configuration-level path uses the same normal DOS or ordinary UNC representation as resolved file-link paths; verbatim and device namespaces are rejected as defined in [Windows Path Representation](file-link.md#windows-path-representation).

Resource-local paths have stricter rules and are defined by the File Links specification.
A lexical path-prefix comparison is never sufficient to prove filesystem containment.

## Default Profile

When `default_profile` is set, it must equal a discovered profile ID.
It supplies the root profile for `validate`, `plan`, and `apply` when their optional positional profile ID is omitted.
It does not record an active profile and does not alter profile composition.
