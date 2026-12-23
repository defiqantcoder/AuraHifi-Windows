//! Signs first-party Wasm add-on dist manifests with an Ed25519 signing key.
//!
//! Key loading order (release builds never embed a signing seed):
//! 1. `AURAHIFI_SIGNING_KEY_HEX` — 64-character hex string (32-byte Ed25519 seed).
//! 2. `AURAHIFI_SIGNING_KEY_FILE` — path to a file containing the 64-char hex seed or raw 32 bytes.
//! 3. With `--features dev-signing` AND explicit `--dev-seed` flag (for local/CI development only).

use std::path::PathBuf;

use aurahifi_lib::addons::verifier::{compute_sha256, sign_addon};
use ed25519_dalek::SigningKey;
use serde_json::Value;

fn parse_signing_key_hex(hex_str: &str, source_label: &str) -> Result<SigningKey, String> {
    let trimmed = hex_str.trim();
    let bytes = hex::decode(trimmed).map_err(|e| format!("Invalid hex in {source_label}: {e}"))?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| format!("{source_label} must decode to exactly 32 bytes (64 hex chars)"))?;
    Ok(SigningKey::from_bytes(&seed))
}

fn load_signing_key(use_dev_seed: bool) -> Result<(SigningKey, String), String> {
    let key_id = std::env::var("AURAHIFI_SIGNER_KEY_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "aurahifi-ed25519-2026".to_string());

    if let Ok(hex_key) = std::env::var("AURAHIFI_SIGNING_KEY_HEX") {
        if !hex_key.trim().is_empty() {
            let sk = parse_signing_key_hex(&hex_key, "AURAHIFI_SIGNING_KEY_HEX")?;
            return Ok((sk, key_id));
        }
    }

    if let Ok(key_file) = std::env::var("AURAHIFI_SIGNING_KEY_FILE") {
        let trimmed = key_file.trim();
        if !trimmed.is_empty() {
            let raw = std::fs::read(trimmed).map_err(|e| {
                format!("Failed to read AURAHIFI_SIGNING_KEY_FILE '{trimmed}': {e}")
            })?;
            let sk = if raw.len() == 32 {
                let mut seed = [0u8; 32];
                seed.copy_from_slice(&raw);
                SigningKey::from_bytes(&seed)
            } else {
                let text = std::str::from_utf8(&raw).map_err(|_| {
                    format!("AURAHIFI_SIGNING_KEY_FILE '{trimmed}' must be 32 raw bytes or 64 hex chars")
                })?;
                parse_signing_key_hex(text, "AURAHIFI_SIGNING_KEY_FILE")?
            };
            return Ok((sk, key_id));
        }
    }

    #[cfg(feature = "dev-signing")]
    if use_dev_seed {
        use sha2::{Digest, Sha256};
        eprintln!("[AuraHiFi][WARN] Signing add-ons with explicit --dev-seed (development only).");
        let seed_hash = Sha256::digest(b"aurahifi-first-party-addon-signer-v1-2026");
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&seed_hash);
        return Ok((SigningKey::from_bytes(&seed), key_id));
    }

    let _ = use_dev_seed;
    Err(
        "No signing key configured. Set AURAHIFI_SIGNING_KEY_HEX or AURAHIFI_SIGNING_KEY_FILE \
         (or pass --dev-seed when built with --features dev-signing)."
            .into(),
    )
}

fn sign_addon_dir(
    dir: &std::path::Path,
    signing_key: &SigningKey,
    key_id: &str,
) -> Result<(), String> {
    let wasm_path = dir.join("plugin.wasm");
    let manifest_path = dir.join("manifest.json");

    let wasm_bytes = std::fs::read(&wasm_path)
        .map_err(|e| format!("Failed to read {}: {e}", wasm_path.display()))?;
    let manifest_str = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to read {}: {e}", manifest_path.display()))?;

    let mut manifest: Value = serde_json::from_str(&manifest_str)
        .map_err(|e| format!("Failed to parse {}: {e}", manifest_path.display()))?;

    let id = manifest
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("Missing 'id' in {}", manifest_path.display()))?
        .to_string();
    let version = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("Missing 'version' in {}", manifest_path.display()))?
        .to_string();

    let sha256 = compute_sha256(&wasm_bytes);
    let signature = sign_addon(signing_key, &id, &version, &sha256);

    let obj = manifest
        .as_object_mut()
        .ok_or_else(|| format!("Manifest {} is not a JSON object", manifest_path.display()))?;
    obj.insert("sha256".into(), Value::String(sha256.clone()));
    obj.insert("signature".into(), Value::String(signature));
    obj.insert("signerKeyId".into(), Value::String(key_id.to_string()));

    let formatted = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize {}: {e}", manifest_path.display()))?;
    std::fs::write(&manifest_path, format!("{formatted}\n"))
        .map_err(|e| format!("Failed to write {}: {e}", manifest_path.display()))?;

    println!("Signed {id} v{version} with key '{key_id}' (sha256: {sha256})");
    Ok(())
}

fn main() {
    let mut use_dev_seed = false;
    let mut args = Vec::new();
    for arg in std::env::args_os().skip(1) {
        if arg == "--dev-seed" {
            use_dev_seed = true;
        } else {
            args.push(PathBuf::from(arg));
        }
    }

    if args.is_empty() {
        eprintln!("Usage: sign_addons [--dev-seed] <dist_addon_dir>...");
        std::process::exit(1);
    }

    let (signing_key, key_id) = match load_signing_key(use_dev_seed) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("ERROR: {err}");
            std::process::exit(1);
        }
    };

    for dir in args {
        if let Err(err) = sign_addon_dir(&dir, &signing_key, &key_id) {
            eprintln!("ERROR: {err}");
            std::process::exit(1);
        }
    }
}
