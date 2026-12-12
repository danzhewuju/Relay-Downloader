#requires -Version 7.0
<#
.SYNOPSIS
  Local end-to-end acceptance run for Relay Downloader (Windows / PowerShell 7).

.DESCRIPTION
  Starts a local Python source server and relay-server, creates an account,
  stores a session token in the platform credential store (test helper), then
  exercises: pull -> status -> get (multi-file, resumable engine) -> ls -> rm.

  The relay-server is configured with RELAY_ALLOW_PRIVATE_SOURCES=1 so that the
  local http source is accepted. Never use those settings on a public server.

.PARAMETER SkipBuild
  Reuse existing binaries under target/debug.

.EXAMPLE
  pwsh -File scripts/e2e-local.ps1
#>
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$targetDir = Join-Path $repo 'target\debug'
$relayBin = Join-Path $targetDir 'relay.exe'
$serverBin = Join-Path $targetDir 'relay-server.exe'
$storeBin = Join-Path $targetDir 'examples\store_token.exe'
$clearBin = Join-Path $targetDir 'examples\clear_token.exe'

if (-not $SkipBuild) {
    Push-Location $repo
    try {
        & cargo build --bin relay --bin relay-server --example store_token --example clear_token
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }
    finally { Pop-Location }
}

foreach ($bin in @($relayBin, $serverBin, $storeBin, $clearBin)) {
    if (-not (Test-Path $bin)) { throw "missing binary: $bin" }
}

$python = (Get-ChildItem "$env:USERPROFILE\.dsh\dsh-runtimes\dsh-primary-runtime\dependencies\python\python.exe" -ErrorAction SilentlyContinue).FullName
if (-not $python) {
    $python = (Get-Command python -ErrorAction SilentlyContinue).Source
}
if (-not $python) { throw 'python is required for the local source server' }

$root = Join-Path ([System.IO.Path]::GetTempPath()) ("relay-e2e-" + [guid]::NewGuid().ToString('N'))
$dataDir = Join-Path $root 'data'
$sourceDir = Join-Path $root 'source'
$downloadDir = Join-Path $root 'download'
$configPath = Join-Path $root 'config.toml'
$packageDir = Join-Path $root 'packages'
$relayPort = 18080
$sourcePort = 18081
$serverUrl = "http://127.0.0.1:$relayPort"
$sourceUrl = "http://127.0.0.1:$sourcePort"
$password = 'e2e-' + [guid]::NewGuid().ToString('N')

New-Item -ItemType Directory -Force -Path $dataDir, $sourceDir, $downloadDir, (Join-Path $sourceDir 'weights'), (Join-Path $sourceDir 'cn') | Out-Null

$serverProcess = $null
$sourceProcess = $null
$logoutDone = $false

function Wait-Http([string]$Url, [int]$Seconds = 30) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $response = Invoke-WebRequest -Uri $Url -UseBasicParsing -TimeoutSec 2
            if ($response.StatusCode -ge 200 -and $response.StatusCode -lt 500) { return }
        }
        catch { Start-Sleep -Milliseconds 200 }
    }
    throw "timed out waiting for $Url"
}

function Wait-Path([string]$Path, [int]$Seconds = 10) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path -LiteralPath $Path) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "timed out waiting for path $Path"
}

