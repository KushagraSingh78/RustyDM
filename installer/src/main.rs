use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

const BIN_GUI: &[u8] = include_bytes!("../../target/release/rustydm-gui.exe");
const BIN_CLI: &[u8] = include_bytes!("../../target/release/rustydm.exe");
const BIN_HOST: &[u8] = include_bytes!("../../target/release/rustydm-native-host.exe");

const EXT_MANIFEST: &[u8] = include_bytes!("../../extensions/browser/manifest.json");
const EXT_MANIFEST_FF: &[u8] = include_bytes!("../../extensions/browser/manifest.firefox.json");
const EXT_BG: &[u8] = include_bytes!("../../extensions/browser/background.js");
const EXT_POPUP_HTML: &[u8] = include_bytes!("../../extensions/browser/popup.html");
const EXT_POPUP_CSS: &[u8] = include_bytes!("../../extensions/browser/popup.css");
const EXT_POPUP_JS: &[u8] = include_bytes!("../../extensions/browser/popup.js");
const EXT_ICON_16: &[u8] = include_bytes!("../../extensions/browser/icons/icon16.png");
const EXT_ICON_48: &[u8] = include_bytes!("../../extensions/browser/icons/icon48.png");
const EXT_ICON_128: &[u8] = include_bytes!("../../extensions/browser/icons/icon128.png");

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustyDM";
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const ENV_KEY: &str = r"HKCU\Environment";

