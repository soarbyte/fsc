param([Parameter(Mandatory = $true)][string]$Binary)
Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'
$binaryPath = (Resolve-Path -LiteralPath $Binary).Path
$fixtureDirectory = Join-Path ([IO.Path]::GetTempPath()) ('fsc-installer-test-' + [Guid]::NewGuid().ToString('N'))
$originalUserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$originalSessionPath = $env:Path
$originalSkipPath = [Environment]::GetEnvironmentVariable('FSC_NO_MODIFY_PATH')
$null = New-Item -ItemType Directory -Path $fixtureDirectory
try {
    $arch = if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -eq 'Arm64') { 'arm64' } else { 'x64' }
    $asset = "fsc-windows-$arch.zip"
    Copy-Item -LiteralPath $binaryPath -Destination (Join-Path $fixtureDirectory 'fsc.exe')
    Compress-Archive -LiteralPath (Join-Path $fixtureDirectory 'fsc.exe') -DestinationPath (Join-Path $fixtureDirectory $asset)
    $digest = (Get-FileHash -LiteralPath (Join-Path $fixtureDirectory $asset) -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $fixtureDirectory 'SHA256SUMS'), "$digest  $asset`n")
    function Invoke-WebRequest {
        param([switch]$UseBasicParsing, [string]$Uri, [string]$OutFile)
        Copy-Item -LiteralPath (Join-Path $fixtureDirectory ($Uri.Split('/')[-1])) -Destination $OutFile
    }
    $installRoot = Join-Path $fixtureDirectory "one's fsc with spaces"
    $installer = Join-Path $PSScriptRoot '../install.ps1'
    & $installer -Version 'v0.1.0' -InstallDir $installRoot -NoModifyPath
    $installed = Join-Path $installRoot 'bin/fsc.exe'
    $expectedBinaryHash = (Get-FileHash -LiteralPath $binaryPath).Hash
    if ((Get-FileHash -LiteralPath $installed).Hash -ne $expectedBinaryHash) { throw 'Installed binary differs.' }
    & $installed --version
    if ($LASTEXITCODE -ne 0) { throw 'Installed binary failed.' }
    $env:FSC_NO_MODIFY_PATH = $null
    $expectedBin = Join-Path ([IO.Path]::GetFullPath($installRoot)) 'bin'
    for ($iteration = 0; $iteration -lt 2; $iteration++) {
        & $installer -InstallDir $installRoot
        $userEntries = @([Environment]::GetEnvironmentVariable('Path', 'User') -split ';' | Where-Object { $_ -ieq $expectedBin })
        if ($userEntries.Count -ne 1) { throw 'User PATH was not updated exactly once.' }
        if (-not (($env:Path -split ';') -contains $expectedBin)) { throw 'Current session PATH was not updated.' }
    }
    [IO.File]::WriteAllText((Join-Path $fixtureDirectory 'SHA256SUMS'), (('0' * 64) + "  $asset`n"))
    $rejected = $false
    try { & $installer -InstallDir $installRoot -NoModifyPath } catch { $rejected = $true }
    if (-not $rejected) { throw 'A corrupted checksum was accepted.' }
    if ((Get-FileHash -LiteralPath $installed).Hash -ne $expectedBinaryHash) { throw 'Failed update changed the existing binary.' }
    Write-Host 'PowerShell installer tests passed.'
} finally {
    [Environment]::SetEnvironmentVariable('Path', $originalUserPath, 'User')
    $env:Path = $originalSessionPath
    $env:FSC_NO_MODIFY_PATH = $originalSkipPath
    Remove-Item -LiteralPath $fixtureDirectory -Recurse -Force -ErrorAction SilentlyContinue
}
