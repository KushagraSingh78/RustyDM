use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::CoreError;

pub const NATIVE_HOST_NAME: &str = "com.rustydm.native";
pub const DEFAULT_FIREFOX_EXTENSION_ID: &str = "rustydm@rustydm.local";
pub const DEFAULT_CHROME_EXTENSION_ID: &str = "hblaknndboppecbmckdleaedfppgcnfo";
pub const DEFAULT_CHROME_ORIGIN: &str = "chrome-extension://hblaknndboppecbmckdleaedfppgcnfo/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrowserKind {
    Chrome,
    Edge,
    Brave,
    Firefox,
}

impl BrowserKind {
    pub const ALL: [Self; 4] = [Self::Chrome, Self::Edge, Self::Brave, Self::Firefox];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Chrome => "Google Chrome",
            Self::Edge => "Microsoft Edge",
            Self::Brave => "Brave",
            Self::Firefox => "Mozilla Firefox",
        }
    }

    pub fn is_firefox(self) -> bool {
        matches!(self, Self::Firefox)
    }

    #[cfg(windows)]
    pub fn windows_registry_key(self) -> &'static str {
        match self {
            Self::Chrome => r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.rustydm.native",
            Self::Edge => r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.rustydm.native",
            Self::Brave => {
                r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.rustydm.native"
            }
            Self::Firefox => r"HKCU\Software\Mozilla\NativeMessagingHosts\com.rustydm.native",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DetectedBrowser {
    pub kind: BrowserKind,
    pub name: String,
    pub executable: PathBuf,
    pub integrated: bool,
}

#[derive(Debug, Clone)]
pub struct IntegrationReport {
    pub registered_targets: Vec<String>,
    pub used_placeholder_chrome_id: bool,
    pub manifest_paths: Vec<PathBuf>,
}

#[derive(Debug, Serialize)]
struct ChromiumHostManifest<'a> {
    name: &'static str,
    description: &'static str,
    path: String,
    #[serde(rename = "type")]
    host_type: &'static str,
    allowed_origins: &'a [String],
}

#[derive(Debug, Serialize)]
struct FirefoxHostManifest<'a> {
    name: &'static str,
    description: &'static str,
    path: String,
    #[serde(rename = "type")]
    host_type: &'static str,
    allowed_extensions: &'a [String],
}

pub fn local_app_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg);
        }
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".local").join("share"))
            .unwrap_or_else(std::env::temp_dir)
    }
}

pub fn native_messaging_dir() -> PathBuf {
    local_app_data_dir()
        .join("rustydm")
        .join("native-messaging")
}

/// Resolves the `rustydm-native-host` binary next to the current binary or in the default install folder.
pub fn resolve_native_host_binary(explicit: Option<&Path>) -> Result<PathBuf, CoreError> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }

    #[cfg(windows)]
    let bin_name = "rustydm-native-host.exe";
    #[cfg(not(windows))]
    let bin_name = "rustydm-native-host";

    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }

    let installed = local_app_data_dir()
        .join("Programs")
        .join("RustyDM")
        .join(bin_name);
    if installed.is_file() {
        return Ok(installed);
    }

    let fallback = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(bin_name)))
        .unwrap_or(installed);
    Ok(fallback)
}

/// Locates the `extensions/browser` directory for easy loading in the browser.
pub fn find_extension_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            candidates.push(dir.join("extensions").join("browser"));
        }
    }
    candidates.push(
        local_app_data_dir()
            .join("Programs")
            .join("RustyDM")
            .join("extensions")
            .join("browser"),
    );
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("extensions").join("browser"));
    }

    candidates
        .into_iter()
        .find(|p| p.join("manifest.json").is_file())
}

pub fn normalize_chrome_origin(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    let id = trimmed
        .strip_prefix("chrome-extension://")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(CoreError::Other(format!(
            "invalid Chrome/Edge extension ID '{raw}' (expected alphanumeric extension ID)"
        )));
    }
    Ok(format!("chrome-extension://{id}/"))
}

