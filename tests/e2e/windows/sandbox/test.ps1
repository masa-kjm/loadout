#Requires -Version 5.1

[CmdletBinding(DefaultParameterSetName = 'Binary')]
param(
    [Parameter(Mandatory)][ValidateSet('auto', 'manual')][string]$Mode,
    [Parameter(Mandatory, ParameterSetName = 'Build')][switch]$Build,
    [Parameter(Mandatory, ParameterSetName = 'Binary')][string]$Binary,
    [Parameter(Mandatory, ParameterSetName = 'Release')][ValidatePattern('^v[0-9]+\.[0-9]+\.[0-9]+$')][string]$Release,
    [ValidateSet('all', 'validate', 'plan', 'apply', 'apply-again', 'diff', 'dry-run',
        'blocked-unmanaged-target', 'blocked-unsafe-parent', 'imports', 'migration')][string]$Scenario = 'all',
    [ValidateSet('auto', 'current', 'schema7')][string]$Fixture = 'auto',
    [hashtable[]]$Import = @(),
    [string]$BaselineBinary,
    [string]$OutputRoot = (Join-Path $env:TEMP 'loadout-e2e-results'),
    [ValidateRange(0, 9999999)][int]$TimeoutSeconds
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'prepare.ps1')

$Mode = $Mode.ToLowerInvariant()
$Scenario = $Scenario.ToLowerInvariant()
$Fixture = $Fixture.ToLowerInvariant()
$temp = $null
$startAttempted = $false
$exitCode = 2

function Invoke-SandboxCommand([string[]]$Arguments, [int]$Limit) {
    $out = Join-Path $temp 'wsb.stdout'
    $err = Join-Path $temp 'wsb.stderr'
    $argLine = ($Arguments | ForEach-Object { '"' + $_ + '"' }) -join ' '
    $process = Start-Process -FilePath $wsb -ArgumentList $argLine -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    try {
        $elapsed = [Diagnostics.Stopwatch]::StartNew()
        while (!$process.WaitForExit(200)) {
            if ($elapsed.Elapsed.TotalMilliseconds -ge $Limit) {
                throw [TimeoutException]::new("Windows Sandbox command timed out: $($Arguments[0])")
            }
        }
        if ($process.ExitCode -ne 0) {
            $diagnostic = (Get-Content -LiteralPath $out, $err) -join ' '
            throw "Windows Sandbox $($Arguments[0]) failed (exit $($process.ExitCode)): $diagnostic"
        }
        Get-Content -Raw -LiteralPath $out
    } finally {
        if (!$process.HasExited) { $process.Kill() }
        $process.Dispose()
    }
}

function Get-RemainingTime([int]$CommandLimit) {
    if (!$TimeoutSeconds) { return $CommandLimit }
    $remaining = 1000 * $TimeoutSeconds - $timer.Elapsed.TotalMilliseconds
    if ($remaining -le 0) { throw [TimeoutException]::new('Guest timed out before publishing a result') }
    return [int][Math]::Min($remaining, $CommandLimit)
}

function Get-SandboxSession([int]$Limit) {
    $listing = Invoke-SandboxCommand @('list', '--raw') $Limit
    if (!$listing) { throw 'Empty Windows Sandbox session list' }
    $listing = $listing | ConvertFrom-Json
    if ($listing -is [pscustomobject] -and $listing.PSObject.Properties['Sandboxes']) {
        $listing = $listing.Sandboxes
    }
    foreach ($row in $listing) {
        if (!$row) { continue }
        $id = $row.PSObject.Properties['Id']
        if (!$id) { $id = $row.PSObject.Properties['SandboxId'] }
        if (!$id -or !$row.PSObject.Properties['Status']) { throw 'Invalid Windows Sandbox session list' }
        if ($id.Value -eq $runId) { $row }
    }
}

