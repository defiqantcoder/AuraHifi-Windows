//! Signs first-party Wasm add-on dist manifests with the AuraHiFi first-party Ed25519 key.

use std::path::PathBuf;

use aurahifi_lib::addons::verifier::{compute_sha256, first_party_signing_key, sign_addon};
use serde_json::Value;

fn sign_addon_dir(dir: &std::path::Path) -> Result<(), String> {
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
    let signature = sign_addon(&first_party_signing_key(), &id, &version, &sha256);

    let obj = manifest
        .as_object_mut()
        .ok_or_else(|| format!("Manifest {} is not a JSON object", manifest_path.display()))?;
    obj.insert("sha256".into(), Value::String(sha256.clone()));
    obj.insert("signature".into(), Value::String(signature));
    obj.insert(
        "signerKeyId".into(),
        Value::String("aurahifi-ed25519-2026".into()),
    );

    let formatted = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("Failed to serialize {}: {e}", manifest_path.display()))?;
    std::fs::write(&manifest_path, format!("{formatted}\n"))
        .map_err(|e| format!("Failed to write {}: {e}", manifest_path.display()))?;

    println!("Signed {id} v{version} (sha256: {sha256})");
    Ok(())
}

fn main() {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if args.is_empty() {
        eprintln!("Usage: sign_addons <dist_addon_dir>...");
        std::process::exit(1);
    }

    for dir in args {
        if let Err(err) = sign_addon_dir(&dir) {
            eprintln!("ERROR: {err}");
            std::process::exit(1);
        }
    }
}
