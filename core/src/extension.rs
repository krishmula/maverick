//! Puts the browser extension on disk and registers the relay with Chrome.

use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MANIFEST: &str = include_str!("../../extension/manifest.json");
const BACKGROUND: &str = include_str!("../../extension/background.js");

pub const NATIVE_HOST: &str = "dev.maverick.bridge";

/// Chrome derives an extension's id from the public key in its manifest.
pub fn extension_id() -> String {
    #[derive(Deserialize)]
    struct Manifest {
        key: String,
    }
    let manifest: Manifest = serde_json::from_str(MANIFEST).expect("extension/manifest.json has a key");
    let public_key = STANDARD.decode(manifest.key).expect("the manifest key is base64");
    Sha256::digest(public_key)[..16]
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .map(|nibble| char::from(b'a' + nibble))
        .collect()
}

/// The version of the extension this app ships.
pub fn version() -> String {
    #[derive(Deserialize)]
    struct Manifest {
        version: String,
    }
    let manifest: Manifest = serde_json::from_str(MANIFEST).expect("extension/manifest.json has a version");
    manifest.version
}

pub fn native_host_manifest(relay: &Path) -> Value {
    json!({
        "name": NATIVE_HOST,
        "description": "Connects Chrome to the Maverick app on this computer.",
        "path": relay,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{}/", extension_id())],
    })
}

const MACOS_BROWSER_DIRS: &[&str] = &[
    "Google/Chrome",
    "Google/Chrome Canary",
    "Arc/User Data",
    "BraveSoftware/Brave-Browser",
    "Vivaldi",
    "Microsoft Edge",
    "Chromium",
];

const LINUX_BROWSER_DIRS: &[&str] = &[
    "google-chrome",
    "google-chrome-unstable",
    "BraveSoftware/Brave-Browser",
    "vivaldi",
    "microsoft-edge",
    "chromium",
];

/// Returns the folder to load into Chrome or another Chromium browser as an unpacked extension.
/// Safe to run on every start: it rewrites a file only when its content changed.
pub fn install(relay: &Path) -> Result<PathBuf, String> {
    let extension_dir = crate::data_dir()
        .ok_or("This system has no application data directory.")?
        .join("extension");
    install_for_browsers(&extension_dir, &chromium_dirs(), relay)?;
    Ok(extension_dir)
}

pub fn install_for_browsers(extension_dir: &Path, browser_dirs: &[PathBuf], relay: &Path) -> Result<(), String> {
    write_extension_files(extension_dir)?;
    let existing: Vec<&PathBuf> = browser_dirs.iter().filter(|dir| dir.is_dir()).collect();
    if existing.is_empty() {
        return Err(
            "No Chromium browser profile folder was found (checked Chrome, Arc, Brave, Vivaldi, Edge, and Chromium)."
                .to_owned(),
        );
    }
    let host = serde_json::to_vec_pretty(&native_host_manifest(relay)).expect("the host manifest is plain JSON");
    let mut registered = 0usize;
    let mut errors = Vec::new();
    for dir in existing {
        match write_if_changed(
            &dir.join("NativeMessagingHosts").join(format!("{NATIVE_HOST}.json")),
            &host,
        ) {
            Ok(()) => registered += 1,
            Err(error) => errors.push(error),
        }
    }
    if registered > 0 { Ok(()) } else { Err(errors.join("; ")) }
}

pub fn install_into(extension_dir: &Path, hosts_dir: &Path, relay: &Path) -> Result<(), String> {
    write_extension_files(extension_dir)?;
    let host = serde_json::to_vec_pretty(&native_host_manifest(relay)).expect("the host manifest is plain JSON");
    write_if_changed(&hosts_dir.join(format!("{NATIVE_HOST}.json")), &host)
}

fn write_extension_files(extension_dir: &Path) -> Result<(), String> {
    write_if_changed(&extension_dir.join("manifest.json"), MANIFEST.as_bytes())?;
    write_if_changed(&extension_dir.join("background.js"), BACKGROUND.as_bytes())
}

fn chromium_dirs() -> Vec<PathBuf> {
    let (base, names) = if cfg!(target_os = "macos") {
        (dirs::data_dir(), MACOS_BROWSER_DIRS)
    } else {
        (dirs::config_dir(), LINUX_BROWSER_DIRS)
    };
    base.into_iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .collect()
}

