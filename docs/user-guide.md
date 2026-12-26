# User Guide

This guide walks through a first setup and common commands. The [specifications](specs/README.md) define the exact behavior and safety rules. The examples use the current schema 10 contract. For an earlier binary, use the documentation for that release.

## Start a New Configuration

Run these commands from the directory that holds your source files, such as a dotfiles repository:

```sh
loadout init
loadout config use ./.loadout/config.yaml
```

`init` creates `.loadout/config.yaml` and an empty `.loadout/profiles/base.yaml`. The generated configuration names the current directory as the `native` local store and selects `base` as the default profile. `config use` selects that portable configuration for this machine, so later commands can omit `--config`. It asks for confirmation in an interactive terminal; use `--yes` in a non-interactive script. See [Initialization](specs/init.md) and [Configuration Authoring](specs/config-authoring.md).

You can check the selected configuration with `loadout config path`. If you prefer not to select one for the machine, pass `--config ./.loadout/config.yaml` to declaration commands instead.

## Manage a First File

Place a regular file named `example.txt` beside `.loadout/`, then put this declaration in `.loadout/profiles/base.yaml`:

```yaml
schema_version: 10
id: base
resources:
  example:
    type: file
    properties:
      kind: file
      source:
        store: native
        path: example.txt
      target: ~/.loadout-example.txt
      operation: copy
```

The source path is relative to the store root. The target is below your home directory and must have an existing parent directory. Choose a target that does not already contain an unmanaged entry; Loadout does not take ownership of one automatically. A file can use `operation: link` instead, and a real directory can use `kind: directory` with `operation: link`. See [Profiles](specs/profiles.md), [File Copies](specs/file-copy.md), [File Links](specs/file-link.md), and [Directory Links](specs/directory-link.md).

Review and apply the declaration:

```sh
loadout validate
loadout plan
loadout apply
```

`validate` checks the selected root and its included profiles, including declarations and sources. Pass a profile ID, such as `loadout validate base`, to select another root; without one, Loadout uses the configured default. `validate --all` is invalid. `plan` previews the actions without changing the target or state. `apply` checks the plan again before making changes and asks for confirmation in an interactive terminal. Use `loadout apply --dry-run` for another read-only preview or `loadout apply --yes` in a non-interactive script. See [Lifecycle](specs/lifecycle.md) and [CLI](specs/cli.md).

## Use an Existing Source Directory

You can keep the portable configuration separate from the source store. For example:

```text
loadout-config/
├── config.yaml
└── profiles/
    └── workstation.yaml

~/src/dotfiles/
└── gitconfig
```

`loadout-config/config.yaml` can point to that store:

```yaml
schema_version: 2
default_profile: workstation
profile_discovery:
  paths: [./profiles]
stores:
  dotfiles:
    type: local
    properties:
      path: ~/src/dotfiles
```

Define a resource in `loadout-config/profiles/workstation.yaml` with `source: { store: dotfiles, path: gitconfig }`, then select the configuration from `loadout-config/` with `loadout config use ./config.yaml`. Configuration-relative paths such as `./profiles` resolve from `config.yaml`; resource source paths resolve from their store root. See [Configuration](specs/configuration.md).

## Reuse Profiles and Set Order

A reusable profile can declare typed parameters. For example, `.loadout/profiles/shared-file.yaml` can use strings for its source and target paths:

```yaml
schema_version: 10
id: shared-file
parameters:
  source-path: string
  target-path: string
resources:
  config:
    type: file
    properties:
      kind: file
      source: { store: native, path: { parameter: source-path } }
      target: { parameter: target-path }
      operation: copy
```

A root profile can include it twice with different bindings:

```yaml
schema_version: 10
id: base
stages:
  source: { after: [] }
  destination: { after: [source] }
includes:
  - id: shared-file
    stage: source
    with: { source-path: git/work, target-path: ~/.gitconfig-work }
  - id: shared-file
    as: personal
    stage: destination
    with: { source-path: git/personal, target-path: ~/.gitconfig-personal }
resource_dependencies:
  - { before: shared-file/config, after: personal/config }
resources: {}
```

