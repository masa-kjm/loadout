#Requires -Version 5.1

function Assert-WindowsComponent([string]$Name) {
    if (!$Name -or $Name.Length -gt 255 -or $Name -match '[<>:"/\\|?*\x00-\x1f]|[. ]$' -or
        $Name -match '^(CON|PRN|AUX|NUL|COM[0-9\u00b9\u00b2\u00b3]|LPT[0-9\u00b9\u00b2\u00b3]|CONIN\$|CONOUT\$)( *\.| *$)') {
        throw "Invalid Windows path component: $Name"
    }
}

function Assert-Ordinary($Item) {
    if ($Item.PSProvider.Name -ne 'FileSystem' -or
        ($Item.Attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Device))) {
        throw "Reparse points and special entries are unsupported: $($Item.FullName)"
    }
}

function Get-OrdinaryPath([string]$Path) {
    $path = $Path.Replace('/', '\')
    if ($path -match '^(\\\\[?.]\\|[a-z]:[^\\]|[a-z]:$|\\[^\\])') {
        throw "Use an ordinary relative, drive-absolute, or UNC path: $Path"
    }
    foreach ($part in ($path -split '\\')) {
        if (!$part -or $part -eq '.' -or $part -match '^[a-z]:$') { continue }
        Assert-WindowsComponent $part
    }
    $fullPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($path)
    if (!$fullPath -or $fullPath -notmatch '^([a-z]:\\|\\\\[^\\]+\\[^\\]+)') {
        throw "Expected a filesystem path: $Path"
    }
    $root = [IO.Path]::GetPathRoot($fullPath)
    $item = Get-Item -LiteralPath $root -Force
    Assert-Ordinary $item
    foreach ($part in ($fullPath.Substring($root.Length) -split '\\')) {
        if (!$part) { continue }
        $item = Get-Item -LiteralPath ([IO.Path]::Combine($item.FullName, $part)) -Force
        Assert-Ordinary $item
    }
    return $item
}

function Copy-StagedEntry($Item, [string]$Destination) {
    $handle = [LoadoutStage]::Open($Item.FullName, $Item.PSIsContainer)
    try {
        if ($Item.PSIsContainer) {
            [void][IO.Directory]::CreateDirectory($Destination)
            foreach ($child in Get-ChildItem -LiteralPath $Item.FullName -Force) {
                Assert-ImportComponent $child.Name
                $target = [IO.Path]::Combine($Destination, $child.Name)
                if (Test-Path -LiteralPath $target) { throw "Staged entries alias one another: $target" }
                Copy-StagedEntry $child $target
            }
        } else {
            $source = [IO.FileStream]::new($handle, [IO.FileAccess]::Read)
            try {
                $target = [IO.File]::Open($Destination, [IO.FileMode]::CreateNew)
                try { $source.CopyTo($target) } finally { $target.Dispose() }
            } finally {
                $source.Dispose()
            }
        }
    } finally {
        $handle.Dispose()
    }
}

function Copy-OrdinaryEntry($Item, [string]$Destination) {
    if (!('LoadoutStage' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'Stage.cs') }
    $handles = [Collections.Generic.List[IDisposable]]::new()
    try {
        $full = $Item.FullName
        $root = [IO.Path]::GetPathRoot($full)
        $parent = $root
        if ($full -ne $root) {
            $handles.Add([LoadoutStage]::Open($parent, $true))
            $parts = $full.Substring($root.Length) -split '\\'
            for ($index = 0; $index -lt $parts.Count - 1; $index++) {
                $parent = [IO.Path]::Combine($parent, $parts[$index])
                $handles.Add([LoadoutStage]::Open($parent, $true))
            }
        }
        Copy-StagedEntry $Item $Destination
    } finally {
        foreach ($handle in $handles) { $handle.Dispose() }
    }
}

function Assert-ImportComponent([string]$Name) {
    Assert-WindowsComponent $Name
    if ($Name -match '~[0-9]+(\.|$)') { throw "Potential DOS short-name alias: $Name" }
}

function Get-ImportSource([hashtable]$Pair) {
    if ($Pair.Count -ne 2 -or $Pair.Source -isnot [string] -or !$Pair.Source -or
        $Pair.Destination -isnot [string] -or !$Pair.Destination) {
        throw 'Each import requires Source and Destination strings'
    }
    Get-OrdinaryPath $Pair.Source
}

function Get-DirectoryIdentity([string]$Path) {
    if (!('LoadoutStage' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'Stage.cs') }
    $handle = [LoadoutStage]::Open($Path, $true)
    try { [LoadoutStage]::Identity($handle) } finally { $handle.Dispose() }
}

function Assert-ImportsDisjoint($Imports, [string[]]$WritableParents) {
    if (!$Imports.Count) { return }
    $ancestors = [Collections.Generic.HashSet[string]]::new()
    foreach ($parent in $WritableParents) {
        for ($directory = [IO.DirectoryInfo]::new($parent); $directory; $directory = $directory.Parent) {
            [void]$ancestors.Add((Get-DirectoryIdentity $directory.FullName))
        }
    }
    foreach ($pair in $Imports) {
        $source = Get-ImportSource $pair
        if ($source.PSIsContainer -and $ancestors.Contains((Get-DirectoryIdentity $source.FullName))) {
            throw "Import contains the staging or output directory: $($source.FullName)"
        }
    }
}

function Copy-Imports($Imports, [string]$Root) {
    $destinations = [Collections.Generic.List[string]]::new()
    foreach ($pair in $Imports) {
        $source = Get-ImportSource $pair
        $parts = $pair.Destination -split '[\\/]'
        foreach ($part in $parts) { Assert-ImportComponent $part }
        $relative = $parts -join '\'
        foreach ($existing in $destinations) {
            if ($relative.Equals($existing, [StringComparison]::OrdinalIgnoreCase) -or
                $relative.StartsWith("$existing\", [StringComparison]::OrdinalIgnoreCase) -or
                $existing.StartsWith("$relative\", [StringComparison]::OrdinalIgnoreCase)) {
                throw "Overlapping import destination: $relative"
            }
        }
        $destinations.Add($relative)

        $parent = $Root
        for ($index = 0; $index -lt ($parts.Count - 1); $index++) {
            $part = $parts[$index]
            $next = [IO.Path]::Combine($parent, $part)
            if (Test-Path -LiteralPath $next) {
                $exact = @(Get-ChildItem -LiteralPath $parent -Directory -Force | Where-Object { $_.Name -ceq $part })
                if ($exact.Count -ne 1) { throw "Import parent aliases an existing name: $relative" }
            } else {
                [void][IO.Directory]::CreateDirectory($next)
            }
            $parent = $next
        }
        $destination = [IO.Path]::Combine($parent, $parts[-1])
        if (Test-Path -LiteralPath $destination) { throw "Import aliases an existing destination: $relative" }
        Copy-OrdinaryEntry $source $destination
    }
}

function Assert-PeExecutable([string]$Path, [int]$Machine) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Expected a PE executable: $Path" }
        [void]$reader.BaseStream.Seek(0x3c, [IO.SeekOrigin]::Begin)
        $offset = $reader.ReadUInt32()
        [void]$reader.BaseStream.Seek($offset, [IO.SeekOrigin]::Begin)
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne $Machine) {
            throw "Executable architecture does not match the Windows guest: $Path"
        }
    } finally {
        $reader.Dispose()
    }
}

