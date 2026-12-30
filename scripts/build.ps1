#requires -Version 7.0
param([switch]$Release, [Alias('h')][switch]$Help)
if ($Help) { Write-Host 'build.ps1 [-Release]: debug build in target/debug/, or a release build in target/release/.'; return }
. "$PSScriptRoot/helpers/scriptHelper.ps1"
trap { closeOut $_; break }
$cargoProfile = $Release ? 'release' : 'dev'
runNativeCommand cargo @('build', '--profile', $cargoProfile) 'Build'
closeOut
