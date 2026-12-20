# Loadout end-to-end runner

Run a working-tree build, a published release, or an existing executable in a disposable Linux container or Windows Sandbox desktop. The runners stage files before booting the guest and turn off guest networking. They share only the staged input (read-only) and the run's result directory. Loadout runs from a guest-local copy with its own home, runtime configuration, state and store.

## Prerequisites

- Linux needs Bash, a local Docker daemon, Python 3.11 or newer, jq, GNU coreutils, and curl for releases. The runtime uses Debian trixie. Working-tree builds use the matching Rust trixie image with the repository's pinned toolchain.
- Windows needs Windows 11 24H2 or newer with Windows Sandbox enabled, the `wsb.exe` management CLI, an interactive desktop, and Windows PowerShell 5.1 or newer. Working-tree builds need the pinned native Rust toolchain and MSVC build tools on PATH. Use the native architecture's PowerShell and Cargo. The runner uses the Sandbox ID for lifecycle management and opens its desktop with `wsb connect`. [Windows Sandbox CLI](https://learn.microsoft.com/en-us/windows/security/application-security/application-isolation/windows-sandbox/windows-sandbox-cli)

Image preparation, Cargo dependencies, and published release downloads can require host network access. The official Linux release targets are x86-64 and Arm64 GNU, and the official Windows release target is x86-64 MSVC. For other releases or locally built binaries, give the runner a compatible executable directly. Published archives are checked against their accompanying SHA-256 file before the executable is extracted, and `--version` in the guest must match the requested tag.

## Run

Run from the repository root. Select a mode (`auto` or `manual`) and one binary source in each invocation.

### Linux

```bash
tests/e2e/linux/docker/test.sh --mode auto --build
tests/e2e/linux/docker/test.sh --mode auto --release v0.10.4
tests/e2e/linux/docker/test.sh --mode manual --binary /path/to/loadout \
    --import '/path/to/notes_file.txt' 'notes/notes_file.txt' \
    --import '/path/to/sample_folder' 'samples'
tests/e2e/linux/docker/test.sh --mode auto --build --scenario migration
```

Each `--import SOURCE DESTINATION` copies one host file or directory to one path relative to `$LOADOUT_E2E_IMPORTS` inside the guest. Repeat `--import` for each pair. The host originals stay in place. In the manual example above, the copies appear at these paths:

| Host source | Path inside the guest |
| --- | --- |
| `/path/to/notes file.txt` | `$LOADOUT_E2E_IMPORTS/notes/notes file.txt` |
| `/path/to/sample folder` | `$LOADOUT_E2E_IMPORTS/samples/` (the copied directory and its contents) |

### Windows

```powershell
$runner = '.\tests\e2e\windows\sandbox\test.ps1'
& $runner -Mode auto -Build
& $runner -Mode auto -Release v0.10.4
$imports = @(
    @{ Source = 'C:\fixtures\notes_file.txt'; Destination = 'notes/notes_file.txt' }
    @{ Source = 'C:\fixtures\sample_folder'; Destination = 'samples' }
)
& $runner -Mode manual -Binary 'C:\build\loadout.exe' -Import $imports
& $runner -Mode auto -Build -Scenario migration
```

Each entry in the Windows `-Import` array uses the same source-to-destination mapping, relative to `$env:LOADOUT_E2E_IMPORTS`. Imports accept ordinary files and directories with spaces or Unicode names. Specify disjoint destinations and keep the staging and output locations outside imported directories. Windows also rejects reserved devices, alternate-stream syntax, trailing dots and spaces, case aliases, and names that could be generated DOS short aliases. Build link and junction fixtures inside the guest. Keep import source directories stable while the host stages them.

Manual mode prints the binary version and paths, including the portable configuration file and the imports directory. To try the copied fixture, use `loadout validate --config "$LOADOUT_E2E_CONFIG"` in Bash or `loadout validate --config $env:LOADOUT_E2E_CONFIG` in PowerShell. Edit the files under `LOADOUT_E2E_IMPORTS` in the guest and exit the shell normally to complete the run.

Automatic mode defaults to `all`. Select a case with `--scenario` or `-Scenario`. The `imports` case exercises copying and editing the staged material, and `all` includes it when imports are present. The `migration` case uses v0.10.4 as the baseline, or takes a local copy of that version through `--baseline-binary` or `-BaselineBinary`. See the [scenario specifications and fixture compatibility](scenarios/README.md).

## Results

The runner prints the output path before guest startup. A fresh child directory under `${TMPDIR:-/tmp}/loadout-e2e-results` on Linux or `%TEMP%\loadout-e2e-results` on Windows holds `stdout.log`, `stderr.log`, and `result.json` when the guest completes. Change the parent with `--output-root` or `-OutputRoot`. On Windows, supply an existing parent or a new directory immediately below an existing parent. Manual shell I/O goes to the interactive terminal, and the logs capture runner initialization.

The guest closes its logs and then atomically publishes the version 1 result. It records the run ID, mode, scenario, result, requested tag, actual binary and baseline versions, guest OS, filesystem, target, toolchain and workspace. The host checks that it received a valid result for the requested run. Linux also checks that it matches the process exit status.

| Runner exit | Meaning |
| --- | --- |
| 0 | The guest completed successfully. |
| 1 | An automatic assertion failed. |
| 2 | Input, initialization, or runner failure, including invalid result metadata. |
| 3 | Timeout, interruption, or guest termination before result publication. |

Automatic mode defaults to a 300-second guest timeout. Manual mode waits for shell exit. Use `--timeout-seconds` or `-TimeoutSeconds` to change the guest limit, with zero for no limit. Closing a Windows desktop before the shell exits can interrupt the run. The host stops the container or Sandbox session it started, removes its temporary staging after stopping, and keeps the output directory. Asset preparation and Rust builds run before the guest deadline. The Windows host applies separate limits to the Sandbox management commands.

## Validation

See [validation evidence](validation.md) for native runs and remaining coverage. Filesystem conformance requires evidence on the named filesystem under the [testing strategy](../../docs/development/testing.md#platform-conformance).
