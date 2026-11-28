use std::path::PathBuf;

use anyhow::Result;
use rustydm_core::browser::{
    build_manifests, detect_installed_browsers, integrate_browsers, resolve_native_host_binary,
    uninstall_browsers, BrowserKind,
};

#[derive(Debug, Clone)]
pub struct HookInstallOptions {
    pub host_path: Option<PathBuf>,
    pub chrome_extension_ids: Vec<String>,
    pub firefox_extension_ids: Vec<String>,
    pub detected_only: bool,
    pub dry_run: bool,
}

pub fn install_browser_hook(opts: &HookInstallOptions) -> Result<()> {
    let host_path = resolve_native_host_binary(opts.host_path.as_deref())?;
    let browsers: Vec<BrowserKind> = if opts.detected_only {
        let detected = detect_installed_browsers();
        if detected.is_empty() {
            println!("No supported browsers detected (Chrome, Edge, Brave, Firefox).");
            return Ok(());
        }
        for b in &detected {
            println!("Detected {} at {}", b.name, b.executable.display());
        }
        detected.into_iter().map(|b| b.kind).collect()
    } else {
        BrowserKind::ALL.to_vec()
    };

    if !host_path.exists() {
        println!(
            "Note: native host binary not yet present at {} (build with `cargo build --release -p rustydm-cli`)",
            host_path.display()
        );
    }

    if opts.dry_run {
        let (chromium_json, firefox_json, used_placeholder) = build_manifests(
            &host_path,
            &opts.chrome_extension_ids,
            &opts.firefox_extension_ids,
        )?;
        for b in &browsers {
            println!("[dry-run] Would integrate {}", b.display_name());
        }
        println!("[dry-run] Chromium manifest:\n{chromium_json}");
        println!("[dry-run] Firefox manifest:\n{firefox_json}");
        if used_placeholder {
            println!(
                "Tip: load `extensions/browser` in chrome://extensions or edge://extensions, then re-run with `--chrome-extension-id <YOUR_EXTENSION_ID>`."
            );
        }
        return Ok(());
    }

    let report = integrate_browsers(
        &browsers,
        &host_path,
        &opts.chrome_extension_ids,
        &opts.firefox_extension_ids,
    )?;

    for target in &report.registered_targets {
        println!("Registered {target}");
    }

    if report.used_placeholder_chrome_id {
        println!(
            "Tip: load `extensions/browser` in chrome://extensions or edge://extensions, then re-run with `--chrome-extension-id <YOUR_EXTENSION_ID>`."
        );
    }

    Ok(())
}

pub fn uninstall_browser_hook(dry_run: bool) -> Result<()> {
    if dry_run {
        for b in BrowserKind::ALL {
            println!(
                "[dry-run] Would remove integration for {}",
                b.display_name()
            );
        }
        return Ok(());
    }

    uninstall_browsers(&BrowserKind::ALL)?;
    println!("Removed RustyDM Native Messaging registration.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_install_succeeds_without_mutating_system() {
        let res = install_browser_hook(&HookInstallOptions {
            host_path: Some(PathBuf::from("rustydm-native-host.exe")),
            chrome_extension_ids: vec!["abcdefghijklmnopabcdefghijklmnop".to_string()],
            firefox_extension_ids: vec![],
            detected_only: false,
            dry_run: true,
        });
        assert!(res.is_ok());
    }
}
