<#
.SYNOPSIS
  Attestation-signs the FerryxMic driver (x64 + ARM64) and stores the Microsoft-signed package
  in src-tauri/resources/drivers/windows/signed/.

.DESCRIPTION
  Runs on the owner's Windows machine only (docs/releases/LOCAL_RELEASE_RUNBOOK.md, "Virtual
  microphone drivers"); it refuses to run on GitHub Actions or any other CI.

  1. Checks the unsigned build output of drivers/windows/FerryxMic/build.ps1
     (drivers/windows/FerryxMic/out/<arch>/{ferryxmic.sys,FerryxMic.inf,FerryxMic.cat}) and that
     its source-tree.txt names the driver source at HEAD.
  2. Builds one attestation CAB per architecture (the driver package in a subfolder, as Partner
     Center requires; one CAB per architecture because every driver folder in a CAB must target
     the same architectures) and EV-signs it with the certificate selected by -CertThumbprint.
     With -SignedCabDir the CABs were EV-signed elsewhere (a cloud HSM tool) and are only checked.
  3. Submits each CAB through the Partner Center hardware submission API, polls until Microsoft
     has signed it, downloads the signed package and checks that the catalog and the .sys carry
     the Microsoft Windows Hardware Compatibility Publisher signature.
  4. Replaces src-tauri/resources/drivers/windows/signed/ with the verified package and a
     ferryxmic-signed.json manifest (file hashes, the git tree of the driver source it was built
     from, the Partner Center ids). scripts/drivers/stage-mic-drivers.mjs bundles only that.

  Nothing is written to the output directory unless every architecture came back Microsoft-signed.
  The Partner Center client secret is read from FERRYX_PC_CLIENT_SECRET and never logged.

.PARAMETER CertThumbprint
  SHA-1 thumbprint of the EV code-signing certificate in CurrentUser\My or LocalMachine\My (a
  hardware token or HSM exposes it there). Default: FERRYX_EV_CERT_THUMBPRINT.