function Save-Release([string]$Tag, [string]$Target, [string]$Root, [string]$Destination) {
    if ($Target -cne 'x86_64-pc-windows-msvc') { throw "No official Windows asset for $Target" }
    $stem = "loadout-$Tag-$Target"
    $asset = "$stem.zip"
    $archive = Join-Path $Root $asset
    $checksum = "$archive.sha256"
    $url = "https://github.com/masa-kjm/loadout/releases/download/$Tag/$asset"
    try {
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 180 -Uri $url -OutFile $archive
        Invoke-WebRequest -UseBasicParsing -TimeoutSec 180 -Uri "$url.sha256" -OutFile $checksum
    } catch {
        throw "Could not download $asset and its checksum from $url ($($_.Exception.Message))"
    }
    $fields = (Get-Content -Raw -LiteralPath $checksum).Trim() -split '\s+'
    if ($fields.Count -ne 2 -or $fields[1] -cne $asset -or
        (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $fields[0]) {
        throw "SHA-256 check failed for $asset"
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($archive)
    try {
        $matches = @($zip.Entries | Where-Object {
            $_.FullName.Replace('\', '/') -ceq "$stem/loadout.exe"
        })
        if ($matches.Count -ne 1) { throw "Archive must contain exactly one $stem/loadout.exe" }
        $source = $matches[0].Open()
        try {
            $file = [IO.File]::Open($Destination, [IO.FileMode]::CreateNew)
            try { $source.CopyTo($file) } finally { $file.Dispose() }
        } finally {
            $source.Dispose()
        }
    } finally {
        $zip.Dispose()
    }
}

function New-SandboxConfiguration([string]$InputRoot, [string]$OutputRoot, [string]$Path) {
    if ($InputRoot.Contains('%') -or $OutputRoot.Contains('%')) {
        throw 'Windows Sandbox expands environment variables in mapped paths. Use paths without percent signs.'
    }
    $xml = [xml]@'
<Configuration>
  <Networking>Disable</Networking>
  <ClipboardRedirection>Disable</ClipboardRedirection>
  <PrinterRedirection>Disable</PrinterRedirection>
  <AudioInput>Disable</AudioInput>
  <VideoInput>Disable</VideoInput>
  <MappedFolders>
    <MappedFolder><HostFolder/><SandboxFolder>C:\loadout-input</SandboxFolder><ReadOnly>true</ReadOnly></MappedFolder>
    <MappedFolder><HostFolder/><SandboxFolder>C:\loadout-output</SandboxFolder><ReadOnly>false</ReadOnly></MappedFolder>
  </MappedFolders>
  <LogonCommand><Command>powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\loadout-input\run-in-sandbox.ps1</Command></LogonCommand>
</Configuration>
'@
    $xml.SelectSingleNode('/Configuration/MappedFolders/MappedFolder[1]/HostFolder').InnerText = $InputRoot
    $xml.SelectSingleNode('/Configuration/MappedFolders/MappedFolder[2]/HostFolder').InnerText = $OutputRoot
    $xml.Save($Path)
}

function Read-GuestResult([string]$Output, [hashtable]$Expected) {
    if (!('LoadoutStage' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'Stage.cs') }
    $resultPath = Join-Path $Output 'result.json'
    $handle = [LoadoutStage]::Open($resultPath, $false)
    try {
        $stream = [IO.FileStream]::new($handle, [IO.FileAccess]::Read)
        try {
            if ($stream.Length -gt 65536) { throw 'Invalid result file length' }
            $reader = [IO.StreamReader]::new($stream, [Text.UTF8Encoding]::new($false, $true))
            try { $resultJson = $reader.ReadToEnd().Trim() } finally { $reader.Dispose() }
        } finally {
            $stream.Dispose()
        }
    } finally {
        $handle.Dispose()
    }
    if (!$resultJson.StartsWith('{')) { throw 'Expected a result object' }
    $result = $resultJson | ConvertFrom-Json
    foreach ($field in 'run_id', 'mode', 'scenario', 'requested_tag', 'target', 'toolchain', 'workspace',
        'guest_os', 'filesystem', 'result', 'binary_version', 'baseline_version') {
        if (!$result.PSObject.Properties[$field] -or $result.$field -isnot [string]) {
            throw "Invalid result field: $field"
        }
    }
    foreach ($log in 'stdout.log', 'stderr.log') {
        $logEntry = Get-OrdinaryPath (Join-Path $Output $log)
        if ($logEntry.PSIsContainer) { throw "Invalid log file: $log" }
    }
    $codes = @{ success = 0; assertion_failed = 1; initialization_failed = 2 }
    if ($result.format_version -isnot [int] -or $result.format_version -ne 1 -or
        $result.run_id -cne $Expected.run_id -or $result.mode -cne $Expected.mode -or $result.scenario -cne $Expected.scenario -or
        $result.requested_tag -cne $Expected.requested_tag -or $result.target -cne $Expected.target -or
        $result.toolchain -cne $Expected.toolchain -or (Split-Path -Leaf $result.workspace) -cne "loadout-e2e-$($Expected.run_id)" -or
        !$result.guest_os -or !$result.filesystem -or $result.result -cnotin $codes.Keys) {
        throw 'Malformed or inconsistent guest result'
    }
    if ($result.result -cne 'initialization_failed') {
        $expectedBaseline = if ($Expected.scenario -eq 'migration') { 'loadout 0.10.4' } else { '' }
        if ($result.binary_version -cnotmatch '^loadout [0-9]+\.[0-9]+\.[0-9]+$' -or
            ($Expected.requested_tag -and $result.binary_version -cne "loadout $($Expected.requested_tag.Substring(1))") -or
            $result.baseline_version -cne $expectedBaseline) {
            throw 'Inconsistent binary version in guest result'
        }
    }
    return $codes[$result.result]
}
