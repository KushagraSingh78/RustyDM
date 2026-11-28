use std::path::{Path, PathBuf};

use crate::browser::local_app_data_dir;
use crate::error::CoreError;

#[cfg(windows)]
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const WINDOWS_RUN_VALUE: &str = "RustyDM";

/// Formats the OS startup command string for launching RustyDM minimized to the system tray.
pub fn format_autostart_command(gui_exe: &Path) -> String {
    format!("\"{}\" --minimized", gui_exe.display())
}

/// Resolves the `rustydm-gui` binary path to register for autostart.
pub fn resolve_gui_binary(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }

    #[cfg(windows)]
    let bin_name = "rustydm-gui.exe";
    #[cfg(not(windows))]
    let bin_name = "rustydm-gui";

    if let Ok(current) = std::env::current_exe() {
        if current
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(bin_name))
        {
            return current;
        }
        if let Some(parent) = current.parent() {
            let sibling = parent.join(bin_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }

    local_app_data_dir()
        .join("Programs")
        .join("RustyDM")
        .join(bin_name)
}

/// Returns `true` if RustyDM is configured to launch automatically on user sign-in.
pub fn is_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        let Ok(out) = std::process::Command::new("reg.exe")
            .args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE])
            .output()
        else {
            return false;
        };
        out.status.success()
    }

    #[cfg(not(windows))]
    {
        linux_desktop_entry_path().is_some_and(|p| p.is_file())
    }
}

/// Enables or disables starting RustyDM automatically on user sign-in.
pub fn set_autostart(enabled: bool, gui_exe: Option<&Path>) -> Result<(), CoreError> {
    #[cfg(windows)]
    {
        if enabled {
            let resolved = resolve_gui_binary(gui_exe);
            let cmd_val = format_autostart_command(&resolved);
            let out = std::process::Command::new("reg.exe")
                .args([
                    "add",
                    WINDOWS_RUN_KEY,
                    "/v",
                    WINDOWS_RUN_VALUE,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &cmd_val,
                    "/f",
                ])
                .output()
                .map_err(|e| CoreError::Other(format!("failed running reg.exe: {e}")))?;

            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(CoreError::Other(format!(
                    "failed setting Windows startup key: {}",
                    stderr.trim()
                )));
            }
        } else {
            let _ = std::process::Command::new("reg.exe")
                .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
                .output();
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let Some(path) = linux_desktop_entry_path() else {
            return Err(CoreError::Other(
                "unable to locate autostart directory".to_string(),
            ));
        };
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let resolved = resolve_gui_binary(gui_exe);
            let content = format!(
                "[Desktop Entry]\nType=Application\nName=RustyDM\nExec={}\nTerminal=false\n",
                format_autostart_command(&resolved)
            );
            std::fs::write(&path, content)?;
        } else if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
}

#[cfg(not(windows))]
fn linux_desktop_entry_path() -> Option<PathBuf> {
    if let Some(cfg) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(cfg).join("autostart").join("rustydm.desktop"));
    }
    std::env::var_os("HOME").map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("autostart")
            .join("rustydm.desktop")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_autostart_command_with_quotes_and_flag() {
        let cmd = format_autostart_command(Path::new(r"C:\Program Files\RustyDM\rustydm-gui.exe"));
        assert_eq!(
            cmd,
            r#""C:\Program Files\RustyDM\rustydm-gui.exe" --minimized"#
        );
    }
}
