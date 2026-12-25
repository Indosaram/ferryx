<#
.SYNOPSIS
  Failure-path checks for sign-windows-mic.ps1: every run here must stop with a non-zero exit and
  the expected message before anything is signed or submitted.

.DESCRIPTION
  Needs no certificate, WDK or Partner Center access, so it runs on any Windows machine or CI
  runner. Fake driver outputs are written to a temporary directory (minimal PE headers with the
  right machine type) and passed with -DriverOut. The script refuses to run on CI before anything
  else, so every child except the CI case runs with the CI variables removed from its environment.

  The non-EV case creates a throwaway code-signing certificate and trusts it in LocalMachine\Root
  for the duration of the case. That only happens on a GitHub Actions runner (an ephemeral VM);
  elsewhere the case is reported as SKIP.
#>
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$script = Join-Path $PSScriptRoot 'sign-windows-mic.ps1'
$shell = (Get-Process -Id $PID).Path
$root = Join-Path ([System.IO.Path]::GetTempPath()) ("ferryxmic-sign-test-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root | Out-Null
$failures = 0
$headTree = (& git -C $PSScriptRoot rev-parse HEAD:drivers/windows/FerryxMic).Trim()
$staleTree = '1' * 40
$onEphemeralRunner = $env:GITHUB_ACTIONS -eq 'true'
$clearedVariables = 'CI', 'GITHUB_ACTIONS', 'FERRYX_EV_CERT_THUMBPRINT', 'FERRYX_PC_TENANT_ID', 'FERRYX_PC_CLIENT_ID', 'FERRYX_PC_CLIENT_SECRET'

function New-FakePe([string]$path, [uint16]$machine) {
  $bytes = New-Object byte[] 256
  $bytes[0] = 0x4D; $bytes[1] = 0x5A
  [BitConverter]::GetBytes([int32]0x80).CopyTo($bytes, 0x3C)
  [BitConverter]::GetBytes([uint32]0x00004550).CopyTo($bytes, 0x80)
  [BitConverter]::GetBytes($machine).CopyTo($bytes, 0x84)
  [System.IO.File]::WriteAllBytes($path, $bytes)
}

function New-FakeDriverOut([string]$dir, [hashtable]$machines, [string]$tree = $headTree) {
  foreach ($arch in 'x64', 'arm64') {
    $out = Join-Path $dir $arch
    New-Item -ItemType Directory -Path $out -Force | Out-Null
    New-FakePe (Join-Path $out 'ferryxmic.sys') $machines[$arch]
    Set-Content -LiteralPath (Join-Path $out 'FerryxMic.inf') -Value '; unsigned test inf'
    Set-Content -LiteralPath (Join-Path $out 'FerryxMic.cat') -Value 'unsigned test catalog'
    Set-Content -LiteralPath (Join-Path $out 'source-tree.txt') -Value $tree
  }
  $dir
}

function Find-SignTool {
  $kitsRoot = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots').KitsRoot10
  $tool = Get-ChildItem (Join-Path $kitsRoot 'bin') -Recurse -Filter signtool.exe |
    Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName -Descending | Select-Object -First 1
  if (-not $tool) { throw "signtool.exe not found under $kitsRoot" }
  $tool.FullName
}

# A self-signed code-signing certificate without the EV policy, trusted as a root for the case.
function New-TrustedNonEvCert {
  $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=Ferryx non-EV test signer' `
    -CertStoreLocation 'Cert:\CurrentUser\My' -KeyAlgorithm RSA -KeyLength 2048 -NotAfter (Get-Date).AddDays(1)
  $root = New-Object System.Security.Cryptography.X509Certificates.X509Store('Root', 'LocalMachine')
  $root.Open('ReadWrite')
  try { $root.Add([System.Security.Cryptography.X509Certificates.X509Certificate2]::new($cert.RawData)) } finally { $root.Close() }
  $cert
}

function Remove-TestCert([string]$thumbprint) {
  foreach ($location in @(@('My', 'CurrentUser'), @('Root', 'LocalMachine'))) {
    $store = New-Object System.Security.Cryptography.X509Certificates.X509Store($location[0], $location[1])
    $store.Open('ReadWrite')
    try {
      foreach ($found in @($store.Certificates.Find('FindByThumbprint', $thumbprint, $false))) { $store.Remove($found) }
    } finally { $store.Close() }
  }
}

function Invoke-Case([string]$name, [string[]]$arguments, [string]$expected, [hashtable]$environment = @{}) {
  $saved = @{}
  foreach ($key in $clearedVariables) {
    $saved[$key] = [Environment]::GetEnvironmentVariable($key)
    [Environment]::SetEnvironmentVariable($key, $null)
  }
  foreach ($key in $environment.Keys) { [Environment]::SetEnvironmentVariable($key, $environment[$key]) }
  # Windows PowerShell 5.1 turns redirected native stderr into error records; under 'Stop' the
  # first one would abort this harness instead of being captured.
  $ErrorActionPreference = 'Continue'
  try {
    $output = & $shell -NoProfile -NonInteractive -File $script @arguments 2>&1 | Out-String
    $code = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = 'Stop'
    foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key, $saved[$key]) }
  }
  # Windows PowerShell 5.1 wraps the child's stderr at the console width; compare without whitespace.
  $matched = ($output -replace '\s+', '').Contains(($expected -replace '\s+', ''))
  $verdict = if ($code -ne 0 -and $matched) { 'PASS' } else { 'FAIL' }
  if ($verdict -eq 'FAIL') { $script:failures++ }
  Write-Host "CASE $verdict $name exit=$code"
  Write-Host ($output.Trim() -replace '(?m)^', '  | ')
}

