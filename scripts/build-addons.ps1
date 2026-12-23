$ErrorActionPreference = "Stop"

$RootDir = Split-Path -Parent $PSScriptRoot
$AddonsDir = Join-Path $RootDir "addons"
$DistDir = Join-Path $RootDir "src-tauri\addons\dist"
$Target = "wasm32-unknown-unknown"

Write-Host "[AuraHiFi] Building Wasm add-ons ($Target --release)..."
cargo build --manifest-path (Join-Path $AddonsDir "Cargo.toml") --target $Target --target-dir (Join-Path $AddonsDir "target") --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$FirstPartyAddons = @(
    @{ Crate = "lyrics_art"; Id = "lyrics-art" },
    @{ Crate = "metadata_enricher"; Id = "metadata-enricher" },
    @{ Crate = "smart_playlists"; Id = "smart-playlists" }
)

foreach ($entry in $FirstPartyAddons) {
    $crateName = $entry.Crate
    $addonId = $entry.Id
    $wasmSrc = Join-Path $AddonsDir "target\$Target\release\$crateName.wasm"

    if (-not (Test-Path $wasmSrc)) {
        Write-Error "ERROR: Missing compiled Wasm binary: $wasmSrc"
        exit 1
    }

    $destAddonDir = Join-Path $DistDir $addonId
    New-Item -ItemType Directory -Force -Path $destAddonDir | Out-Null
    Copy-Item -Force $wasmSrc (Join-Path $AddonsDir "$addonId\plugin.wasm")
    Copy-Item -Force $wasmSrc (Join-Path $destAddonDir "plugin.wasm")
    Copy-Item -Force (Join-Path $AddonsDir "$addonId\manifest.json") (Join-Path $destAddonDir "manifest.json")
}

Write-Host "[AuraHiFi] Signing first-party add-on dist manifests..."
$signArgs = @()
$hasExternalKey = (-not [string]::IsNullOrWhiteSpace($env:AURAHIFI_SIGNING_KEY_HEX)) -or (-not [string]::IsNullOrWhiteSpace($env:AURAHIFI_SIGNING_KEY_FILE))
if (-not $hasExternalKey) {
    Write-Host "[AuraHiFi][WARN] No AURAHIFI_SIGNING_KEY_HEX / AURAHIFI_SIGNING_KEY_FILE set; using explicit --dev-seed."
    $signArgs += "--dev-seed"
}
cargo run --manifest-path (Join-Path $RootDir "src-tauri\Cargo.toml") --features dev-signing --bin sign_addons -- `
    @signArgs `
    (Join-Path $DistDir "lyrics-art") `
    (Join-Path $DistDir "metadata-enricher") `
    (Join-Path $DistDir "smart-playlists")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

foreach ($entry in $FirstPartyAddons) {
    $addonId = $entry.Id
    $wasmPath = Join-Path $DistDir "$addonId\plugin.wasm"
    $manifestPath = Join-Path $DistDir "$addonId\manifest.json"
    $actualSha = (Get-FileHash -Algorithm SHA256 -Path $wasmPath).Hash.ToLowerInvariant()
    $manifest = Get-Content -Raw -Path $manifestPath | ConvertFrom-Json
    $manifestSha = $manifest.sha256.ToLowerInvariant()
    $manifestSig = [string]$manifest.signature
    $manifestKeyId = [string]$manifest.signerKeyId

    if ($actualSha -ne $manifestSha) {
        Write-Error "ERROR: $addonId manifest.json sha256 ($manifestSha) != built wasm sha256 ($actualSha)."
        exit 1
    }
    if ([string]::IsNullOrWhiteSpace($manifestSig) -or $manifestSig -notmatch '^[0-9a-fA-F]{128}$') {
        Write-Error "ERROR: $addonId manifest.json is missing a valid 64-byte hex Ed25519 signature."
        exit 1
    }
    if ([string]::IsNullOrWhiteSpace($manifestKeyId)) {
        Write-Error "ERROR: $addonId manifest.json is missing signerKeyId."
        exit 1
    }
    Write-Host "OK: $addonId synced, signed ($manifestKeyId) & SHA-256 verified ($actualSha)"
}

$advSrc = Join-Path $AddonsDir "target\$Target\release\adversarial_fixture.wasm"
if (Test-Path $advSrc) {
    Copy-Item -Force $advSrc (Join-Path $AddonsDir "adversarial-fixture\plugin.wasm")
    Write-Host "OK: adversarial-fixture/plugin.wasm synced"
}