try {
    if ($Release -and $Release -cnotmatch '^v[0-9]+\.[0-9]+\.[0-9]+$') { throw 'Expected an exact vX.Y.Z tag' }

    if (!$PSBoundParameters.ContainsKey('TimeoutSeconds') -and $Mode -eq 'auto') { $TimeoutSeconds = 300 }
    if ($Mode -eq 'manual' -and $Scenario -ne 'all') { throw 'Scenarios require auto mode' }
    if ($BaselineBinary -and $Scenario -ne 'migration') { throw 'Baseline binaries are for migration' }
    if ($Scenario -eq 'migration' -and ($Mode -ne 'auto' -or $Fixture -eq 'current')) {
        throw 'Migration requires auto mode and schema7'
    }

    $runId = [guid]::NewGuid().ToString()
    $e2e = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
    $repo = [IO.Path]::GetFullPath((Join-Path $e2e '..\..'))
    $tempParent = (Get-OrdinaryPath $env:TEMP).FullName
    $temp = Join-Path $tempParent "loadout-e2e-$runId"
    $inputRoot = Join-Path $temp 'input'
    $target = switch ($env:PROCESSOR_ARCHITECTURE) {
        'AMD64' { 'x86_64-pc-windows-msvc' }
        'ARM64' { 'aarch64-pc-windows-msvc' }
        default { throw "Unsupported Windows architecture: $env:PROCESSOR_ARCHITECTURE" }
    }
    $machine = if ($target.StartsWith('x86_64')) { 0x8664 } else { 0xaa64 }
    $toolchain = ''

    $wsb = (Get-Command wsb.exe -CommandType Application | Select-Object -First 1).Source
    if (![Environment]::UserInteractive) { throw 'An interactive Windows desktop is required' }
    $outputParent = if (Test-Path -LiteralPath $OutputRoot) {
        (Get-OrdinaryPath $OutputRoot).FullName
    } else {
        $outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputRoot)
        $parent = Get-OrdinaryPath (Split-Path -Parent $outputPath)
        $OutputRoot = Join-Path $parent.FullName (Split-Path -Leaf $outputPath)
        $parent.FullName
    }
    Assert-ImportsDisjoint $Import @($tempParent, $outputParent)
    [void][IO.Directory]::CreateDirectory((Join-Path $inputRoot 'bin'))
    [void][IO.Directory]::CreateDirectory((Join-Path $inputRoot 'imports'))
    Copy-Imports $Import (Join-Path $inputRoot 'imports')
    Copy-OrdinaryEntry (Get-OrdinaryPath (Join-Path $repo 'tests\fixtures\config\valid')) (Join-Path $inputRoot 'fixture')
    Copy-Item -LiteralPath (Join-Path $e2e 'fixtures\schema7\workstation.yaml') -Destination (Join-Path $inputRoot 'schema7.yaml')
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'run-in-sandbox.ps1') -Destination $inputRoot
    $current = (Select-String -LiteralPath (Join-Path $repo 'Cargo.toml') -Pattern '^version = "([^"]+)"$').Matches[0].Groups[1].Value
    $executable = Join-Path $inputRoot 'bin\loadout.exe'
    switch ($PSCmdlet.ParameterSetName) {
        Binary {
            $entry = Get-OrdinaryPath $Binary
            if ($entry.PSIsContainer) { throw "Expected an executable: $Binary" }
            Copy-OrdinaryEntry $entry $executable
        }
        Release { Save-Release $Release $target $temp $executable }
        Build {
            $toolchain = (Select-String -LiteralPath (Join-Path $repo 'rust-toolchain.toml') -Pattern '^channel = "([0-9.]+)"$').Matches[0].Groups[1].Value
            $cargo = (Get-Command cargo.exe -CommandType Application | Select-Object -First 1).Source
            $oldTarget = $env:CARGO_TARGET_DIR
            $env:CARGO_TARGET_DIR = Join-Path $temp 'target'
            Push-Location -LiteralPath $repo
            try {
                $compiler = & rustc.exe --version
                if ($LASTEXITCODE -ne 0 -or $compiler -notmatch "^rustc $([regex]::Escape($toolchain)) ") {
                    throw "Select repository Rust $toolchain on PATH. Found: $compiler"
                }
                & $cargo build --release --locked --bin loadout --target $target
                if ($LASTEXITCODE -ne 0) { throw "Cargo failed (exit $LASTEXITCODE)" }
                Copy-OrdinaryEntry (Get-OrdinaryPath (Join-Path $env:CARGO_TARGET_DIR "$target\release\loadout.exe")) $executable
            } finally {
                Pop-Location
                $env:CARGO_TARGET_DIR = $oldTarget
            }
        }
    }
    Assert-PeExecutable $executable $machine
    if ($Scenario -eq 'migration') {
        $old = Join-Path $inputRoot 'bin\baseline.exe'
        if ($BaselineBinary) {
            $entry = Get-OrdinaryPath $BaselineBinary
            if ($entry.PSIsContainer) { throw "Expected an executable: $BaselineBinary" }
            Copy-OrdinaryEntry $entry $old
        } else {
            Save-Release 'v0.10.4' $target $temp $old
        }
        Assert-PeExecutable $old $machine
    }

    [void][IO.Directory]::CreateDirectory($OutputRoot)
    $output = Join-Path (Get-OrdinaryPath $OutputRoot).FullName "loadout-e2e-$runId"
    New-Item -ItemType Directory -Path $output | Out-Null
    Write-Host "Output: $output"
    $settings = @{
        run_id = $runId; mode = $Mode; scenario = $Scenario; fixture = $Fixture
        requested_tag = $Release; target = $target; toolchain = $toolchain; current = $current
    }
    $settings | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $inputRoot 'settings.json') -Encoding UTF8
    $wsbFile = Join-Path $temp 'loadout.wsb'
    New-SandboxConfiguration $inputRoot $output $wsbFile
    $xml = [xml](Get-Content -Raw -LiteralPath $wsbFile)
    $config = $xml.DocumentElement.OuterXml

    $timer = [Diagnostics.Stopwatch]::StartNew()
    $startAttempted = $true
    Invoke-SandboxCommand @('start', '--id', $runId, '--config', $config, '--raw') (Get-RemainingTime 90000) | Write-Host
    $launcher = Start-Process -FilePath $wsb -ArgumentList 'connect', '--id', $runId -PassThru
    $resultPath = Join-Path $output 'result.json'
    while (!(Test-Path -LiteralPath $resultPath)) {
        if ($launcher.HasExited -and $launcher.ExitCode -ne 0) {
            throw "Could not connect the Windows Sandbox desktop (exit $($launcher.ExitCode))"
        }
        $sessions = @(Get-SandboxSession (Get-RemainingTime 15000))
        if ($sessions.Count -eq 0 -or "$($sessions[0].Status)" -eq 'Stopped') {
            # Recheck after querying the session to allow publication just before exit.
            if (Test-Path -LiteralPath $resultPath) { break }
            $exitCode = 3
            throw 'Guest exited before publishing a result'
        }
        Start-Sleep -Milliseconds 500
    }
    $exitCode = Read-GuestResult $output $settings
} catch [TimeoutException] {
    [Console]::Error.WriteLine($_.Exception.Message)
    $exitCode = 3
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
} finally {
    $stopped = $true
    if ($startAttempted) {
        try {
            Invoke-SandboxCommand @('stop', '--id', $runId, '--raw') 15000 | Write-Host
        } catch {
            $stopError = $_.Exception.Message
            try {
                $remaining = @(Get-SandboxSession 15000)
                $stopped = $remaining.Count -eq 0 -or "$($remaining[0].Status)" -eq 'Stopped'
            } catch {
                $stopped = $false
            }
            if (!$stopped) {
                [Console]::Error.WriteLine($stopError)
                if ($exitCode -ne 3) { $exitCode = 2 }
            }
        }
    }
    if ($stopped -and $temp -and (Test-Path -LiteralPath $temp)) {
        Remove-Item -LiteralPath $temp -Recurse -Force
    } elseif (!$stopped) {
        [Console]::Error.WriteLine("Preserved staging at $temp")
    }
}
exit $exitCode