Create both source files in the store before validating. In this example, each parameter reference occupies an entire file property value. `as` defaults to the included profile ID. Give instances different names when their bindings differ. Only the selected root declares `stages`. Each include's `stage` places its whole subtree in that phase, overriding a phase declared deeper in that subtree. The `resource_dependencies` entry requires `personal/config` to follow `shared-file/config` and follows include aliases relative to `base`. See [Parameters and References](specs/profiles.md#parameters-and-references), [Includes](specs/profiles.md#includes), and [Orchestration](specs/profiles.md#schema-6-orchestration).

For task arguments and effect keys, see the [parameterized task example](specs/task.md#parameterized-task-example) and [profile schema](specs/profiles.md#current-profile-schema).

| Setting | What it controls |
| --- | --- |
| `stages.<name>.after` | The selected root orders phases across its include closure. |
| `includes[].stage` | An including profile places the included subtree in one phase; an outer assignment wins over an inner assignment. |
| `resources.<id>.stage` | A resource joins a phase unless an enclosing include assignment overrides it. |
| `depends_on` | A resource requires another resource in the same resolved instance. |
| `resource_dependencies` | An including profile requires one resource in its subtree to precede another resource in a different instance. |

To use a child that names phases on its own, create a dedicated root profile that includes it and declares the phases it needs.

As a separate example, use `depends_on` for one resource that must follow another. Use stages when a group must follow another group. This profile applies `git-ignore` after `git-config`, then applies `editor-config` after the `files` stage:

```yaml
schema_version: 10
id: base
stages:
  files: { after: [] }
  editor: { after: [files] }
resources:
  git-config:
    type: file
    stage: files
    properties:
      kind: file
      source: { store: native, path: git/config }
      target: ~/.loadout-gitconfig
      operation: copy
  git-ignore:
    type: file
    stage: files
    depends_on: [git-config]
    properties:
      kind: file
      source: { store: native, path: git/ignore }
      target: ~/.loadout-gitignore
      operation: copy
  editor-config:
    type: file
    stage: editor
    properties:
      kind: file
      source: { store: native, path: editor/config }
      target: ~/.loadout-editorconfig
      operation: copy
```

`depends_on` names a resource in the same resolved instance. For a dependency between included instances, declare `resource_dependencies` in a parent whose include closure contains both endpoints. Loadout orders applicable actions according to these relationships, independently of YAML declaration order. A prerequisite that is already satisfied needs no synthetic action, and stale removal follows only recorded ordering. Ordering-only changes do not create resource actions or rewrite state. See [Orchestration](specs/profiles.md#schema-6-orchestration) and [Execution Order](specs/lifecycle.md#execution-order).

By default, `plan` and `apply --dry-run` show each task action in one line and show phase and direct dependency details for listed file changes. Use `--verbose` to see these details and their declaration sources for every Desired resource, including already satisfied resources. Task details appear directly under the action when there is one. During normal `apply`, listed changes include these details by default and `--verbose` covers every Desired resource. Desired-resource inspection also shows these details.

If `plan` reports that new ordering contradicts recorded ordering, read its old and proposed relations and the complete rebuild set. Remove every resource in that set from Desired, apply the stale-removal plan until every member and its old ordering facts are gone, then restore the new declarations and run `plan` and `apply` again. Finish any failed or uncertain operation through the recorded-state recovery or retry path before treating the rebuild as complete. A read-only `plan` or dry run does not recover an operation; a normal `apply` may first recover an earlier operation and reports those effects separately. See [Recorded-order Conflicts](specs/lifecycle.md#recorded-order-conflicts).

## Inspect and Maintain

```sh
loadout status
loadout diff
loadout profile list
loadout resource list
loadout resource list --known
loadout config list
```

`status` compares the selected Desired definitions, Known records, and Actual observations. `diff` reports drift against Known records without reading portable configuration or profiles. Both display differences, unavailable observations, and unfinished operations. `status` counts healthy resources, and `diff` counts expected observations. Review a fresh `plan` before applying changes. See [Inspection](specs/inspection.md).

A copied file can count as healthy in `status` when its definition matches and its target still matches the recorded content. `plan` compares the current source with that recorded content to determine whether to replace the copy.

`profile list` lists discovered declarations. `resource list` lists the selected root's resolved resources, and `resource list --known` lists recorded resources. `config list` shows the selected configuration path, default profile, and configured stores. Each list includes all entries in its view.

### Adopt existing matching effects

Use `loadout adopt base/settings base/job` to register selected effects that already match the default profile. Include `--config <path>` to select a portable configuration explicitly. Run the command in a terminal and review its proposal before confirming. For tasks, Loadout may ask separately for permission to run the declared observation.

After adoption, a normal apply may update those effects or remove them when they leave Desired. For a task with a declared remove command, the normal lifecycle may run that command. [Resource Adoption](specs/adoption.md) explains eligibility and failure outcomes.

### Choose a report format

| Command | Default text | `--verbose` text |
| --- | --- | --- |
| `plan` | Executability, planned changes and reasons, and blocking diagnostics. An executable plan counts changes and satisfied resources. | Include no-op actions and phase and dependency details for every Desired resource. |
| `status` | Definition differences, resources on one side only, drift, unavailable observations, and unfinished operations. | Include healthy resources and their observations. |
| `diff` | Drift, unavailable observations, and unfinished operations. | Include expected observations for Known resources. |
| `profile list`, `resource list` (Desired or `--known`), `config list` | All entries with identifying details. | |

For example, run `loadout status --verbose` to see observations that the default summary counts. All the commands in the table also accept `--format text` for the default text. Use `--format json` for a complete report you can save or filter in a script.

```sh
loadout plan --format json
loadout status --format json
loadout diff --format json
loadout profile list --format json
loadout resource list --format json
loadout resource list --known --format json
loadout config list --format json
```

JSON includes every row, so use `--verbose` only with text. Read the command's exit status alongside stdout. A blocked plan returns `2` with a report, and an unavailable observation can return `1` with a partial `status` or `diff` report. A failure before a report is available leaves stdout empty. When a report is available, stdout contains one JSON object with `format_version` set to `4`. Prompts and warnings go to stderr.

Task observation permissions apply in either format. In an interactive terminal, deny, allow once, or save approval permanently. For a non-interactive run, use `--allow-observe` to grant permission for that invocation. Only the permanent choice saves approval, and Loadout saves it before the observe command starts. See [CLI Output](specs/cli.md#output) and [Task Observation](specs/task.md#hashes-and-observation).

### Migrate older configurations

If your existing profile or state files use an older supported schema, run `loadout migrate --config <path>` before normal lifecycle commands. Migration previews the complete document inventory and any broader phase ordering before confirmation. A schema-5 state can advance to schema 6 only without an active operation or recorded topology. If it rejects nonempty topology, finish old-schema removal and recovery until both recorded topology arrays are empty; do not edit state by hand. If it rejects ambiguous child phases or qualified dependencies, reorganize the affected root phases or parent dependency declarations, then rerun migration. See [Migration](specs/migration.md).

## Update Managed Tasks

For an existing schema-9 environment, preview the explicit migration against its configuration and accept it before using schema 10:

```sh
loadout migrate --config ./.loadout/config.yaml
```

To add a declared update, add an `update` mapping under the properties of an already managed task without apply capture. For example, a tool provider may supply a command that refreshes an installation within the version range already enforced by observe:

```yaml
update:
  run:
    process:
      executable: /opt/tools/bin/tool-manager
      arguments: [refresh, my-tool]
  working_directory: "~/tools"
  timeout_seconds: 120
```

Use an executable and arguments supplied by the task's author. The author must ensure the old removal contract remains valid after the refresh and that the update leaves other resources and Loadout control data alone. Adding or changing this mapping keeps the existing task definition and observe approval.

Preview the ordered batch and confirm execution separately:

```sh
loadout update --dry-run --allow-observe
loadout update --allow-observe
```

The preview can run approved observe commands. Loadout takes no exclusive lock and writes no files during preview. Use `--yes` for execution in a non-interactive session. Previous operations block both forms until handled through the normal recovery path.

After an interrupted or uncertain update, identify its operation and action IDs using `loadout status` or `loadout diff`. Ordinary `apply` can recover a saved verified outcome without rerunning the update. If the outcome is uncertain, preview the available state resolution:

```sh
loadout resolve <operation-id> <action-id>
loadout resolve <operation-id> <action-id> --as keep-known
```

Choose `keep-known` only after checking that the old management and removal contracts still hold. Loadout requires an approved matching observation and records that judgment in the audit. See [Managed Task Updates](specs/update.md) for the complete contract.
