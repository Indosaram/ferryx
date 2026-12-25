<#
.SYNOPSIS
  Builds the FerryxMic driver for x64 and ARM64 and stages .sys/.inf/.cat.

.DESCRIPTION
  Needs Visual Studio 2022 with the C++ x64 and ARM64 toolsets and the Windows
  Driver Kit (WDK) installed. Output goes to drivers/windows/FerryxMic/out/<arch>/.
  The catalog is unsigned: release signing (attestation) happens in
  scripts/drivers/sign-windows-mic.ps1; a disposable test VM signs it itself.
  Each output directory gets a source-tree.txt with the git tree of the committed source it was
  built from; the signing script requires it. A build from uncommitted changes gets none.
  Copyright (c) Ferryx contributors. Licensed under MS-PL; see LICENSE-MS-PL.txt.
#>
[CmdletBinding()]
param(
  [string[]]$Platforms = @('x64', 'ARM64'),
  [string]$Configuration = 'Release'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = $PSScriptRoot

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path $vswhere)) { throw "vswhere.exe not found: install Visual Studio 2022 with the C++ workload" }
$msbuild = & $vswhere -latest -products * -requires Microsoft.Component.MSBuild -find 'MSBuild\**\Bin\amd64\MSBuild.exe' | Select-Object -First 1
if (-not $msbuild) { throw "MSBuild.exe not found by vswhere" }

$kitsRoot = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' -ErrorAction SilentlyContinue).KitsRoot10
if (-not $kitsRoot) { throw "Windows Kits 10 not installed (WDK required)" }
$inf2cat = Get-ChildItem (Join-Path $kitsRoot 'bin') -Recurse -Filter Inf2Cat.exe -ErrorAction SilentlyContinue |
  Where-Object { $_.FullName -match '\\x86\\' } | Sort-Object FullName -Descending | Select-Object -First 1
if (-not $inf2cat) { throw "Inf2Cat.exe not found under $kitsRoot (WDK required)" }

# The git tree of this directory, or '' when it has uncommitted changes or is not in a git checkout.
function Get-CommittedSourceTree {
  if (-not (Get-Command git -ErrorAction SilentlyContinue)) { return '' }
  $dirty = & git -C $root status --porcelain -- .
  if ($LASTEXITCODE -ne 0 -or $dirty) { return '' }
  $tree = & git -C $root rev-parse HEAD:./
  if ($LASTEXITCODE -ne 0) { return '' }
  $tree.Trim()
}

$sourceTree = Get-CommittedSourceTree
$catalogOs = @{ 'x64' = '10_VB_X64'; 'ARM64' = '10_VB_ARM64' }

foreach ($platform in $Platforms) {
  Write-Host "== FerryxMic $Configuration|$platform"
  & $msbuild (Join-Path $root 'FerryxMic.vcxproj') /nologo /m /t:Rebuild "/p:Configuration=$Configuration" "/p:Platform=$platform"
  if ($LASTEXITCODE -ne 0) { throw "msbuild failed for $platform (exit $LASTEXITCODE)" }

  $buildDir = Join-Path $root "build\$platform\$Configuration"
  $sys = Get-ChildItem $buildDir -Recurse -Filter ferryxmic.sys | Select-Object -First 1
  $inf = Get-ChildItem $buildDir -Recurse -Filter FerryxMic.inf | Select-Object -First 1
  if (-not $sys -or -not $inf) { throw "build output for $platform is missing ferryxmic.sys or FerryxMic.inf under $buildDir" }

  $out = Join-Path $root "out\$($platform.ToLowerInvariant())"
  if (Test-Path $out) { Remove-Item $out -Recurse -Force }
  New-Item -ItemType Directory -Path $out | Out-Null
  Copy-Item $sys.FullName, $inf.FullName -Destination $out

  & $inf2cat.FullName "/driver:$out" "/os:$($catalogOs[$platform])" /uselocaltime
  if ($LASTEXITCODE -ne 0) { throw "Inf2Cat failed for $platform (exit $LASTEXITCODE)" }

  foreach ($name in 'ferryxmic.sys', 'FerryxMic.inf', 'FerryxMic.cat') {
    $file = Join-Path $out $name
    if (-not (Test-Path $file)) { throw "missing $file" }
    $hash = (Get-FileHash $file -Algorithm SHA256).Hash.ToLowerInvariant()
    Write-Host ("  {0,-14} {1,9} bytes  sha256 {2}" -f $name, (Get-Item $file).Length, $hash)
  }
  # Compared again after the build, so a commit or edit made meanwhile leaves no record.
  if ($sourceTree -and (Get-CommittedSourceTree) -eq $sourceTree) {
    [System.IO.File]::WriteAllText((Join-Path $out 'source-tree.txt'), $sourceTree)
  } else {
    Write-Warning "$platform was not built from committed, unchanged source: the output cannot be release-signed"
  }
}
Write-Host "FERRYXMIC_BUILD_OK"