struct SetupOptions {
    install_dir: PathBuf,
    dry_run: bool,
    no_launch: bool,
    silent: bool,
    start_with_windows: Option<bool>,
    integrate_browsers: Option<bool>,
    download_yt_dlp: Option<bool>,
    download_ffmpeg: Option<bool>,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("Setup failed: {err}");
        pause_if_interactive(false);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }

    let opts = parse_args(&args)?;
    let detected_browsers = detect_browsers();

    if !opts.silent {
        println!("RustyDM v{APP_VERSION} (x64) Setup");
        println!("Install directory: {}", opts.install_dir.display());
        if detected_browsers.is_empty() {
            println!("Detected browsers: none automatically found");
        } else {
            println!("Detected browsers: {}", detected_browsers.join(", "));
        }
    }

    let want_browsers = match opts.integrate_browsers {
        Some(v) => v,
        None if opts.silent || opts.dry_run => true,
        None => prompt_yes_no("Integrate detected browsers with RustyDM extension?", true),
    };

    let want_startup = match opts.start_with_windows {
        Some(v) => v,
        None if opts.silent || opts.dry_run => true,
        None => prompt_yes_no("Start RustyDM with Windows (minimized to tray)?", true),
    };

    let want_yt_dlp = match opts.download_yt_dlp {
        Some(v) => v,
        None if opts.silent || opts.dry_run => false,
        None => prompt_yes_no(
            "Download yt-dlp (for YouTube / HLS / DASH video streams)?",
            false,
        ),
    };

    let want_ffmpeg = match opts.download_ffmpeg {
        Some(v) => v,
        None if opts.silent || opts.dry_run => false,
        None => prompt_yes_no("Download ffmpeg (for stream muxing & merging)?", false),
    };

    if opts.dry_run {
        println!(
            "[dry-run] Would stop any running RustyDM processes (rustydm-gui.exe, rustydm.exe, rustydm-native-host.exe)"
        );
        println!(
            "[dry-run] Would extract rustydm-gui.exe ({} bytes)",
            BIN_GUI.len()
        );
        println!(
            "[dry-run] Would extract rustydm.exe ({} bytes)",
            BIN_CLI.len()
        );
        println!(
            "[dry-run] Would extract rustydm-native-host.exe ({} bytes)",
            BIN_HOST.len()
        );
        println!(
            "[dry-run] Would extract browser extension into {}",
            opts.install_dir
                .join("extensions")
                .join("browser")
                .display()
        );
        println!("[dry-run] Would write uninstall.cmd and register {UNINSTALL_KEY}");
        println!("[dry-run] Would append install directory to user PATH ({ENV_KEY})");
        println!("[dry-run] Would create Start Menu & Desktop shortcuts for rustydm-gui.exe");
        if want_startup {
            println!("[dry-run] Would register {RUN_KEY}\\RustyDM -> \"...\\rustydm-gui.exe\" --minimized");
        }
        if want_browsers {
            if detected_browsers.is_empty() {
                println!("[dry-run] Would run `rustydm.exe install-browser-hook`");
            } else {
                println!(
                    "[dry-run] Would run `rustydm.exe install-browser-hook --detected-only` for: {}",
                    detected_browsers.join(", ")
                );
            }
        }
        if want_yt_dlp {
            println!("[dry-run] Would run `rustydm.exe install-tools --yt-dlp`");
        }
        if want_ffmpeg {
            println!("[dry-run] Would run `rustydm.exe install-tools --ffmpeg`");
        }
        if !opts.no_launch {
            println!("[dry-run] Would launch rustydm-gui.exe");
        }
        return Ok(());
    }

    stop_running_rustydm(opts.silent);

    let ext_dir = opts.install_dir.join("extensions").join("browser");
    let ext_icons_dir = ext_dir.join("icons");
    fs::create_dir_all(&ext_icons_dir)
        .map_err(|e| format!("failed to create install directory: {e}"))?;

    write_file(&opts.install_dir.join("rustydm-gui.exe"), BIN_GUI)?;
    write_file(&opts.install_dir.join("rustydm.exe"), BIN_CLI)?;
    write_file(&opts.install_dir.join("rustydm-native-host.exe"), BIN_HOST)?;

    write_file(&ext_dir.join("manifest.json"), EXT_MANIFEST)?;
    write_file(&ext_dir.join("manifest.firefox.json"), EXT_MANIFEST_FF)?;
    write_file(&ext_dir.join("background.js"), EXT_BG)?;
    write_file(&ext_dir.join("popup.html"), EXT_POPUP_HTML)?;
    write_file(&ext_dir.join("popup.css"), EXT_POPUP_CSS)?;
    write_file(&ext_dir.join("popup.js"), EXT_POPUP_JS)?;
    write_file(&ext_icons_dir.join("icon16.png"), EXT_ICON_16)?;
    write_file(&ext_icons_dir.join("icon48.png"), EXT_ICON_48)?;
    write_file(&ext_icons_dir.join("icon128.png"), EXT_ICON_128)?;

    let uninstall_script = opts.install_dir.join("uninstall.cmd");
    write_uninstall_script(&uninstall_script, &opts.install_dir)?;
    register_uninstall_entry(&opts.install_dir, &uninstall_script)?;
    ensure_user_path(&opts.install_dir)?;
    create_shortcuts(&opts.install_dir)?;
    if want_startup {
        let gui_cmd = format!(
            "\"{}\" --minimized",
            opts.install_dir.join("rustydm-gui.exe").display()
        );
        reg_add_sz(RUN_KEY, "RustyDM", &gui_cmd)?;
    }

    let cli_exe = opts.install_dir.join("rustydm.exe");
    if want_browsers {
        let mut cmd = Command::new(&cli_exe);
        cmd.arg("install-browser-hook");
        if !detected_browsers.is_empty() {
            cmd.arg("--detected-only");
        }
        let hook_status = cmd
            .status()
            .map_err(|e| format!("failed to run install-browser-hook: {e}"))?;
        if !hook_status.success() && !opts.silent {
            eprintln!("Warning: install-browser-hook exited with {hook_status}");
        }
    }

    if want_yt_dlp || want_ffmpeg {
        let mut cmd = Command::new(&cli_exe);
        cmd.arg("install-tools");
        if want_yt_dlp {
            cmd.arg("--yt-dlp");
        }
        if want_ffmpeg {
            cmd.arg("--ffmpeg");
        }
        let tools_status = cmd
            .status()
            .map_err(|e| format!("failed to run install-tools: {e}"))?;
        if !tools_status.success() && !opts.silent {
            eprintln!("Warning: install-tools exited with {tools_status}");
        }
    }

    if !opts.silent {
        println!("\nRustyDM installed successfully!");
        println!("Browser extension folder: {}", ext_dir.display());
    }

    if !opts.no_launch {
        let gui_exe = opts.install_dir.join("rustydm-gui.exe");
        Command::new(&gui_exe)
            .spawn()
            .map_err(|e| format!("failed to launch RustyDM GUI: {e}"))?;
    }

    pause_if_interactive(opts.silent);
    Ok(())
}

