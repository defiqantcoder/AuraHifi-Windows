#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ADDONS_DIR="$ROOT_DIR/addons"
DIST_DIR="$ROOT_DIR/src-tauri/addons/dist"
TARGET="wasm32-unknown-unknown"

echo "[AuraHiFi] Building Wasm add-ons ($TARGET --release)..."
cargo build --manifest-path "$ADDONS_DIR/Cargo.toml" --target "$TARGET" --target-dir "$ADDONS_DIR/target" --release

# Build-to-dist mapping: crate_underscore_name:addon_dir_name
FIRST_PARTY_ADDONS=(
  "lyrics_art:lyrics-art"
  "metadata_enricher:metadata-enricher"
  "smart_playlists:smart-playlists"
)

for entry in "${FIRST_PARTY_ADDONS[@]}"; do
  crate_name="${entry%%:*}"
  addon_id="${entry##*:}"
  wasm_src="$ADDONS_DIR/target/$TARGET/release/${crate_name}.wasm"

  if [[ ! -f "$wasm_src" ]]; then
    echo "ERROR: Missing compiled Wasm binary: $wasm_src" >&2
    exit 1
  fi

  mkdir -p "$DIST_DIR/$addon_id"
  cp "$wasm_src" "$ADDONS_DIR/$addon_id/plugin.wasm"
  cp "$wasm_src" "$DIST_DIR/$addon_id/plugin.wasm"
  cp "$ADDONS_DIR/$addon_id/manifest.json" "$DIST_DIR/$addon_id/manifest.json"
done

echo "[AuraHiFi] Signing first-party add-on dist manifests..."
cargo run --manifest-path "$ROOT_DIR/src-tauri/Cargo.toml" --features dev-signing --bin sign_addons -- \
  "$DIST_DIR/lyrics-art" \
  "$DIST_DIR/metadata-enricher" \
  "$DIST_DIR/smart-playlists"

for entry in "${FIRST_PARTY_ADDONS[@]}"; do
  addon_id="${entry##*:}"
  actual_sha="$(sha256sum "$DIST_DIR/$addon_id/plugin.wasm" | awk '{print $1}')"
  manifest_sha="$(python3 -c "import json; print(json.load(open('$DIST_DIR/$addon_id/manifest.json'))['sha256'])")"
  if [[ "$actual_sha" != "$manifest_sha" ]]; then
    echo "ERROR: $addon_id manifest.json sha256 ($manifest_sha) != built wasm sha256 ($actual_sha)." >&2
    exit 1
  else
    echo "OK: $addon_id synced, signed & SHA-256 verified ($actual_sha)"
  fi
done

# Keep adversarial-fixture.wasm synced for security integration tests
adv_src="$ADDONS_DIR/target/$TARGET/release/adversarial_fixture.wasm"
if [[ -f "$adv_src" ]]; then
  cp "$adv_src" "$ADDONS_DIR/adversarial-fixture/plugin.wasm"
  echo "OK: adversarial-fixture/plugin.wasm synced"
fi