pub fn build_manifests(
    host_path: &Path,
    chrome_ids: &[String],
    firefox_ids: &[String],
) -> Result<(String, String, bool), CoreError> {
    let mut origins = vec![DEFAULT_CHROME_ORIGIN.to_string()];
    for id in chrome_ids {
        let normalized = normalize_chrome_origin(id)?;
        if !origins.contains(&normalized) {
            origins.push(normalized);
        }
    }
    let used_placeholder = false;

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

    let chromium_json = serde_json::to_string_pretty(&chromium)
        .map_err(|e| CoreError::Other(format!("failed serializing Chromium manifest: {e}")))?;
    let firefox_json = serde_json::to_string_pretty(&firefox)
        .map_err(|e| CoreError::Other(format!("failed serializing Firefox manifest: {e}")))?;

    Ok((chromium_json, firefox_json, used_placeholder))
}

/// Detects browsers installed on the local machine and checks whether RustyDM's
/// Native Messaging host is currently registered for each one.
pub fn detect_installed_browsers() -> Vec<DetectedBrowser> {
    let mut found = Vec::new();
    for kind in BrowserKind::ALL {
        if let Some(executable) = detect_browser_executable(kind) {
            found.push(DetectedBrowser {
                kind,
                name: kind.display_name().to_string(),
                executable,
                integrated: is_browser_integrated(kind),
            });
        }
    }
    found
}