fn detect_browsers() -> Vec<&'static str> {
    let roots = [
        env::var_os("ProgramFiles").map(PathBuf::from),
        env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        env::var_os("LOCALAPPDATA").map(PathBuf::from),
    ];
    let checks = [
        ("Google Chrome", r"Google\Chrome\Application\chrome.exe"),
        ("Microsoft Edge", r"Microsoft\Edge\Application\msedge.exe"),
        (
            "Brave",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
        ),
        ("Mozilla Firefox", r"Mozilla Firefox\firefox.exe"),
    ];

    let mut found = Vec::new();
    for (name, rel) in checks {
        let exists = roots.iter().flatten().any(|root| root.join(rel).is_file());
        if exists {
            found.push(name);
        }
    }
    found
}

fn prompt_yes_no(question: &str, default_yes: bool) -> bool {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    print!("{question} {hint} ");
    let _ = io::stdout().flush();
    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return default_yes;
    }
    let trimmed = input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return default_yes;
    }
    matches!(trimmed.as_str(), "y" | "yes")
}

fn parse_args(args: &[String]) -> Result<SetupOptions, String> {
    let mut install_dir = default_install_dir();
    let mut dry_run = false;
    let mut no_launch = false;
    let mut silent = false;
    let mut integrate_browsers = None;
    let mut start_with_windows = None;
    let mut download_yt_dlp = None;
    let mut download_ffmpeg = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--no-launch" => no_launch = true,
            "--silent" | "/S" | "/s" => silent = true,
            "--skip-browsers" => integrate_browsers = Some(false),
            "--integrate-browsers" => integrate_browsers = Some(true),
            "--start-with-windows" => start_with_windows = Some(true),
            "--no-start-with-windows" => start_with_windows = Some(false),
            "--download-yt-dlp" => download_yt_dlp = Some(true),
            "--download-ffmpeg" => download_ffmpeg = Some(true),
            "--download-tools" => {
                download_yt_dlp = Some(true);
                download_ffmpeg = Some(true);
            }
            "--dir" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--dir requires a path argument".to_string())?;
                install_dir = PathBuf::from(val);
            }
            other => {
                return Err(format!("unknown option '{other}' (run with --help)"));
            }
        }
        i += 1;
    }

    Ok(SetupOptions {
        install_dir,
        dry_run,
        no_launch,
        silent,
        start_with_windows,
        integrate_browsers,
        download_yt_dlp,
        download_ffmpeg,
    })
}

fn print_help() {
    println!("RustyDM v{APP_VERSION} x64 Windows Installer");
    println!();
    println!("Usage: RustyDM-{APP_VERSION}-x64-setup.exe [OPTIONS]");
    println!(
        "  --dir <PATH>             Custom install directory (default: %LOCALAPPDATA%\\Programs\\RustyDM)"
    );
    println!(
        "  --start-with-windows     Register RustyDM to start with Windows (minimized to tray)"
    );
    println!("  --no-start-with-windows  Do not register RustyDM for Windows startup");
    println!("  --integrate-browsers     Integrate detected browsers without prompting");
    println!("  --skip-browsers       Skip browser Native Messaging registration");
    println!("  --download-yt-dlp     Download yt-dlp without prompting");
    println!("  --download-ffmpeg     Download ffmpeg without prompting");
    println!("  --download-tools      Download both yt-dlp and ffmpeg without prompting");
    println!("  --no-launch           Do not launch RustyDM after installation");
    println!("  --silent              Non-interactive mode using defaults");
    println!("  --dry-run             Preview installation steps without modifying the system");
    println!("  -h, --help            Show this help message");
}

