# FSC installer for Windows PowerShell 5.1 and PowerShell 7+.
[CmdletBinding()]
param(
    [string]$Version = [Environment]::GetEnvironmentVariable('FSC_VERSION'),
    [string]$InstallDir = [Environment]::GetEnvironmentVariable('FSC_INSTALL'),
    [switch]$NoModifyPath
)

& {
    param([string]$RequestedVersion, [string]$RequestedDirectory, [bool]$SkipPath)
    Set-StrictMode -Version 2
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        throw 'Use install.sh on Linux or macOS.'
    }
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    if ([string]::IsNullOrWhiteSpace($RequestedVersion)) { $RequestedVersion = 'latest' }
    if ($RequestedVersion -ne 'latest') {
        if ($RequestedVersion -notmatch '^v?\d+\.\d+\.\d+([.-][A-Za-z0-9.-]+)?$') { throw 'Invalid version.' }
        $RequestedVersion = 'v' + $RequestedVersion.TrimStart('v')
    }
    if ([string]::IsNullOrWhiteSpace($RequestedDirectory)) {
        $RequestedDirectory = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'fsc'
    }
    try { $architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() }
    catch { $architecture = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE } }
    switch ($architecture.ToLowerInvariant()) {
        { $_ -in 'x64', 'amd64' } { $arch = 'x64'; break }
        'arm64' { $arch = 'arm64'; break }
        default { throw "Unsupported Windows architecture: $architecture. Expected x64 or arm64." }
    }
    $asset = "fsc-windows-$arch.zip"
    $base = 'https://github.com/soarbyte/fsc/releases'
    $base = if ($RequestedVersion -eq 'latest') { "$base/latest/download" } else { "$base/download/$RequestedVersion" }
    $temporary = Join-Path ([IO.Path]::GetTempPath()) ('fsc-install-' + [Guid]::NewGuid().ToString('N'))
    $null = New-Item -ItemType Directory -Path $temporary
    $stage = $null
    try {
        Write-Host "Downloading FSC for Windows/$arch..."
        $archive = Join-Path $temporary $asset
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$asset" -OutFile $archive
        $checksums = Join-Path $temporary 'SHA256SUMS'
        Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $checksums
        $checksumLines = @(Get-Content -LiteralPath $checksums | Where-Object { $_ -match ('^[a-f0-9]{64}  ' + [regex]::Escape($asset) + '$') })
        if ($checksumLines.Count -ne 1) { throw 'Missing or invalid release checksum.' }
        $expected = $checksumLines[0].Substring(0, 64)
        $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $expected) { throw 'Checksum mismatch; nothing was installed.' }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead($archive)
        try {
            $entries = @($zip.Entries | Where-Object { $_.FullName -eq 'fsc.exe' })
            if ($entries.Count -ne 1) { throw 'Release must contain one root-level fsc.exe.' }
            $candidate = Join-Path $temporary 'fsc.exe'
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], $candidate, $false)
        } finally { $zip.Dispose() }
        $installedVersion = & $candidate --version
        if ($LASTEXITCODE -ne 0 -or $installedVersion -notmatch '^fsc \d') { throw 'Downloaded binary cannot run on this system.' }
        $bin = Join-Path ([IO.Path]::GetFullPath($RequestedDirectory)) 'bin'
        $null = New-Item -ItemType Directory -Path $bin -Force
        $stage = Join-Path $bin ('.fsc-' + [Guid]::NewGuid().ToString('N') + '.exe')
        Copy-Item -LiteralPath $candidate -Destination $stage
        $destination = Join-Path $bin 'fsc.exe'
        try { Move-Item -LiteralPath $stage -Destination $destination -Force }
        catch { throw "Could not replace fsc.exe. Stop running FSC processes before upgrading. $($_.Exception.Message)" }
        $stage = $null
        if (-not $SkipPath -and [Environment]::GetEnvironmentVariable('FSC_NO_MODIFY_PATH') -ne '1') {
            $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
            $parts = @($userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
            if (-not ($parts | Where-Object { $_.TrimEnd('\') -ieq $bin.TrimEnd('\') })) {
                [Environment]::SetEnvironmentVariable('Path', (@($bin) + $parts -join ';'), 'User')
            }
            if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $bin.TrimEnd('\') })) {
                $env:Path = "$bin;$env:Path"
            }
        }
        Write-Host "$installedVersion installed at $destination"
        Write-Host 'Run fsc --help to get started. Open a new terminal if you installed from a child PowerShell process.'
    } finally {
        if ($stage -and (Test-Path -LiteralPath $stage)) { Remove-Item -LiteralPath $stage -Force }
        Remove-Item -LiteralPath $temporary -Recurse -Force -ErrorAction SilentlyContinue
    }
} -RequestedVersion $Version -RequestedDirectory $InstallDir -SkipPath ([bool]$NoModifyPath)
