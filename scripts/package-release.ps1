param(
    [Parameter(Mandatory)]
    [ValidatePattern('^[a-z0-9_]+(-[a-z0-9_]+)+$')]
    [string] $Target,

    [Parameter(Mandatory)]
    [ValidatePattern('^(linux|macos|windows)-(x86_64|arm64)$')]
    [string] $Platform
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$buildDir = Join-Path $repoRoot "target/$Target/release"
$outputDir = Join-Path $repoRoot 'target/release-assets'
$windows = $Platform.StartsWith('windows-')
$linux = $Platform.StartsWith('linux-')
$suffix = if ($windows) { '.exe' } else { '' }
$license = Join-Path $repoRoot 'LICENSE'

New-Item -ItemType Directory -Path $outputDir -Force | Out-Null

if ($linux) {
    $deployScript = Join-Path $PSScriptRoot 'deploy-linux.sh'
    & bash -n $deployScript
    if ($LASTEXITCODE -ne 0) { throw "Invalid Linux deployment script" }
    & bash $deployScript --help
    if ($LASTEXITCODE -ne 0) { throw "Linux deployment script help failed" }
}

foreach ($package in @(
    @{ Role = 'client'; Binary = "relay$suffix" },
    @{ Role = 'server'; Binary = "relay-server$suffix" }
)) {
    $binary = Join-Path $buildDir $package.Binary
    & $binary --version
    if ($LASTEXITCODE -ne 0) { throw "Smoke test failed for $binary" }

    $archiveName = "relay-$($package.Role)-$Platform"
    if ($windows) {
        $archive = Join-Path $outputDir "$archiveName.zip"
        Compress-Archive -LiteralPath @($binary, $license) -DestinationPath $archive -Force
    } else {
        $archive = Join-Path $outputDir "$archiveName.tar.gz"
        $files = @('-C', $buildDir, $package.Binary, '-C', $repoRoot, 'LICENSE')
        if ($linux -and $package.Role -eq 'server') {
            $files += @(
                'deploy/model-relay.service',
                'deploy/server.env.example',
                'deploy/Caddyfile',
                'scripts/deploy-linux.sh'
            )
        }
        & tar -czf $archive @files
        if ($LASTEXITCODE -ne 0) { throw "Failed to create $archive" }
    }
}