fn default_install_dir() -> PathBuf {
    if let Ok(local_app) = env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app).join("Programs").join("RustyDM");
    }
    PathBuf::from(r"C:\Program Files\RustyDM")
}

fn stop_running_rustydm(silent: bool) {
    let mut stopped_any = false;
    for proc_name in ["rustydm-gui.exe", "rustydm.exe", "rustydm-native-host.exe"] {
        if let Ok(output) = Command::new("taskkill.exe")
            .args(["/IM", proc_name, "/F"])
            .output()
        {
            if output.status.success() {
                stopped_any = true;
            }
        }
    }
    if stopped_any {
        if !silent {
            println!("Closed running RustyDM processes before updating...");
        }
        thread::sleep(Duration::from_millis(350));
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    const MAX_ATTEMPTS: usize = 12;
    for attempt in 0..MAX_ATTEMPTS {
        match fs::write(path, bytes) {
            Ok(()) => return Ok(()),
            Err(err)
                if attempt + 1 < MAX_ATTEMPTS
                    && (err.raw_os_error() == Some(32)
                        || err.kind() == io::ErrorKind::PermissionDenied) =>
            {
                thread::sleep(Duration::from_millis(150));
            }
            Err(err) => {
                return Err(format!("failed writing {}: {err}", path.display()));
            }
        }
    }
    Err(format!(
        "failed writing {}: timed out waiting for file lock",
        path.display()
    ))
}

fn write_uninstall_script(script_path: &Path, install_dir: &Path) -> Result<(), String> {
    let desktop_lnk = desktop_shortcut_path()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let start_menu_lnk = start_menu_shortcut_path()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    let script = format!(
        "@echo off\r\n\
         echo Uninstalling RustyDM...\r\n\
         taskkill /IM rustydm-gui.exe /F >nul 2>&1\r\n\
         taskkill /IM rustydm.exe /F >nul 2>&1\r\n\
         taskkill /IM rustydm-native-host.exe /F >nul 2>&1\r\n\
         \"{cli}\" uninstall-browser-hook >nul 2>&1\r\n\
         reg delete \"{RUN_KEY}\" /v RustyDM /f >nul 2>&1\r\n\
         reg delete \"{UNINSTALL_KEY}\" /f >nul 2>&1\r\n\
         if exist \"{desktop}\" del /q \"{desktop}\"\r\n\
         if exist \"{start_menu}\" del /q \"{start_menu}\"\r\n\
         echo RustyDM uninstalled. You may remove \"{dir}\" manually if files remain.\r\n",
        cli = install_dir.join("rustydm.exe").display(),
        desktop = desktop_lnk,
        start_menu = start_menu_lnk,
        dir = install_dir.display(),
    );

    fs::write(script_path, script.as_bytes())
        .map_err(|e| format!("failed writing {}: {e}", script_path.display()))
}

fn register_uninstall_entry(install_dir: &Path, uninstall_script: &Path) -> Result<(), String> {
    let gui_exe = install_dir.join("rustydm-gui.exe").display().to_string();
    let install_loc = install_dir.display().to_string();
    let uninstall_cmd = format!("cmd.exe /c \"{}\"", uninstall_script.display());

    reg_add_sz(UNINSTALL_KEY, "DisplayName", "RustyDM Download Manager")?;
    reg_add_sz(UNINSTALL_KEY, "DisplayVersion", APP_VERSION)?;
    reg_add_sz(UNINSTALL_KEY, "Publisher", "RustyDM")?;
    reg_add_sz(UNINSTALL_KEY, "InstallLocation", &install_loc)?;
    reg_add_sz(UNINSTALL_KEY, "DisplayIcon", &gui_exe)?;
    reg_add_sz(UNINSTALL_KEY, "UninstallString", &uninstall_cmd)?;
    Ok(())
}

fn reg_add_sz(key: &str, name: &str, value: &str) -> Result<(), String> {
    let out = Command::new("reg.exe")
        .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])
        .output()
        .map_err(|e| format!("failed to run reg.exe: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "reg.exe failed for {key}\\{name}: {}",
            stderr.trim()
        ));
    }
    Ok(())
}

