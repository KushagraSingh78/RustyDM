use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;

pub const NATIVE_HOST_NAME: &str = "com.rustydm.native";
pub const DEFAULT_FIREFOX_EXTENSION_ID: &str = "rustydm@rustydm.local";
const PLACEHOLDER_CHROME_ORIGIN: &str = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/";

#[derive(Debug, Clone)]
pub struct HookInstallOptions {
    pub host_path: Option<PathBuf>,
    pub chrome_extension_ids: Vec<String>,
    pub firefox_extension_ids: Vec<String>,
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct ChromiumHostManifest<'a> {
    pub name: &'static str,
    pub description: &'static str,
    pub path: String,
    #[serde(rename = "type")]
    pub host_type: &'static str,
    pub allowed_origins: &'a [String],
}

#[derive(Debug, Serialize)]
pub struct FirefoxHostManifest<'a> {
    pub name: &'static str,
    pub description: &'static str,
    pub path: String,
    #[serde(rename = "type")]
    pub host_type: &'static str,
    pub allowed_extensions: &'a [String],
}

pub fn resolve_host_binary(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let current = std::env::current_exe().context("unable to resolve current executable path")?;
    let dir = current
        .parent()
        .ok_or_else(|| anyhow!("current executable has no parent directory"))?;
    #[cfg(windows)]
    let bin_name = "rustydm-native-host.exe";
    #[cfg(not(windows))]
    let bin_name = "rustydm-native-host";
    Ok(dir.join(bin_name))
}

pub fn normalize_chrome_origin(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let id = trimmed
        .strip_prefix("chrome-extension://")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(anyhow!(
            "invalid Chrome/Edge extension ID '{raw}' (expected alphanumeric extension ID)"
        ));
    }
    Ok(format!("chrome-extension://{id}/"))
}

pub fn build_manifests(
    host_path: &Path,
    chrome_ids: &[String],
    firefox_ids: &[String],
) -> Result<(String, String, bool)> {
    let used_placeholder = chrome_ids.is_empty();
    let origins: Vec<String> = if chrome_ids.is_empty() {
        vec![PLACEHOLDER_CHROME_ORIGIN.to_string()]
    } else {
        chrome_ids
            .iter()
            .map(|id| normalize_chrome_origin(id))
            .collect::<Result<Vec<_>>>()?
    };

    let ff_exts: Vec<String> = if firefox_ids.is_empty() {
        vec![DEFAULT_FIREFOX_EXTENSION_ID.to_string()]
    } else {
        firefox_ids.to_vec()
    };

    let host_str = host_path.to_string_lossy().into_owned();
    let chromium = ChromiumHostManifest {
        name: NATIVE_HOST_NAME,
        description: "RustyDM Native Messaging Host",
        path: host_str.clone(),
        host_type: "stdio",
        allowed_origins: &origins,
    };
    let firefox = FirefoxHostManifest {
        name: NATIVE_HOST_NAME,
        description: "RustyDM Native Messaging Host",
        path: host_str,
        host_type: "stdio",
        allowed_extensions: &ff_exts,
    };

    Ok((
        serde_json::to_string_pretty(&chromium)?,
        serde_json::to_string_pretty(&firefox)?,
        used_placeholder,
    ))
}

#[cfg(windows)]
const WINDOWS_CHROMIUM_KEYS: &[&str] = &[
    r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.rustydm.native",
    r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.rustydm.native",
    r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.rustydm.native",
];

#[cfg(windows)]
const WINDOWS_FIREFOX_KEY: &str = r"HKCU\Software\Mozilla\NativeMessagingHosts\com.rustydm.native";

pub fn install_browser_hook(opts: &HookInstallOptions) -> Result<()> {
    let host_path = resolve_host_binary(opts.host_path.as_deref())?;
    let (chromium_json, firefox_json, used_placeholder) = build_manifests(
        &host_path,
        &opts.chrome_extension_ids,
        &opts.firefox_extension_ids,
    )?;

    if !host_path.exists() {
        println!(
            "Note: native host binary not yet present at {} (build with `cargo build --release -p rustydm-cli`)",
            host_path.display()
        );
    }

    #[cfg(windows)]
    {
        let manifest_dir = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("rustydm")
            .join("native-messaging");
        let chromium_manifest = manifest_dir.join("com.rustydm.native.json");
        let firefox_manifest = manifest_dir.join("com.rustydm.native.firefox.json");

        if opts.dry_run {
            println!("[dry-run] Would write {}", chromium_manifest.display());
            println!("{chromium_json}");
            println!("[dry-run] Would write {}", firefox_manifest.display());
            println!("{firefox_json}");
            for key in WINDOWS_CHROMIUM_KEYS {
                println!(
                    "[dry-run] reg add {key} /ve /t REG_SZ /d {} /f",
                    chromium_manifest.display()
                );
            }
            println!(
                "[dry-run] reg add {WINDOWS_FIREFOX_KEY} /ve /t REG_SZ /d {} /f",
                firefox_manifest.display()
            );
        } else {
            std::fs::create_dir_all(&manifest_dir)?;
            std::fs::write(&chromium_manifest, &chromium_json)?;
            std::fs::write(&firefox_manifest, &firefox_json)?;

            for key in WINDOWS_CHROMIUM_KEYS {
                reg_set_default(key, &chromium_manifest)?;
                println!("Registered {key}");
            }
            reg_set_default(WINDOWS_FIREFOX_KEY, &firefox_manifest)?;
            println!("Registered {WINDOWS_FIREFOX_KEY}");
        }
    }

    #[cfg(not(windows))]
    {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("unable to locate home directory"))?;
        #[cfg(target_os = "macos")]
        let targets = [
            (
                home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts/com.rustydm.native.json"),
                &chromium_json,
            ),
            (
                home.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts/com.rustydm.native.json"),
                &chromium_json,
            ),
            (
                home.join("Library/Application Support/Mozilla/NativeMessagingHosts/com.rustydm.native.json"),
                &firefox_json,
            ),
        ];
        #[cfg(not(target_os = "macos"))]
        let targets = [
            (
                home.join(".config/google-chrome/NativeMessagingHosts/com.rustydm.native.json"),
                &chromium_json,
            ),
            (
                home.join(".config/chromium/NativeMessagingHosts/com.rustydm.native.json"),
                &chromium_json,
            ),
            (
                home.join(".config/microsoft-edge/NativeMessagingHosts/com.rustydm.native.json"),
                &chromium_json,
            ),
            (
                home.join(".mozilla/native-messaging-hosts/com.rustydm.native.json"),
                &firefox_json,
            ),
        ];

        for (path, content) in targets {
            if opts.dry_run {
                println!("[dry-run] Would write {}", path.display());
            } else {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, content)?;
                println!("Wrote {}", path.display());
            }
        }
    }

    if used_placeholder {
        println!(
            "Tip: load `extensions/browser` in chrome://extensions or edge://extensions, then re-run with `--chrome-extension-id <YOUR_EXTENSION_ID>`."
        );
    }

    Ok(())
}

