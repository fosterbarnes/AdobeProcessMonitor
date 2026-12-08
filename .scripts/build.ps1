#requires -Version 7.0
param([switch]$Release)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\scriptHelper.ps1"
Set-Location -LiteralPath $repoRoot
$profile = if ($Release) { 'release' } else { 'dev' }
& cargo build --profile $profile
if ($LASTEXITCODE) { throw "cargo build failed (exit $LASTEXITCODE)" }