fn write_if_changed(path: &Path, content: &[u8]) -> Result<(), String> {
    if fs::read(path).is_ok_and(|existing| existing == content) {
        return Ok(());
    }
    let describe = |error: std::io::Error| format!("Could not write {}: {error}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(describe)?;
    }
    fs::write(path, content).map_err(describe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_id_is_the_one_chrome_computes() {
        // Computed from the same key with openssl and shasum, not with this code.
        assert_eq!(extension_id(), "hgfmgkeplahclefhpnifbjeglojglnlp");
    }

    #[test]
    fn install_registers_the_relay_for_this_extension_only() {
        let scratch = tempfile::tempdir().unwrap();
        let extension_dir = scratch.path().join("extension");
        let hosts_dir = scratch.path().join("hosts");

        install_into(&extension_dir, &hosts_dir, Path::new("/opt/maverick")).unwrap();

        let host: Value =
            serde_json::from_slice(&fs::read(hosts_dir.join("dev.maverick.bridge.json")).unwrap()).unwrap();
        assert_eq!(
            host,
            json!({
                "name": "dev.maverick.bridge",
                "description": "Connects Chrome to the Maverick app on this computer.",
                "path": "/opt/maverick",
                "type": "stdio",
                "allowed_origins": ["chrome-extension://hgfmgkeplahclefhpnifbjeglojglnlp/"],
            })
        );
        assert_eq!(
            fs::read_to_string(extension_dir.join("manifest.json")).unwrap(),
            MANIFEST
        );
        assert_eq!(
            fs::read_to_string(extension_dir.join("background.js")).unwrap(),
            BACKGROUND
        );
    }

    #[test]
    fn install_for_browsers_writes_to_every_existing_browser_and_skips_missing_ones() {
        let scratch = tempfile::tempdir().unwrap();
        let extension_dir = scratch.path().join("extension");
        let chrome = scratch.path().join("Google/Chrome");
        let arc = scratch.path().join("Arc/User Data");
        let missing = scratch.path().join("Vivaldi");
        fs::create_dir_all(&chrome).unwrap();
        fs::create_dir_all(&arc).unwrap();

        install_for_browsers(
            &extension_dir,
            &[chrome.clone(), arc.clone(), missing.clone()],
            Path::new("/opt/maverick"),
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(extension_dir.join("manifest.json")).unwrap(),
            MANIFEST
        );
        assert_eq!(
            fs::read_to_string(extension_dir.join("background.js")).unwrap(),
            BACKGROUND
        );
        for dir in [&chrome, &arc] {
            let host_path = dir.join("NativeMessagingHosts/dev.maverick.bridge.json");
            let host: Value = serde_json::from_slice(&fs::read(host_path).unwrap()).unwrap();
            assert_eq!(host["name"], "dev.maverick.bridge");
            assert_eq!(host["path"], "/opt/maverick");
        }
        assert!(!missing.exists());
    }

    #[test]
    fn install_for_browsers_writes_extension_files_even_when_no_browser_exists() {
        let scratch = tempfile::tempdir().unwrap();
        let extension_dir = scratch.path().join("extension");
        let missing_chrome = scratch.path().join("Google/Chrome");
        let missing_arc = scratch.path().join("Arc/User Data");

        let error = install_for_browsers(
            &extension_dir,
            &[missing_chrome, missing_arc],
            Path::new("/opt/maverick"),
        )
        .unwrap_err();

        assert_eq!(
            fs::read_to_string(extension_dir.join("manifest.json")).unwrap(),
            MANIFEST
        );
        assert_eq!(
            fs::read_to_string(extension_dir.join("background.js")).unwrap(),
            BACKGROUND
        );
        for browser in ["Chrome", "Arc", "Brave", "Vivaldi", "Edge", "Chromium"] {
            assert!(error.contains(browser), "error should mention {browser}: {error}");
        }
    }

    #[test]
    fn install_for_browsers_skips_unwritable_browser_and_registers_others() {
        let scratch = tempfile::tempdir().unwrap();
        let extension_dir = scratch.path().join("extension");
        let broken = scratch.path().join("BrokenBrowser");
        let arc = scratch.path().join("Arc/User Data");
        fs::create_dir_all(&broken).unwrap();
        // A file where NativeMessagingHosts should be a directory makes writing fail.
        fs::write(broken.join("NativeMessagingHosts"), "not a directory").unwrap();
        fs::create_dir_all(&arc).unwrap();

        install_for_browsers(&extension_dir, &[broken, arc.clone()], Path::new("/opt/maverick")).unwrap();

        assert!(arc.join("NativeMessagingHosts/dev.maverick.bridge.json").exists());
    }
}
