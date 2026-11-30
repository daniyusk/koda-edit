param(
    [string]$Version = "0.1.0",
    [string]$Target = "x86_64-pc-windows-msvc",
    [string]$DistDir = "$PSScriptRoot\..\..\target\dist",
    [string]$OutDir = "$PSScriptRoot\..\..\target\packages"
)

$ErrorActionPreference = "Stop"
$RootDir = Resolve-Path "$PSScriptRoot\..\.."
$ExtensionsDir = Join-Path $RootDir "extensions"

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$StageDir = Join-Path ([System.IO.Path]::GetTempPath()) "koda-portable-$PID"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

Copy-Item (Join-Path $DistDir "koda.exe") $StageDir
Copy-Item (Join-Path $DistDir "koda-tui.exe") $StageDir
Copy-Item -Recurse $ExtensionsDir (Join-Path $StageDir "extensions")

$ZipPath = Join-Path $OutDir "koda-$Version-$Target-portable.zip"
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal

# Símbolos PDB separados para simbolização offline de crash reports
$SymStage = Join-Path ([System.IO.Path]::GetTempPath()) "koda-symbols-$PID"
if (Test-Path $SymStage) { Remove-Item -Recurse -Force $SymStage }
New-Item -ItemType Directory -Force -Path $SymStage | Out-Null
foreach ($pdb in @("koda.pdb", "koda_tui.pdb")) {
    $pdbPath = Join-Path $DistDir $pdb
    if (Test-Path $pdbPath) { Copy-Item $pdbPath $SymStage }
}
$SymZip = Join-Path $OutDir "koda-$Version-$Target-symbols.zip"
if (Test-Path $SymZip) { Remove-Item -Force $SymZip }
if ((Get-ChildItem $SymStage).Count -gt 0) {
    Compress-Archive -Path (Join-Path $SymStage "*") -DestinationPath $SymZip -CompressionLevel Optimal
}

Remove-Item -Recurse -Force $StageDir
Remove-Item -Recurse -Force $SymStage
Write-Host "Built portable zip: $ZipPath"