fn ensure_user_path(install_dir: &Path) -> Result<(), String> {
    let target = install_dir.display().to_string();
    let query = Command::new("reg.exe")
        .args(["query", ENV_KEY, "/v", "Path"])
        .output()
        .map_err(|e| format!("failed to query user PATH: {e}"))?;

    let existing = if query.status.success() {
        parse_reg_query_value(&String::from_utf8_lossy(&query.stdout))
    } else {
        String::new()
    };

    if existing
        .split(';')
        .any(|entry| entry.trim().eq_ignore_ascii_case(&target))
    {
        return Ok(());
    }

    let updated = if existing.trim().is_empty() {
        target
    } else {
        format!("{};{}", existing.trim_end_matches(';'), target)
    };

    let out = Command::new("reg.exe")
        .args([
            "add",
            ENV_KEY,
            "/v",
            "Path",
            "/t",
            "REG_EXPAND_SZ",
            "/d",
            &updated,
            "/f",
        ])
        .output()
        .map_err(|e| format!("failed to update user PATH: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("failed updating user PATH: {}", stderr.trim()));
    }
    Ok(())
}

fn parse_reg_query_value(stdout: &str) -> String {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Path") {
            if let Some((_, rest)) = trimmed.split_once("REG_EXPAND_SZ") {
                return rest.trim().to_string();
            }
            if let Some((_, rest)) = trimmed.split_once("REG_SZ") {
                return rest.trim().to_string();
            }
        }
    }
    String::new()
}

fn create_shortcuts(install_dir: &Path) -> Result<(), String> {
    let gui_exe = install_dir.join("rustydm-gui.exe");
    let mut links = Vec::new();
    if let Some(p) = start_menu_shortcut_path() {
        links.push(p);
    }
    if let Some(p) = desktop_shortcut_path() {
        links.push(p);
    }

    for lnk in links {
        if let Some(parent) = lnk.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let gui_str = escape_ps(&gui_exe.display().to_string());
        let ps_script = format!(
            "$ws = New-Object -ComObject WScript.Shell; \
             $sc = $ws.CreateShortcut('{}'); \
             $sc.TargetPath = '{gui_str}'; \
             $sc.IconLocation = '{gui_str},0'; \
             $sc.WorkingDirectory = '{}'; \
             $sc.Description = 'RustyDM Download Manager'; \
             $sc.Save()",
            escape_ps(&lnk.display().to_string()),
            escape_ps(&install_dir.display().to_string()),
        );
        let _ = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &ps_script,
            ])
            .output();
    }
    Ok(())
}

fn escape_ps(input: &str) -> String {
    input.replace('\'', "''")
}

fn start_menu_shortcut_path() -> Option<PathBuf> {
    env::var_os("APPDATA").map(|appdata| {
        PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("RustyDM.lnk")
    })
}

fn desktop_shortcut_path() -> Option<PathBuf> {
    env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join("Desktop").join("RustyDM.lnk"))
}

fn pause_if_interactive(silent: bool) {
    if silent {
        return;
    }
    if env::args().len() <= 1 {
        print!("Press Enter to close...");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let _ = io::stdin().read_line(&mut line);
    }
}