pub fn uninstall_browser_hook(dry_run: bool) -> Result<()> {
    #[cfg(windows)]
    {
        let manifest_dir = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("rustydm")
            .join("native-messaging");
        let chromium_manifest = manifest_dir.join("com.rustydm.native.json");
        let firefox_manifest = manifest_dir.join("com.rustydm.native.firefox.json");

        for key in WINDOWS_CHROMIUM_KEYS
            .iter()
            .copied()
            .chain(std::iter::once(WINDOWS_FIREFOX_KEY))
        {
            if dry_run {
                println!("[dry-run] reg delete {key} /f");
            } else {
                let _ = reg_delete_key(key);
                println!("Removed {key}");
            }
        }

        for path in [chromium_manifest, firefox_manifest] {
            if dry_run {
                println!("[dry-run] Would remove {}", path.display());
            } else if path.exists() {
                std::fs::remove_file(&path)?;
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = dry_run;
        println!("Remove NativeMessagingHosts/com.rustydm.native.json files from your browser config directory.");
    }

    Ok(())
}

#[cfg(windows)]
fn reg_set_default(key: &str, manifest_path: &Path) -> Result<()> {
    let val = manifest_path.to_string_lossy().into_owned();
    let output = std::process::Command::new("reg.exe")
        .args(["add", key, "/ve", "/t", "REG_SZ", "/d", &val, "/f"])
        .output()
        .with_context(|| format!("failed to invoke reg.exe for {key}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("reg.exe add failed for {key}: {}", stderr.trim()));
    }
    Ok(())
}

#[cfg(windows)]
fn reg_delete_key(key: &str) -> Result<()> {
    let _ = std::process::Command::new("reg.exe")
        .args(["delete", key, "/f"])
        .output()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_chrome_extension_ids() {
        assert_eq!(
            normalize_chrome_origin("abcdefghijklmnopqrstuvwxyzabcdef").unwrap(),
            "chrome-extension://abcdefghijklmnopqrstuvwxyzabcdef/"
        );
        assert_eq!(
            normalize_chrome_origin("chrome-extension://abcdefghijklmnopqrstuvwxyzabcdef/")
                .unwrap(),
            "chrome-extension://abcdefghijklmnopqrstuvwxyzabcdef/"
        );
        assert!(normalize_chrome_origin("bad/id!").is_err());
    }

    #[test]
    fn builds_valid_chromium_and_firefox_manifests() {
        let (chrome, ff, used_placeholder) = build_manifests(
            Path::new(r"C:\Program Files\RustyDM\rustydm-native-host.exe"),
            &["abcdefghijklmnopabcdefghijklmnop".to_string()],
            &[],
        )
        .unwrap();

        assert!(!used_placeholder);
        let c_val: serde_json::Value = serde_json::from_str(&chrome).unwrap();
        assert_eq!(c_val["name"], "com.rustydm.native");
        assert_eq!(c_val["type"], "stdio");
        assert_eq!(
            c_val["allowed_origins"][0],
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
        );

        let f_val: serde_json::Value = serde_json::from_str(&ff).unwrap();
        assert_eq!(f_val["allowed_extensions"][0], DEFAULT_FIREFOX_EXTENSION_ID);
    }

    #[test]
    fn dry_run_install_succeeds_without_mutating_system() {
        let res = install_browser_hook(&HookInstallOptions {
            host_path: Some(PathBuf::from("rustydm-native-host.exe")),
            chrome_extension_ids: vec!["abcdefghijklmnopabcdefghijklmnop".to_string()],
            firefox_extension_ids: vec![],
            dry_run: true,
        });
        assert!(res.is_ok());
    }
}
