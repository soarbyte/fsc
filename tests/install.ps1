param([Parameter(Mandatory = $true)][string]$Binary)
Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'
$binaryPath = (Resolve-Path -LiteralPath $Binary).Path
$temporary = Join-Path ([IO.Path]::GetTempPath()) ('fsc-installer-test-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $temporary
try {
    $arch = if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -eq 'Arm64') { 'arm64' } else { 'x64' }
    $asset = "fsc-windows-$arch.zip"
    Copy-Item -LiteralPath $binaryPath -Destination (Join-Path $temporary 'fsc.exe')
    Compress-Archive -LiteralPath (Join-Path $temporary 'fsc.exe') -DestinationPath (Join-Path $temporary $asset)
    $digest = (Get-FileHash -LiteralPath (Join-Path $temporary $asset) -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $temporary 'SHA256SUMS'), "$digest  $asset`n")
    function Invoke-WebRequest {
        param([switch]$UseBasicParsing, [string]$Uri, [string]$OutFile)
        Copy-Item -LiteralPath (Join-Path $temporary ($Uri.Split('/')[-1])) -Destination $OutFile
    }
    $installRoot = Join-Path $temporary "one's fsc with spaces"
    $installer = Join-Path $PSScriptRoot '../install.ps1'
    & $installer -Version 'v0.1.0' -InstallDir $installRoot -NoModifyPath
    $installed = Join-Path $installRoot 'bin/fsc.exe'
    $expectedBinaryHash = (Get-FileHash -LiteralPath $binaryPath).Hash
    if ((Get-FileHash -LiteralPath $installed).Hash -ne $expectedBinaryHash) { throw 'Installed binary differs.' }
    & $installed --version
    if ($LASTEXITCODE -ne 0) { throw 'Installed binary failed.' }
    [IO.File]::WriteAllText((Join-Path $temporary 'SHA256SUMS'), (('0' * 64) + "  $asset`n"))
    $rejected = $false
    try { & $installer -InstallDir $installRoot -NoModifyPath } catch { $rejected = $true }
    if (-not $rejected) { throw 'A corrupted checksum was accepted.' }
    if ((Get-FileHash -LiteralPath $installed).Hash -ne $expectedBinaryHash) { throw 'Failed update changed the existing binary.' }
    Write-Host 'PowerShell installer tests passed.'
} finally {
    Remove-Item -LiteralPath $temporary -Recurse -Force -ErrorAction SilentlyContinue
}
