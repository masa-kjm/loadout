#Requires -Version 5.1

param(
    [string]$Stage = 'C:\loadout-input',
    [string]$Output = 'C:\loadout-output'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$settings = Get-Content -Raw -LiteralPath (Join-Path $stage 'settings.json') | ConvertFrom-Json
$work = Join-Path $env:TEMP "loadout-e2e-$($settings.run_id)"
$result = [ordered]@{
    format_version = 1; run_id = $settings.run_id; mode = $settings.mode; scenario = $settings.scenario
    requested_tag = $settings.requested_tag; binary_version = ''; baseline_version = ''
    guest_os = [Environment]::OSVersion.VersionString; filesystem = 'unknown'; target = $settings.target
    toolchain = $settings.toolchain; workspace = $work; result = 'initialization_failed'
}
$utf8 = [Text.UTF8Encoding]::new($false)
$stdout = [IO.StreamWriter]::new((Join-Path $output 'stdout.log'), $false, $utf8)
$stderr = [IO.StreamWriter]::new((Join-Path $output 'stderr.log'), $false, $utf8)
$stdout.AutoFlush = $true
$stderr.AutoFlush = $true

function Assert-That([bool]$Condition, [string]$Message) {
    if (!$Condition) { throw $Message }
}

function Write-RunnerOutput([string]$Text) {
    $stdout.WriteLine($Text)
    Write-Host $Text
}

function Invoke-Loadout([int]$Expected, [string]$Exe, [string[]]$Arguments) {
    # The runner supplies fixed arguments and absolute fixture paths without quote characters.
    $argLine = ($Arguments | ForEach-Object { '"' + $_ + '"' }) -join ' '
    $stderr.WriteLine("Command: $Exe $argLine")
    $out = Join-Path $work 'command.out'
    $err = Join-Path $work 'command.err'
    $process = Start-Process -FilePath $Exe -ArgumentList $argLine -NoNewWindow -Wait -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $text = [IO.File]::ReadAllText($out, $utf8)
    $stdout.Write($text)
    $stderr.Write([IO.File]::ReadAllText($err, $utf8))
    Assert-That ($process.ExitCode -eq $Expected) "Expected exit $Expected, got $($process.ExitCode)"
    return $text
}

function Set-GuestPaths([string]$Root) {
    $env:USERPROFILE = Join-Path $root 'home'
    $env:APPDATA = Join-Path $root 'runtime'
    $env:LOCALAPPDATA = Join-Path $root 'state'
    foreach ($dir in $env:USERPROFILE, $env:APPDATA, $env:LOCALAPPDATA) {
        [void][IO.Directory]::CreateDirectory($dir)
    }
    $env:HOME = $env:USERPROFILE
}

function New-Case([string]$Name) {
    $root = Join-Path $work "case-$Name"
    Set-GuestPaths $root
    Copy-Item -LiteralPath (Join-Path $work 'fixture') -Destination (Join-Path $root 'config') -Recurse
    $script:configRoot = Join-Path $root 'config'
    $script:config = Join-Path $configRoot 'config.yaml'
    $script:profileFile = Join-Path $configRoot 'profiles\workstation.yaml'
    $script:targetPath = Join-Path $env:USERPROFILE '.gitconfig'
    $script:sourcePath = Join-Path $configRoot 'stores\dotfiles\gitconfig'
    $script:stateFile = Join-Path $env:LOCALAPPDATA 'loadout\state.json'
    $env:LOADOUT_E2E_CONFIG = $config
}

function Get-TreeEntries($Item, [string]$Relative) {
    if ($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        [ordered]@{ path = $Relative; kind = 'reparse'; type = $Item.LinkType; target = @($Item.Target) }
    } elseif ($Item.PSIsContainer) {
        [ordered]@{ path = $Relative; kind = 'directory' }
        foreach ($child in Get-ChildItem -LiteralPath $Item.FullName -Force) {
            Get-TreeEntries $child "$Relative/$($child.Name)"
        }
    } else {
        [ordered]@{ path = $Relative; kind = 'file'; sha256 = (Get-FileHash -LiteralPath $Item.FullName).Hash }
    }
}

function Get-Snapshot([string[]]$Paths) {
    $rows = foreach ($path in $Paths) {
        Get-TreeEntries (Get-Item -LiteralPath $path -Force) (Split-Path -Leaf $path)
    }
    ConvertTo-Json -InputObject @($rows | Sort-Object { $_.path }) -Depth 6 -Compress
}

function Get-CaseSnapshot {
    Get-Snapshot @($env:USERPROFILE, $env:APPDATA, $env:LOCALAPPDATA, $configRoot)
}

function Assert-Unchanged([string]$Before) {
    Assert-That ((Get-CaseSnapshot) -ceq $Before) 'Unexpected filesystem or state mutation'
}

function Assert-Plan($Plan, [string]$Action) {
    Assert-That ($Plan.format_version -eq $script:report -and $Plan.executable -and
        @($Plan.diagnostics).Count -eq 0 -and @($Plan.actions).Count -eq 1 -and
        $Plan.actions[0].kind -ceq $Action) "Expected executable $Action plan"
}

function Invoke-Plan([int]$Expected = 0) {
    Invoke-Loadout $Expected $binary @('plan', '--config', $config, '--format', 'json') | ConvertFrom-Json
}

function Invoke-Apply {
    [void](Invoke-Loadout 0 $binary @('apply', '--config', $config, '--yes'))
}

function Assert-Known {
    $link = Get-Item -LiteralPath $targetPath -Force
    Assert-That ($link.LinkType -ceq 'SymbolicLink' -and @($link.Target).Count -eq 1 -and
        @($link.Target)[0] -ieq $sourcePath) "Expected a file symlink to the fixture source; kind=$($link.LinkType), target=$(@($link.Target) -join '|'), source=$sourcePath"
    $known = Invoke-Loadout 0 $binary @('resource', 'list', '--known', '--format', 'json') | ConvertFrom-Json
    Assert-That ($known.format_version -eq $script:report -and $known.view -ceq 'known' -and
        @($known.resources).Count -eq 1) 'Expected a single Known resource'
    $resource = $known.resources[0]
    Assert-That ($resource.resource_id -ceq 'workstation/git-config' -and $resource.kind -ceq 'file_link' -and
        $resource.target_path.display -ieq $targetPath -and $resource.source_path.display -ieq $sourcePath -and
        $resource.link_target.display -ieq $sourcePath) 'Incorrect Known ownership'
    $state = Get-Content -Raw -LiteralPath $stateFile | ConvertFrom-Json
    Assert-That ($null -eq $state.active_operation) 'Expected a closed operation'
}

function Get-KnownFileLink($State) {
    $resources = @($State.resources.PSObject.Properties)
    Assert-That ($resources.Count -eq 1 -and $resources[0].Name -ceq 'workstation/git-config') 'Expected one Known file link'
    $known = $resources[0].Value
    [ordered]@{
        definition_hash = $known.definition_hash
        kind = $known.effect.kind
        source_path = $known.effect.source_path
        target_path = $known.effect.target_path
        link_target = $known.effect.link_target
    } | ConvertTo-Json -Compress
}

function New-FileSymlink([string]$Path, [string]$Target) {
    Add-Type -Name Symlink -Namespace LoadoutE2e -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
[return: MarshalAs(UnmanagedType.U1)]
public static extern bool CreateSymbolicLink(string path, string target, int flags);
'@
    # Windows PowerShell 5.1's New-Item omits the Developer Mode flag.
    if (![LoadoutE2e.Symlink]::CreateSymbolicLink($Path, $Target, 2)) {
        $nativeError = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
        throw [ComponentModel.Win32Exception]::new($nativeError)
    }
}

function Set-UnsafeTarget {
    $text = [IO.File]::ReadAllText($profileFile).Replace('~/.gitconfig', '~/parent/target')
    [IO.File]::WriteAllText($profileFile, $text, $utf8)
}

function Invoke-Case([string]$Name) {
    Write-RunnerOutput "`n== $Name =="
    New-Case $Name
    switch -Wildcard ($Name) {
        'validate' {
            [IO.File]::WriteAllText((Join-Path $env:USERPROFILE 'parent'), 'occupied')
            Set-UnsafeTarget
            $before = Get-CaseSnapshot
            [void](Invoke-Loadout 0 $binary @('validate', '--config', $config))
            Assert-Unchanged $before
        }
        'plan' {
            $before = Get-CaseSnapshot
            Assert-Plan (Invoke-Plan) 'create_link'
            Assert-Unchanged $before
        }
        'apply' { Invoke-Apply; Assert-Known }
        'apply-again' {
            Invoke-Apply
            $before = Get-CaseSnapshot
            Assert-Plan (Invoke-Plan) 'noop'
            Invoke-Apply
            Assert-Known
            Assert-Unchanged $before
        }
        'diff-*' {
            Invoke-Apply
            $expected = $Name.Substring(5)
            if ($expected -ne 'expected_link') {
                [IO.File]::Delete($targetPath)
                if ($expected -eq 'other_link') {
                    [IO.File]::WriteAllText("$sourcePath.wrong", 'different')
                    New-FileSymlink $targetPath "$sourcePath.wrong"
                } elseif ($expected -eq 'other_entry') {
                    [IO.File]::WriteAllText($targetPath, 'different')
                }
            }
            $before = Get-CaseSnapshot
            $diff = Invoke-Loadout 0 $binary @('diff', '--format', 'json') | ConvertFrom-Json
            Assert-That ($diff.format_version -eq $script:report -and @($diff.resources).Count -eq 1 -and
                @($diff.resources[0].observations).Count -eq 1 -and
                $diff.resources[0].observations[0].comparison -ceq 'known_to_actual' -and
                $diff.resources[0].observations[0].result.status -ceq $expected) "Expected diff observation $expected"
            Assert-Unchanged $before
        }
        'dry-run' {
            $before = Get-CaseSnapshot
            $text = Invoke-Loadout 0 $binary @('apply', '--config', $config, '--dry-run')
            Assert-That ($text -cmatch '(?m)^create_link workstation/git-config:') 'Expected a dry-run create action'
            Assert-Unchanged $before
        }
        'blocked-*' {
            if ($Name -eq 'blocked-unmanaged-target') {
                [IO.File]::WriteAllText($targetPath, 'unmanaged')
                $expected = 'other_entry'
            } else {
                $outside = [IO.Directory]::CreateDirectory((Join-Path $work 'outside')).FullName
                New-Item -ItemType Junction -Path (Join-Path $env:USERPROFILE 'parent') -Target $outside | Out-Null
                Set-UnsafeTarget
                $expected = 'unsafe_path'
            }
            $before = Get-CaseSnapshot
            $plan = Invoke-Plan 2
            $diagnostics = @($plan.diagnostics | Where-Object {
                $_.kind -ceq 'unexpected_target' -and $_.observation.status -ceq $expected
            })
            Assert-That ($plan.format_version -eq $script:report -and !$plan.executable -and
                $diagnostics.Count -eq 1) "Expected plan rejection: $expected"
            Assert-Unchanged $before
            if ($expected -eq 'unsafe_path') {
                Assert-That (@(Get-ChildItem -LiteralPath $outside -Force).Count -eq 0) 'Unsafe parent was followed'
            }
        }
        'imports' {
            $staged = Join-Path $stage 'imports'
            Assert-That (@(Get-ChildItem -LiteralPath $env:LOADOUT_E2E_IMPORTS -Force).Count -gt 0) 'Import scenario requires an import'
            $before = Get-Snapshot @($staged)
            Assert-That ((Get-Snapshot @($env:LOADOUT_E2E_IMPORTS)) -ceq $before) 'Incorrect import copy'
            $edited = Join-Path $work 'edited-imports'
            [IO.Directory]::Move($env:LOADOUT_E2E_IMPORTS, $edited)
            $marker = ".loadout-edit-$([guid]::NewGuid())"
            [IO.File]::WriteAllText((Join-Path $edited $marker), 'edited inside guest')
            Assert-That ((Get-Snapshot @($staged)) -ceq $before) 'Staged imports changed'
        }
        'migration' {
            [void](Invoke-Loadout 0 $baseline @('apply', '--config', $config, '--yes'))
            $old = Get-Content -Raw -LiteralPath $stateFile | ConvertFrom-Json
            Assert-That ($old.schema_version -eq 7 -and $null -eq $old.active_operation) 'Expected schema 7 Known'
            $paths = @($env:USERPROFILE, (Join-Path $configRoot 'stores'))
            $before = Get-Snapshot $paths
            [void](Invoke-Loadout 0 $binary @('migrate', '--config', $config, '--to-schema', '10', '--yes'))
            $new = Get-Content -Raw -LiteralPath $stateFile | ConvertFrom-Json
            Assert-That ($new.schema_version -eq 10 -and $null -eq $new.active_operation -and
                (Get-Content -Raw -LiteralPath $profileFile) -match '(?m)^schema_version: 10\r?$') 'Migration did not update both schemas'
            Assert-That ((Get-KnownFileLink $new) -ceq (Get-KnownFileLink $old)) 'Migration changed Known ownership'
            $script:report = 4
            Assert-Known
            Assert-Plan (Invoke-Plan) 'noop'
            Assert-That ((Get-Snapshot $paths) -ceq $before) 'Migration changed the target or store'
        }
    }
}

try {
    Copy-Item -LiteralPath $stage -Destination $work -Recurse
    Set-Location -LiteralPath $work
    $result.filesystem = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($work)).DriveFormat
    $env:TEMP = [IO.Directory]::CreateDirectory((Join-Path $work 'scratch')).FullName
    $env:TMP = $env:TEMP
    $env:PATH = "$(Join-Path $work 'bin');$env:PATH"
    $env:LOADOUT_E2E_ROOT = $work
    $env:LOADOUT_E2E_IMPORTS = Join-Path $work 'imports'
    $binary = Join-Path $work 'bin\loadout.exe'
    $baseline = Join-Path $work 'bin\baseline.exe'
    Set-GuestPaths (Join-Path $work 'setup')
    $result.binary_version = (Invoke-Loadout 0 $binary @('--version')).Trim()
    $parsed = [regex]::Match($result.binary_version, '^loadout ([0-9]+\.[0-9]+\.[0-9]+)$')
    Assert-That $parsed.Success "Unexpected version output: $($result.binary_version)"
    $version = $parsed.Groups[1].Value
    Assert-That (!$settings.requested_tag -or "v$version" -ceq $settings.requested_tag) "Requested $($settings.requested_tag), got $version"
    $fixture = $settings.fixture
    if ($fixture -eq 'auto') {
        $fixture = if ($version -eq '0.10.4' -or $settings.scenario -eq 'migration') { 'schema7' } else { 'current' }
    }
    if ($settings.scenario -eq 'migration') {
        Assert-That ($version -ceq $settings.current -and $fixture -eq 'schema7') 'Migration requires the current executable and schema7'
        $result.baseline_version = (Invoke-Loadout 0 $baseline @('--version')).Trim()
        Assert-That ($result.baseline_version -ceq 'loadout 0.10.4') "Unsupported baseline: $($result.baseline_version)"
    } elseif ($settings.mode -eq 'auto' -and $settings.scenario -ne 'imports') {
        Assert-That (($fixture -eq 'current' -and $version -ceq $settings.current) -or
            ($fixture -eq 'schema7' -and $version -ceq '0.10.4')) "Unsupported scenario fixture/version: $($settings.scenario)/$fixture/$version"
    }
    $script:report = 4
    if ($fixture -eq 'schema7') {
        Copy-Item -LiteralPath (Join-Path $work 'schema7.yaml') -Destination (Join-Path $work 'fixture\profiles\workstation.yaml') -Force
        $script:report = 1
    }
    if ($settings.mode -eq 'manual') {
        New-Case 'manual'
        Write-RunnerOutput "$($result.binary_version)`nWorkspace: $work`nConfiguration: $config`nHome: $env:USERPROFILE"
        Write-RunnerOutput "Runtime: $env:APPDATA`nState: $env:LOCALAPPDATA`nStore: $(Split-Path -Parent $sourcePath)`nImports: $env:LOADOUT_E2E_IMPORTS"
        $manualScript = Join-Path $work 'manual-session.ps1'
        $manualText = @"
Set-Location -LiteralPath '$work'
Write-Host '$($result.binary_version)'
Write-Host 'Workspace: $work'
Write-Host 'Configuration: $config'
Write-Host 'Home: $env:USERPROFILE'
Write-Host 'Runtime: $env:APPDATA'
Write-Host 'State: $env:LOCALAPPDATA'
Write-Host 'Store: $(Split-Path -Parent $sourcePath)'
Write-Host 'Imports: $env:LOADOUT_E2E_IMPORTS'
"@
        [IO.File]::WriteAllText($manualScript, $manualText, $utf8)
        $manual = Start-Process -FilePath powershell.exe -ArgumentList "-NoLogo -NoProfile -NoExit -File `"$manualScript`"" -PassThru -Wait
        Assert-That ($manual.ExitCode -eq 0) "Manual PowerShell exited with $($manual.ExitCode)"
    } else {
        $result.result = 'assertion_failed'
        $diffCases = @('diff-expected_link', 'diff-missing', 'diff-other_link', 'diff-other_entry')
        switch ($settings.scenario) {
            'all' {
                foreach ($case in (@('validate', 'plan', 'apply', 'apply-again') + $diffCases +
                    @('dry-run', 'blocked-unmanaged-target', 'blocked-unsafe-parent'))) {
                    Invoke-Case $case
                }
                if (@(Get-ChildItem -LiteralPath $env:LOADOUT_E2E_IMPORTS -Force).Count -gt 0) { Invoke-Case 'imports' }
            }
            'diff' { foreach ($case in $diffCases) { Invoke-Case $case } }
            default { Invoke-Case $settings.scenario }
        }
    }
    $result.result = 'success'
} catch {
    $stderr.WriteLine($_.ToString())
    Write-Host $_.ToString()
} finally {
    $stdout.Dispose()
    $stderr.Dispose()
    $temporary = Join-Path $output 'result.tmp'
    [IO.File]::WriteAllText($temporary, ($result | ConvertTo-Json -Compress), $utf8)
    [IO.File]::Move($temporary, (Join-Path $output 'result.json'))
}