try {
  Invoke-Case 'refuses to run on CI' @('-DriverOut', (Join-Path $root 'absent')) 'refusing to sign or submit on CI' @{ CI = '1' }
  Invoke-Case 'refuses to run on GitHub Actions' @('-DriverOut', (Join-Path $root 'absent')) 'refusing to sign or submit on CI' @{ GITHUB_ACTIONS = 'true' }
  Invoke-Case 'missing driver build output' @('-DriverOut', (Join-Path $root 'absent')) 'missing driver build output'

  $wrongArch = New-FakeDriverOut (Join-Path $root 'wrong-arch') @{ x64 = [uint16]0xAA64; arm64 = [uint16]0xAA64 }
  Invoke-Case 'driver for the wrong architecture' @('-DriverOut', $wrongArch) 'is not an x64 driver'

  $good = New-FakeDriverOut (Join-Path $root 'good') @{ x64 = [uint16]0x8664; arm64 = [uint16]0xAA64 }
  Invoke-Case 'no EV certificate selected' @('-DriverOut', $good) 'no EV code-signing certificate selected'
  Invoke-Case 'EV certificate not in any store' @('-DriverOut', $good, '-CertThumbprint', ('0' * 40)) 'not found in CurrentUser\My or LocalMachine\My'

  $stale = New-FakeDriverOut (Join-Path $root 'stale') @{ x64 = [uint16]0x8664; arm64 = [uint16]0xAA64 } $staleTree
  Invoke-Case 'driver built from older source' @('-DriverOut', $stale) "the x64 build output was built from driver source tree $staleTree, but HEAD has $headTree"
  $unrecorded = New-FakeDriverOut (Join-Path $root 'unrecorded') @{ x64 = [uint16]0x8664; arm64 = [uint16]0xAA64 }
  Remove-Item -LiteralPath (Join-Path $unrecorded 'arm64\source-tree.txt')
  Invoke-Case 'driver without a source record' @('-DriverOut', $unrecorded) 'no record of the driver source of the arm64 build output'

  # `-File` passes the comma-separated list as one string; both entries must be read from it.
  Invoke-Case 'malformed second -Resume entry' @('-DriverOut', $good, '-Resume', 'x64:1:2,arm64:3') "bad -Resume entry 'arm64:3'"
  Invoke-Case 'resumed submission without a source record' @('-DriverOut', $good, '-Resume', 'x64:1:2,arm64:3:4') 'no record of the driver source of the x64 submission'
  $records = Join-Path $good 'submissions'
  New-Item -ItemType Directory -Path $records | Out-Null
  Set-Content -LiteralPath (Join-Path $records 'x64-1-2.source-tree.txt') -Value $headTree
  Set-Content -LiteralPath (Join-Path $records 'arm64-3-4.source-tree.txt') -Value $staleTree
  Invoke-Case 'resumed submission of older source' @('-DriverOut', $good, '-Resume', 'x64:1:2,arm64:3:4') "the arm64 submission was built from driver source tree $staleTree"
  Set-Content -LiteralPath (Join-Path $records 'arm64-3-4.source-tree.txt') -Value $headTree
  Invoke-Case 'two -Resume entries in one argument' @('-DriverOut', $good, '-Resume', 'x64:1:2,arm64:3:4') 'no EV code-signing certificate selected'

  $cabs = Join-Path $root 'cabs'
  New-Item -ItemType Directory -Path $cabs | Out-Null
  foreach ($arch in 'x64', 'arm64') {
    $source = Join-Path $good "$arch\FerryxMic.inf"
    & makecab.exe /D CompressionType=MSZIP $source (Join-Path $cabs "FerryxMic-$arch.cab") | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "makecab failed for the $arch test CAB" }
  }
  Invoke-Case 'attestation CAB without a source record' @('-SignedCabDir', $cabs) 'no record of the driver source of'
  foreach ($arch in 'x64', 'arm64') { Set-Content -LiteralPath (Join-Path $cabs "FerryxMic-$arch.cab.source-tree.txt") -Value $staleTree }
  Invoke-Case 'attestation CAB of older source' @('-SignedCabDir', $cabs) "was built from driver source tree $staleTree"
  foreach ($arch in 'x64', 'arm64') { Set-Content -LiteralPath (Join-Path $cabs "FerryxMic-$arch.cab.source-tree.txt") -Value $headTree }
  Invoke-Case 'unsigned attestation CAB' @('-SignedCabDir', $cabs) 'is not validly signed (NotSigned'

  $junk = Join-Path $root 'junk-cabs'
  New-Item -ItemType Directory -Path $junk | Out-Null
  foreach ($arch in 'x64', 'arm64') {
    Set-Content -LiteralPath (Join-Path $junk "FerryxMic-$arch.cab") -Value 'not a cabinet'
    Set-Content -LiteralPath (Join-Path $junk "FerryxMic-$arch.cab.source-tree.txt") -Value $headTree
  }
  Invoke-Case 'corrupt attestation CAB' @('-SignedCabDir', $junk) 'Partner Center accepts only EV-signed attestation CABs'
  Invoke-Case 'missing attestation CAB' @('-SignedCabDir', (Join-Path $root 'no-cabs')) 'missing CAB'

  if ($onEphemeralRunner) {
    $nonEv = Join-Path $root 'non-ev-cabs'
    New-Item -ItemType Directory -Path $nonEv | Out-Null
    foreach ($arch in 'x64', 'arm64') {
      Copy-Item -LiteralPath (Join-Path $cabs "FerryxMic-$arch.cab"), (Join-Path $cabs "FerryxMic-$arch.cab.source-tree.txt") -Destination $nonEv
    }
    $signer = New-TrustedNonEvCert
    try {
      $signtool = Find-SignTool
      foreach ($arch in 'x64', 'arm64') {
        $cab = Join-Path $nonEv "FerryxMic-$arch.cab"
        & $signtool sign /sha1 $signer.Thumbprint /s My /fd sha256 $cab | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "signtool could not sign the $arch test CAB" }
        $status = (Get-AuthenticodeSignature -LiteralPath $cab).Status
        if ($status -ne 'Valid') { throw "the $arch test CAB signature is $status, not Valid: the case would not test the EV check" }
      }
      Invoke-Case 'CAB validly signed by a non-EV certificate' @('-SignedCabDir', $nonEv) 'which is not an EV code-signing certificate'
    } finally {
      Remove-TestCert $signer.Thumbprint
    }
  } else {
    Write-Host 'CASE SKIP CAB validly signed by a non-EV certificate (trusts a test root; runs only on a GitHub Actions runner)'
  }
} finally {
  Remove-Item -LiteralPath $root -Recurse -Force
}

if ($failures -gt 0) {
  [Console]::Error.WriteLine("test-sign-windows-mic: $failures case(s) failed")
  exit 1
}
Write-Host 'SIGN_WINDOWS_MIC_FAILURE_CASES_OK'