try {
    # Source payload: 6 MB weights + small config + a file with a Chinese path.
    $weightsPath = Join-Path $sourceDir 'weights\model.bin'
    $bytes = New-Object byte[] (6 * 1024 * 1024)
    for ($i = 0; $i -lt $bytes.Length; $i++) { $bytes[$i] = [byte](($i * 37 + 11) % 251) }
    [System.IO.File]::WriteAllBytes($weightsPath, $bytes)
    Set-Content -Path (Join-Path $sourceDir 'config.json') -Value '{"arch":"demo","layers":4}' -Encoding utf8
    Set-Content -Path (Join-Path $sourceDir 'cn\readme.txt') -Value 'Relay Downloader 本地验收文件' -Encoding utf8

    $weightsSha = (Get-FileHash -Algorithm SHA256 $weightsPath).Hash.ToLower()
    $configSha = (Get-FileHash -Algorithm SHA256 (Join-Path $sourceDir 'config.json')).Hash.ToLower()

    $manifest = @{
        files = @(
            @{ path = 'weights/model.bin'; url = "$sourceUrl/weights/model.bin"; sha256 = $weightsSha },
            @{ path = 'config.json'; url = "$sourceUrl/config.json"; sha256 = $configSha },
            @{ path = '中文 目录/说明.txt'; url = "$sourceUrl/cn/readme.txt" }
        )
    } | ConvertTo-Json -Depth 5
    $manifestPath = Join-Path $root 'manifest.json'
    Set-Content -Path $manifestPath -Value $manifest -Encoding utf8

    Write-Host "== starting local source server on $sourceUrl"
    $sourceProcess = Start-Process -FilePath $python -ArgumentList @('-m', 'http.server', "$sourcePort", '--bind', '127.0.0.1', '--directory', $sourceDir) -PassThru -RedirectStandardOutput (Join-Path $root 'source.log') -RedirectStandardError (Join-Path $root 'source.err')
    Wait-Http "$sourceUrl/config.json"

    Write-Host "== starting relay-server on $serverUrl"
    $oldHosts = $env:RELAY_ALLOWED_SOURCE_HOSTS
    $oldPrivate = $env:RELAY_ALLOW_PRIVATE_SOURCES
    $oldPackageDir = $env:RELAY_PACKAGE_DIR
    $env:RELAY_ALLOWED_SOURCE_HOSTS = '127.0.0.1'
    $env:RELAY_ALLOW_PRIVATE_SOURCES = '1'
    $env:RELAY_SESSION_TTL_SECONDS = '3600'
    $env:RELAY_PACKAGE_DIR = $packageDir
    try {
        $serverProcess = Start-Process -FilePath $serverBin -ArgumentList @('--data-dir', $dataDir, '--listen', "127.0.0.1:$relayPort") -PassThru -RedirectStandardOutput (Join-Path $root 'server.log') -RedirectStandardError (Join-Path $root 'server.err')
    }
    finally {
        $env:RELAY_ALLOWED_SOURCE_HOSTS = $oldHosts
        $env:RELAY_ALLOW_PRIVATE_SOURCES = $oldPrivate
        $env:RELAY_PACKAGE_DIR = $oldPackageDir
    }
    Wait-Http "$serverUrl/healthz"

    Write-Host '== creating account'
    $accountOutput = $password | & $serverBin --data-dir $dataDir user add demo --password-stdin 2>&1
    if ($LASTEXITCODE -ne 0) { throw "user add failed: $accountOutput" }
    Write-Host $accountOutput

    Write-Host '== logging in through the API and storing the token'
    $loginBody = @{ username = 'demo'; password = $password } | ConvertTo-Json
    $login = Invoke-RestMethod -Uri "$serverUrl/v1/auth/login" -Method Post -Body $loginBody -ContentType 'application/json'
    if (-not $login.token) { throw 'login did not return a token' }
    $storeOutput = & $storeBin $serverUrl 'demo' $login.token
    if ($LASTEXITCODE -ne 0) { throw "storing token failed: $storeOutput" }
    Write-Host $storeOutput

    @"
server = "$serverUrl"
username = "demo"
download_dir = '$downloadDir'
jobs = 4
chunk_mb = 1
"@ | Set-Content -Path $configPath -Encoding utf8

    Write-Host '== relay ls (empty)'
    $emptyListing = & $relayBin --config $configPath ls 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay ls failed: $emptyListing" }
    Write-Host ($emptyListing -join "`n")

    Write-Host '== relay pull --manifest'
    $pullOutput = & $relayBin --config $configPath pull --manifest $manifestPath 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay pull failed: $pullOutput" }
    Write-Host ($pullOutput -join "`n")
    $jobId = ([regex]::Match(($pullOutput -join "`n"), 'j_\d+')).Value
    if (-not $jobId) { throw 'could not find job id in pull output' }

    Write-Host '== relay status'
    $statusOutput = & $relayBin --config $configPath status $jobId 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay status failed: $statusOutput" }
    Write-Host ($statusOutput -join "`n")

    Write-Host '== relay get (waits for server fetch, then downloads)'
    $getOutput = & $relayBin --config $configPath get $jobId -j 4 -o $downloadDir 2>&1
    $getCode = $LASTEXITCODE
    Write-Host ($getOutput -join "`n")
    if ($getCode -ne 0) { throw "relay get failed with exit $getCode" }

    $downloadedWeights = Join-Path $downloadDir 'weights\model.bin'
    $downloadedConfig = Join-Path $downloadDir 'config.json'
    $downloadedChinese = Join-Path $downloadDir '中文 目录\说明.txt'
    foreach ($file in @($downloadedWeights, $downloadedConfig, $downloadedChinese)) {
        if (-not (Test-Path -LiteralPath $file)) { throw "missing downloaded file: $file" }
    }
    $actualSha = (Get-FileHash -Algorithm SHA256 $downloadedWeights).Hash.ToLower()
    if ($actualSha -ne $weightsSha) { throw "weights hash mismatch: $actualSha != $weightsSha" }
    if ((Get-FileHash -Algorithm SHA256 $downloadedConfig).Hash.ToLower() -ne $configSha) { throw 'config hash mismatch' }

    Write-Host '== server package directory'
    $packageUser = Get-ChildItem -LiteralPath $packageDir -Directory | Select-Object -First 1
    if (-not $packageUser) { throw 'server package directory has no user folder' }
    $packageJob = Join-Path $packageUser.FullName $jobId
    $packagedWeights = Join-Path $packageJob 'weights\model.bin'
    $packagedConfig = Join-Path $packageJob 'config.json'
    $packagedChinese = Join-Path $packageJob '中文 目录\说明.txt'
    Wait-Path $packagedWeights
    foreach ($file in @($packagedWeights, $packagedConfig, $packagedChinese)) {
        if (-not (Test-Path -LiteralPath $file)) { throw "missing packaged file: $file" }
    }
    if ((Get-FileHash -Algorithm SHA256 $packagedWeights).Hash.ToLower() -ne $weightsSha) { throw 'packaged weights hash mismatch' }
    if ((Get-FileHash -Algorithm SHA256 $packagedConfig).Hash.ToLower() -ne $configSha) { throw 'packaged config hash mismatch' }
    Write-Host "package tree: $packageJob"

    Write-Host '== relay ls shows published files'
    $listing = & $relayBin --config $configPath ls 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay ls failed: $listing" }
    $listingText = $listing -join "`n"
    Write-Host $listingText
    $fileIds = [regex]::Matches($listingText, 'f_\d+') | ForEach-Object { $_.Value } | Select-Object -Unique
    if ($fileIds.Count -ne 3) { throw "expected 3 published files, got $($fileIds.Count)" }

    Write-Host '== relay get <file id> (single-file path)'
    $configFileId = ([regex]::Match($listingText, '(f_\d+)\s+j_\d+\s+config\.json')).Groups[1].Value
    if (-not $configFileId) { throw 'could not find the config.json file id' }
    $singleDir = Join-Path $root 'download-single'
    $singleOutput = & $relayBin --config $configPath get $configFileId -o $singleDir 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay get <file> failed: $singleOutput" }
    Write-Host ($singleOutput -join "`n")
    $singleConfig = Join-Path $singleDir 'config.json'
    if (-not (Test-Path -LiteralPath $singleConfig)) { throw 'single-file get produced no config.json' }
    if ((Get-FileHash -Algorithm SHA256 $singleConfig).Hash.ToLower() -ne $configSha) { throw 'single-file hash mismatch' }

    Write-Host '== relay ls filter'
    $filtered = (& $relayBin --config $configPath ls model 2>&1) -join "`n"
    if (([regex]::Matches($filtered, 'f_\d+')).Count -ne 1) { throw "filter returned unexpected rows: $filtered" }

    Write-Host '== relay rm --yes (remote record only, local copy stays)'
    $modelFileId = ([regex]::Match($listingText, '(f_\d+)\s+j_\d+\s+weights/model\.bin')).Groups[1].Value
    if (-not $modelFileId) { throw 'could not find the weights file id' }
    $rmOutput = & $relayBin --config $configPath rm $modelFileId --yes 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay rm failed: $rmOutput" }
    Write-Host ($rmOutput -join "`n")
    $deadline = (Get-Date).AddSeconds(10)
    while ((Test-Path -LiteralPath $packagedWeights) -and ((Get-Date) -lt $deadline)) { Start-Sleep -Milliseconds 100 }
    if (Test-Path -LiteralPath $packagedWeights) { throw 'package file was not removed after relay rm' }
    if (-not (Test-Path -LiteralPath $downloadedWeights)) { throw 'local copy was removed by relay rm' }
    if (-not (Test-Path -LiteralPath $packageJob)) { throw 'partial job package directory should remain while other files exist' }

    $afterRm = (& $relayBin --config $configPath ls 2>&1) -join "`n"
    if ($afterRm -match [regex]::Escape($modelFileId)) { throw 'deleted file still listed' }

    Write-Host '== relay logout'
    $logoutOutput = & $relayBin --config $configPath logout 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relay logout failed: $logoutOutput" }
    $logoutDone = $true

    $anonymous = $null
    try {
        Invoke-RestMethod -Uri "$serverUrl/v1/files" -Method Get -TimeoutSec 5 | Out-Null
        throw 'files endpoint accepted an anonymous request'
    }
    catch {
        if ($_.Exception.Response.StatusCode.value__ -ne 401) { throw }
    }

    Write-Host ''
    Write-Host 'E2E PASSED'
    Write-Host "artifacts: $root"
}
finally {
    if (-not $logoutDone) {
        try { & $clearBin $serverUrl 'demo' | Out-Null } catch { }
    }
    if ($serverProcess -and -not $serverProcess.HasExited) { Stop-Process -Id $serverProcess.Id -Force -ErrorAction SilentlyContinue }
    if ($sourceProcess -and -not $sourceProcess.HasExited) { Stop-Process -Id $sourceProcess.Id -Force -ErrorAction SilentlyContinue }
}