.PARAMETER SignedCabDir
  Directory with FerryxMic-x64.cab and FerryxMic-arm64.cab already EV-signed (built earlier with
  -CabOnly and signed with the HSM vendor's tool), each with the FerryxMic-<arch>.cab.source-tree.txt
  that -CabOnly wrote beside it. Skips CAB creation and signing.

.PARAMETER CabOnly
  Build and EV-sign the CABs, then stop before the Partner Center submission (for a manual upload
  in the hardware dashboard).

.PARAMETER Resume
  Continue polling earlier submissions instead of creating new ones: one
  "<arch>:<productId>:<submissionId>" per architecture, comma-separated in one quoted argument, as
  printed by a run that timed out. The source tree of each submission is read from
  <DriverOut>\submissions, where the submitting run recorded it.
#>
[CmdletBinding()]
param(
  [string]$DriverOut = '',
  [string]$CertThumbprint = $env:FERRYX_EV_CERT_THUMBPRINT,
  [string]$SignedCabDir = '',
  [switch]$CabOnly,
  [string]$TimestampUrl = 'http://timestamp.digicert.com',
  [string]$TenantId = $env:FERRYX_PC_TENANT_ID,
  [string]$ClientId = $env:FERRYX_PC_CLIENT_ID,
  [string]$ProductName = 'Ferryx Microphone',
  [string[]]$X64Signatures = @('WINDOWS_v100_X64_VB_FULL', 'WINDOWS_v100_X64_CO_FULL', 'WINDOWS_v100_X64_NI_FULL', 'WINDOWS_v100_X64_GE_FULL', 'WINDOWS_v100_X64_25H2_FULL'),
  [string[]]$Arm64Signatures = @('WINDOWS_v100_ARM64_VB_FULL', 'WINDOWS_v100_ARM64_CO_FULL', 'WINDOWS_v100_ARM64_NI_FULL', 'WINDOWS_v100_ARM64_GE_FULL', 'WINDOWS_v100_ARM64_25H2_FULL'),
  [string[]]$Resume = @(),
  [string]$OutDir = '',
  [int]$PollSeconds = 60,
  [int]$TimeoutMinutes = 180
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Never on CI. Checked before anything else, so no CI run reaches the inputs, the certificate store
# or Partner Center.
if (($env:GITHUB_ACTIONS -eq 'true') -or [bool]$env:CI) {
  [Console]::Error.WriteLine('sign-windows-mic: refusing to sign or submit on CI: attestation signing runs only on the owner''s machine (LOCAL_RELEASE_RUNBOOK.md)')
  exit 1
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$driverSource = Join-Path $repoRoot 'drivers\windows\FerryxMic'
if (-not $DriverOut) { $DriverOut = Join-Path $driverSource 'out' }
if (-not $OutDir) { $OutDir = Join-Path $repoRoot 'src-tauri\resources\drivers\windows\signed' }
$workDir = Join-Path $driverSource 'out\attestation'
$submissionDir = Join-Path $DriverOut 'submissions'
$architectures = @('x64', 'arm64')
$peMachine = @{ 'x64' = 0x8664; 'arm64' = 0xAA64 }
$requested = @{ 'x64' = $X64Signatures; 'arm64' = $Arm64Signatures }
$microsoftSigner = 'CN=Microsoft Windows Hardware Compatibility Publisher'
$evPolicyOid = '2.23.140.1.3'
$codeSigningEku = '1.3.6.1.5.5.7.3.3'
$apiRoot = 'https://manage.devcenter.microsoft.com/v2.0/my/hardware'

function Fail([string]$message) {
  [Console]::Error.WriteLine("sign-windows-mic: $message")
  exit 1
}

function Get-Sha256([string]$path) {
  (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-PeMachine([string]$path) {
  $bytes = [System.IO.File]::ReadAllBytes($path)
  if ($bytes.Length -lt 64 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) { return -1 }
  $peOffset = [BitConverter]::ToInt32($bytes, 0x3C)
  if ($peOffset -lt 0 -or $peOffset + 6 -gt $bytes.Length) { return -1 }
  if ([BitConverter]::ToUInt32($bytes, $peOffset) -ne 0x00004550) { return -1 }
  [BitConverter]::ToUInt16($bytes, $peOffset + 4)
}

# An EV code-signing certificate carries the CA/Browser Forum EV code-signing policy
# (2.23.140.1.3) and the code-signing EKU; Partner Center rejects attestation CABs without both.
function Test-EvCodeSigningCert([System.Security.Cryptography.X509Certificates.X509Certificate2]$cert) {
  $policies = $cert.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.32' }
  $isEv = $false
  foreach ($policy in @($policies)) {
    if ($policy -and $policy.Format($false) -match [regex]::Escape($evPolicyOid)) { $isEv = $true }
  }
  $ekus = $cert.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.37' }
  $canSignCode = $false
  foreach ($eku in @($ekus)) {
    if ($eku -and @($eku.EnhancedKeyUsages | Where-Object { $_.Value -eq $codeSigningEku }).Count -gt 0) { $canSignCode = $true }
  }
  $isEv -and $canSignCode
}

function Find-SignTool {
  $kitsRoot = (Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' -ErrorAction SilentlyContinue).KitsRoot10
  if (-not $kitsRoot) { Fail 'Windows Kits 10 is not installed: signtool.exe is needed (install the Windows SDK or WDK)' }
  $tool = Get-ChildItem (Join-Path $kitsRoot 'bin') -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName -Descending | Select-Object -First 1
  if (-not $tool) { Fail "signtool.exe not found under $kitsRoot" }
  $tool.FullName
}

# The manifest names the driver source at HEAD, so everything signed must have been built from it.
function Assert-BuiltFromHead([string]$what, [string]$record) {
  if (-not (Test-Path -LiteralPath $record -PathType Leaf)) {
    Fail "no record of the driver source of ${what}: $record is missing (drivers/windows/FerryxMic/build.ps1 writes it in a clean, committed checkout, and this script keeps one with every CAB and submission)"
  }
  $builtFrom = "$(Get-Content -LiteralPath $record -Raw)".Trim()
  if ($builtFrom -ne $sourceTree) {
    Fail "$what was built from driver source tree $builtFrom, but HEAD has ${sourceTree}: build and sign the current driver"
  }
}

function Get-SubmissionRecord([string]$arch) {
  Join-Path $submissionDir "$arch-$($submissions[$arch].productId)-$($submissions[$arch].submissionId).source-tree.txt"
}

function Assert-CabEvSigned([string]$cab) {
  $signature = Get-AuthenticodeSignature -LiteralPath $cab
  if ($signature.Status -ne 'Valid') {
    Fail "CAB $cab is not validly signed ($($signature.Status): $($signature.StatusMessage)): Partner Center accepts only EV-signed attestation CABs"
  }
  if (-not (Test-EvCodeSigningCert $signature.SignerCertificate)) {
    Fail "CAB $cab is signed by '$($signature.SignerCertificate.Subject)', which is not an EV code-signing certificate"
  }
}

function Assert-MicrosoftSigned([string]$path) {
  $signature = Get-AuthenticodeSignature -LiteralPath $path
  if ($signature.Status -ne 'Valid') { Fail "$path is not validly signed ($($signature.Status)): the downloaded package is not Microsoft-signed" }
  if (-not $signature.SignerCertificate.Subject.StartsWith($microsoftSigner)) {
    Fail "$path is signed by '$($signature.SignerCertificate.Subject)', not '$microsoftSigner'"
  }
}

# --- 1. inputs ---------------------------------------------------------------------------------
$submissions = @{}
# `powershell -File` passes "x64:..,arm64:.." as one string, so the entries are split here.
foreach ($entry in ($Resume | ForEach-Object { $_ -split ',' })) {
  $parts = $entry.Split(':')
  if ($parts.Count -ne 3 -or $architectures -notcontains $parts[0]) { Fail "bad -Resume entry '$entry' (expected <arch>:<productId>:<submissionId>)" }
  $submissions[$parts[0]] = @{ productId = $parts[1]; submissionId = $parts[2] }
}

$inputs = @{}
if (-not $SignedCabDir) {
  foreach ($arch in $architectures) {
    $dir = Join-Path $DriverOut $arch
    $files = @{}
    foreach ($name in 'ferryxmic.sys', 'FerryxMic.inf', 'FerryxMic.cat') {
      $file = Join-Path $dir $name
      if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
        Fail "missing driver build output ${file}: run drivers/windows/FerryxMic/build.ps1 first"
      }
      $files[$name] = $file
    }
    $machine = Get-PeMachine $files['ferryxmic.sys']
    if ($machine -ne $peMachine[$arch]) {
      Fail ("{0} is not an {1} driver (PE machine 0x{2:X4})" -f $files['ferryxmic.sys'], $arch, $machine)
    }
    $inputs[$arch] = $files
  }
}

$git = Get-Command git -ErrorAction SilentlyContinue
if (-not $git) { Fail 'git is required to record which driver source the signed package belongs to' }
$dirty = & git -C $repoRoot status --porcelain --untracked-files=no -- drivers/windows/FerryxMic
if ($LASTEXITCODE -ne 0) { Fail "git status failed in $repoRoot" }
if ($dirty) { Fail "drivers/windows/FerryxMic has uncommitted changes; commit them so the signed package pairs with its source:`n$($dirty -join "`n")" }
$sourceTree = (& git -C $repoRoot rev-parse HEAD:drivers/windows/FerryxMic).Trim()
if ($LASTEXITCODE -ne 0 -or -not $sourceTree) { Fail 'cannot resolve the git tree of drivers/windows/FerryxMic' }
foreach ($arch in $architectures) {
  if ($submissions.ContainsKey($arch)) { Assert-BuiltFromHead "the $arch submission" (Get-SubmissionRecord $arch) }
  if ($SignedCabDir) {
    $cab = Join-Path $SignedCabDir "FerryxMic-$arch.cab"
    if (-not (Test-Path -LiteralPath $cab -PathType Leaf)) { Fail "missing CAB $cab" }
    Assert-BuiltFromHead $cab "$cab.source-tree.txt"
  } else {
    Assert-BuiltFromHead "the $arch build output" (Join-Path $DriverOut "$arch\source-tree.txt")
  }
}

# --- 2. EV certificate -------------------------------------------------------------------------
$cert = $null
if (-not $SignedCabDir) {
  if (-not $CertThumbprint) {
    Fail 'no EV code-signing certificate selected: pass -CertThumbprint or set FERRYX_EV_CERT_THUMBPRINT (attestation signing needs an EV certificate; see LOCAL_RELEASE_RUNBOOK.md "Virtual microphone drivers")'
  }
  $thumb = ($CertThumbprint -replace '\s', '').ToUpperInvariant()
  foreach ($store in 'Cert:\CurrentUser\My', 'Cert:\LocalMachine\My') {
    $found = Get-ChildItem $store -ErrorAction SilentlyContinue | Where-Object { $_.Thumbprint -eq $thumb } | Select-Object -First 1
    if ($found) { $cert = $found; break }
  }
  if (-not $cert) { Fail "EV code-signing certificate $thumb not found in CurrentUser\My or LocalMachine\My (insert the token or connect the HSM)" }
  if (-not $cert.HasPrivateKey) { Fail "certificate $thumb ($($cert.Subject)) has no usable private key" }
  if (-not (Test-EvCodeSigningCert $cert)) {
    Fail "certificate $thumb ($($cert.Subject)) is not an EV code-signing certificate (needs policy $evPolicyOid and the code-signing EKU)"
  }
  if ($cert.NotAfter -lt (Get-Date)) { Fail "certificate $thumb expired on $($cert.NotAfter)" }
}

if ($SignedCabDir) {
  foreach ($arch in $architectures) { Assert-CabEvSigned (Join-Path $SignedCabDir "FerryxMic-$arch.cab") }
}

if (-not $CabOnly) {
  if (-not $TenantId -or -not $ClientId -or -not $env:FERRYX_PC_CLIENT_SECRET) {
    Fail 'Partner Center API credentials missing: set FERRYX_PC_TENANT_ID, FERRYX_PC_CLIENT_ID and FERRYX_PC_CLIENT_SECRET (an Entra app with the Manager role; see the runbook)'
  }
}

# --- 3. CABs -----------------------------------------------------------------------------------
$cabs = @{}
if ($SignedCabDir) {
  foreach ($arch in $architectures) { $cabs[$arch] = Join-Path $SignedCabDir "FerryxMic-$arch.cab" }
} else {
  $signtool = Find-SignTool
  if (Test-Path -LiteralPath $workDir) { Remove-Item -LiteralPath $workDir -Recurse -Force }
  New-Item -ItemType Directory -Path $workDir | Out-Null
  foreach ($arch in $architectures) {
    $cabName = "FerryxMic-$arch.cab"
    $platform = if ($arch -eq 'arm64') { 'ARM64' } else { 'x64' }
    $pdb = Get-ChildItem (Join-Path $driverSource "build\$platform") -Recurse -Filter ferryxmic.pdb -ErrorAction SilentlyContinue | Select-Object -First 1
    $lines = @(
      '.OPTION EXPLICIT',
      '.Set CabinetFileCountThreshold=0',
      '.Set FolderFileCountThreshold=0',
      '.Set FolderSizeThreshold=0',
      '.Set MaxCabinetSize=0',
      '.Set MaxDiskFileCount=0',
      '.Set MaxDiskSize=0',
      '.Set CompressionType=MSZIP',
      '.Set Cabinet=on',
      '.Set Compress=on',
      ".Set CabinetNameTemplate=$cabName",
      ".Set DiskDirectoryTemplate=$workDir",
      ".Set DestinationDir=FerryxMic_$arch"
    )
    foreach ($file in $inputs[$arch].Values) { $lines += "`"$file`"" }
    if ($pdb) { $lines += "`"$($pdb.FullName)`"" } else { Write-Warning "no ferryxmic.pdb for ${arch}: Microsoft crash analysis will lack symbols" }
    $ddf = Join-Path $workDir "FerryxMic-$arch.ddf"
    [System.IO.File]::WriteAllLines($ddf, [string[]]$lines)
    & makecab.exe /F $ddf | Out-Host
    if ($LASTEXITCODE -ne 0) { Fail "makecab failed for $arch (exit $LASTEXITCODE)" }
    $cab = Join-Path $workDir $cabName
    if (-not (Test-Path -LiteralPath $cab)) { Fail "makecab produced no $cab" }

    & $signtool sign /fd sha256 /sha1 $cert.Thumbprint /tr $TimestampUrl /td sha256 /v $cab | Out-Host
    if ($LASTEXITCODE -ne 0) { Fail "signtool failed to EV-sign $cab (exit $LASTEXITCODE)" }
    Assert-CabEvSigned $cab
    Set-Content -LiteralPath "$cab.source-tree.txt" -Value $sourceTree
    $cabs[$arch] = $cab
    Write-Host "EV-signed $cab sha256 $(Get-Sha256 $cab)"
  }
}

if ($CabOnly) {
  Write-Host 'FERRYXMIC_CABS_READY (submit them in the hardware dashboard, or rerun with -SignedCabDir)'
  exit 0
}

# --- 4. Partner Center -------------------------------------------------------------------------
$script:token = $null
$script:tokenAt = [datetime]::MinValue
function Get-Token {
  if ($script:token -and ((Get-Date) - $script:tokenAt).TotalMinutes -lt 45) { return $script:token }
  $body = @{
    grant_type    = 'client_credentials'
    client_id     = $ClientId
    client_secret = $env:FERRYX_PC_CLIENT_SECRET
    resource      = 'https://manage.devcenter.microsoft.com'
  }
  $response = Invoke-RestMethod -Method Post -Uri "https://login.microsoftonline.com/$TenantId/oauth2/token" -Body $body -ContentType 'application/x-www-form-urlencoded'
  $script:token = $response.access_token
  $script:tokenAt = Get-Date
  $script:token
}

function Invoke-Hardware([string]$method, [string]$path, $body = $null) {
  $headers = @{ Authorization = "Bearer $(Get-Token)"; Accept = 'application/json' }
  if ($null -eq $body) {
    Invoke-RestMethod -Method $method -Uri "$apiRoot$path" -Headers $headers
  } else {
    Invoke-RestMethod -Method $method -Uri "$apiRoot$path" -Headers $headers -ContentType 'application/json' -Body ($body | ConvertTo-Json -Depth 10)
  }
}

$driverVer = ((Select-String -LiteralPath (Join-Path $driverSource 'FerryxMic.inx') -Pattern '^\s*DriverVer\s*=\s*(.+)$').Matches[0].Groups[1].Value).Trim()

foreach ($arch in $architectures) {
  if ($submissions.ContainsKey($arch)) { continue }
  $product = Invoke-Hardware Post '/products' @{
    productName          = "$ProductName $driverVer $arch"
    testHarness          = 'Attestation'
    announcementDate     = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ss')
    deviceMetadataIds    = @()
    firmwareVersion      = '0'
    deviceType           = 'internal'
    isTestSign           = $false
    isFlightSign         = $false
    marketingNames       = @()
    selectedProductTypes = @{}
    requestedSignatures  = $requested[$arch]
    additionalAttributes = @{}
  }
  $submission = Invoke-Hardware Post "/products/$($product.id)/submissions" @{ name = "FerryxMic $driverVer $arch"; type = 'initial' }
  $upload = @($submission.downloads.items | Where-Object { $_.type -eq 'initialPackage' })[0]
  if (-not $upload) { Fail "Partner Center returned no upload URL for $arch (product $($product.id), submission $($submission.id))" }
  $submissions[$arch] = @{ productId = "$($product.id)"; submissionId = "$($submission.id)" }
  New-Item -ItemType Directory -Path $submissionDir -Force | Out-Null
  Set-Content -LiteralPath (Get-SubmissionRecord $arch) -Value $sourceTree
  Invoke-WebRequest -Method Put -Uri $upload.url -InFile $cabs[$arch] -Headers @{ 'x-ms-blob-type' = 'BlockBlob' } -ContentType 'application/octet-stream' -UseBasicParsing | Out-Null
  Invoke-Hardware Post "/products/$($product.id)/submissions/$($submission.id)/commit" | Out-Null
  Write-Host "submitted ${arch}: product $($product.id), submission $($submission.id)"
}

$resumeHint = ($architectures | ForEach-Object { "$($_):$($submissions[$_].productId):$($submissions[$_].submissionId)" }) -join ','
$deadline = (Get-Date).AddMinutes($TimeoutMinutes)
$signedUrls = @{}
while ($signedUrls.Count -lt $architectures.Count) {
  foreach ($arch in $architectures) {
    if ($signedUrls.ContainsKey($arch)) { continue }
    $ids = $submissions[$arch]
    $status = Invoke-Hardware Get "/products/$($ids.productId)/submissions/$($ids.submissionId)"
    $step = $status.workflowStatus.currentStep
    $state = $status.workflowStatus.state
    Write-Host "${arch}: $step / $state"
    if ($state -eq 'failed') {
      Fail "Partner Center rejected the $arch submission at step ${step}: $(@($status.workflowStatus.messages) -join '; ')"
    }
    if ($step -eq 'finalizeIngestion' -and $state -eq 'completed') {
      $signed = @($status.downloads.items | Where-Object { $_.type -eq 'signedPackage' })[0]
      if (-not $signed) { Fail "the $arch submission finished without a signedPackage download" }
      $signedUrls[$arch] = $signed.url
    }
  }
  if ($signedUrls.Count -lt $architectures.Count) {
    if ((Get-Date) -gt $deadline) { Fail "timed out after $TimeoutMinutes min; resume with -Resume `"$resumeHint`"" }
    Start-Sleep -Seconds $PollSeconds
  }
}

# --- 5. download, verify, install --------------------------------------------------------------
$downloadDir = Join-Path $workDir 'signed'
if (Test-Path -LiteralPath $downloadDir) { Remove-Item -LiteralPath $downloadDir -Recurse -Force }
New-Item -ItemType Directory -Path $downloadDir | Out-Null
$verified = @{}
foreach ($arch in $architectures) {
  $zip = Join-Path $downloadDir "FerryxMic-$arch-signed.zip"
  Invoke-WebRequest -Uri $signedUrls[$arch] -OutFile $zip -UseBasicParsing
  $extract = Join-Path $downloadDir $arch
  Expand-Archive -LiteralPath $zip -DestinationPath $extract
  $inf = Get-ChildItem $extract -Recurse -Filter FerryxMic.inf | Select-Object -First 1
  if (-not $inf) { Fail "the signed $arch package has no FerryxMic.inf" }
  $files = @{}
  foreach ($name in 'ferryxmic.sys', 'FerryxMic.inf', 'FerryxMic.cat') {
    $file = Join-Path $inf.DirectoryName $name
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { Fail "the signed $arch package has no $name" }
    $files[$name] = $file
  }
  Assert-MicrosoftSigned $files['FerryxMic.cat']
  Assert-MicrosoftSigned $files['ferryxmic.sys']
  if ((Get-PeMachine $files['ferryxmic.sys']) -ne $peMachine[$arch]) { Fail "the signed $arch package holds a driver for another architecture" }
  $verified[$arch] = $files
}

$stage = "$OutDir.new"
if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage | Out-Null
$hashes = [ordered]@{}
foreach ($arch in $architectures) {
  $dest = Join-Path $stage $arch
  New-Item -ItemType Directory -Path $dest | Out-Null
  foreach ($name in 'FerryxMic.cat', 'FerryxMic.inf', 'ferryxmic.sys') {
    Copy-Item -LiteralPath $verified[$arch][$name] -Destination (Join-Path $dest $name)
    $hashes["$arch/$name"] = Get-Sha256 (Join-Path $dest $name)
  }
}
$manifest = [ordered]@{
  schema      = 1
  platform    = 'windows'
  signing     = 'attestation'
  driverVer   = $driverVer
  sourceTree  = $sourceTree
  signedAt    = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
  submissions = $submissions
  files       = $hashes
}
[System.IO.File]::WriteAllText((Join-Path $stage 'ferryxmic-signed.json'), ($manifest | ConvertTo-Json -Depth 10), (New-Object System.Text.UTF8Encoding $false))
if (Test-Path -LiteralPath $OutDir) { Remove-Item -LiteralPath $OutDir -Recurse -Force }
Move-Item -LiteralPath $stage -Destination $OutDir
Write-Host "FERRYXMIC_SIGNED_OK $OutDir"