fn detect_browser_executable(kind: BrowserKind) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
        let pf86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

        let rel_paths: &[&str] = match kind {
            BrowserKind::Chrome => &[r"Google\Chrome\Application\chrome.exe"],
            BrowserKind::Edge => &[r"Microsoft\Edge\Application\msedge.exe"],
            BrowserKind::Brave => &[r"BraveSoftware\Brave-Browser\Application\brave.exe"],
            BrowserKind::Firefox => &[r"Mozilla Firefox\firefox.exe"],
        };

        for root in [pf, pf86, local].into_iter().flatten() {
            for rel in rel_paths {
                let candidate = root.join(rel);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        let bins: &[&str] = match kind {
            BrowserKind::Chrome => &["google-chrome", "google-chrome-stable", "chromium"],
            BrowserKind::Edge => &["microsoft-edge", "microsoft-edge-stable"],
            BrowserKind::Brave => &["brave-browser", "brave"],
            BrowserKind::Firefox => &["firefox"],
        };
        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            for bin in bins {
                let candidate = dir.join(bin);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

fn is_browser_integrated(kind: BrowserKind) -> bool {
    #[cfg(windows)]
    {
        let key = kind.windows_registry_key();
        let Ok(out) = std::process::Command::new("reg.exe")
            .args(["query", key, "/ve"])
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some((_, val)) = line.split_once("REG_SZ") {
                return Path::new(val.trim()).is_file();
            }
        }
        false
    }

    #[cfg(not(windows))]
    {
        unix_manifest_path(kind).is_some_and(|p| p.is_file())
    }
}

#[cfg(not(windows))]
fn unix_manifest_path(kind: BrowserKind) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    #[cfg(target_os = "macos")]
    let path = match kind {
        BrowserKind::Chrome => {
            home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts/com.rustydm.native.json")
        }
        BrowserKind::Edge => {
            home.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts/com.rustydm.native.json")
        }
        BrowserKind::Brave => {
            home.join("Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.rustydm.native.json")
        }
        BrowserKind::Firefox => {
            home.join("Library/Application Support/Mozilla/NativeMessagingHosts/com.rustydm.native.json")
        }
    };
    #[cfg(not(target_os = "macos"))]
    let path = match kind {
        BrowserKind::Chrome => {
            home.join(".config/google-chrome/NativeMessagingHosts/com.rustydm.native.json")
        }
        BrowserKind::Edge => {
            home.join(".config/microsoft-edge/NativeMessagingHosts/com.rustydm.native.json")
        }
        BrowserKind::Brave => home.join(
            ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.rustydm.native.json",
        ),
        BrowserKind::Firefox => {
            home.join(".mozilla/native-messaging-hosts/com.rustydm.native.json")
        }
    };
    Some(path)
}

pub fn integrate_browsers(
    browsers: &[BrowserKind],
    host_path: &Path,
    chrome_ids: &[String],
    firefox_ids: &[String],
) -> Result<IntegrationReport, CoreError> {
    let (chromium_json, firefox_json, used_placeholder) =
        build_manifests(host_path, chrome_ids, firefox_ids)?;

    let mut registered_targets = Vec::new();
    let mut manifest_paths = Vec::new();

    #[cfg(windows)]
    {
        let manifest_dir = native_messaging_dir();
        std::fs::create_dir_all(&manifest_dir)?;

        let chromium_manifest = manifest_dir.join("com.rustydm.native.json");
        let firefox_manifest = manifest_dir.join("com.rustydm.native.firefox.json");

        let need_chromium = browsers.iter().any(|b| !b.is_firefox());
        let need_firefox = browsers.iter().any(|b| b.is_firefox());

        if need_chromium {
            std::fs::write(&chromium_manifest, &chromium_json)?;
            manifest_paths.push(chromium_manifest.clone());
        }
        if need_firefox {
            std::fs::write(&firefox_manifest, &firefox_json)?;
            manifest_paths.push(firefox_manifest.clone());
        }

        for &browser in browsers {
            let key = browser.windows_registry_key();
            let target_manifest = if browser.is_firefox() {
                &firefox_manifest
            } else {
                &chromium_manifest
            };
            reg_set_default(key, target_manifest)?;
            registered_targets.push(key.to_string());
        }
    }

    #[cfg(not(windows))]
    {
        for &browser in browsers {
            if let Some(path) = unix_manifest_path(browser) {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let content = if browser.is_firefox() {
                    &firefox_json
                } else {
                    &chromium_json
                };
                std::fs::write(&path, content)?;
                registered_targets.push(path.display().to_string());
                manifest_paths.push(path);
            }
        }
    }

    Ok(IntegrationReport {
        registered_targets,
        used_placeholder_chrome_id: used_placeholder,
        manifest_paths,
    })
}

pub fn uninstall_browsers(browsers: &[BrowserKind]) -> Result<(), CoreError> {
    #[cfg(windows)]
    {
        for &browser in browsers {
            let key = browser.windows_registry_key();
            let _ = std::process::Command::new("reg.exe")
                .args(["delete", key, "/f"])
                .output();
        }
        let manifest_dir = native_messaging_dir();
        for name in ["com.rustydm.native.json", "com.rustydm.native.firefox.json"] {
            let path = manifest_dir.join(name);
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[cfg(not(windows))]
    {
        for &browser in browsers {
            if let Some(path) = unix_manifest_path(browser) {
                if path.exists() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    Ok(())
}

#[cfg(windows)]
fn reg_set_default(key: &str, manifest_path: &Path) -> Result<(), CoreError> {
    let val = manifest_path.to_string_lossy().into_owned();
    let output = std::process::Command::new("reg.exe")
        .args(["add", key, "/ve", "/t", "REG_SZ", "/d", &val, "/f"])
        .output()
        .map_err(|e| CoreError::Other(format!("failed to invoke reg.exe for {key}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CoreError::Other(format!(
            "reg.exe add failed for {key}: {}",
            stderr.trim()
        )));
    }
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
        let (default_chrome, _, used_placeholder_default) =
            build_manifests(Path::new("rustydm-native-host.exe"), &[], &[]).unwrap();
        assert!(!used_placeholder_default);
        let default_val: serde_json::Value = serde_json::from_str(&default_chrome).unwrap();
        assert_eq!(default_val["allowed_origins"][0], DEFAULT_CHROME_ORIGIN);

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
        assert_eq!(c_val["allowed_origins"][0], DEFAULT_CHROME_ORIGIN);
        assert_eq!(
            c_val["allowed_origins"][1],
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
        );

        let f_val: serde_json::Value = serde_json::from_str(&ff).unwrap();
        assert_eq!(f_val["allowed_extensions"][0], DEFAULT_FIREFOX_EXTENSION_ID);
    }

    #[test]
    fn browser_kind_display_names() {
        assert_eq!(BrowserKind::Chrome.display_name(), "Google Chrome");
        assert_eq!(BrowserKind::Edge.display_name(), "Microsoft Edge");
        assert_eq!(BrowserKind::Brave.display_name(), "Brave");
        assert_eq!(BrowserKind::Firefox.display_name(), "Mozilla Firefox");
    }
}
