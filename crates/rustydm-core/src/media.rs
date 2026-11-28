use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures_util::StreamExt;
use tokio::sync::{broadcast, watch};
use url::Url;

use crate::browser::local_app_data_dir;
use crate::engine::ControlSignal;
use crate::error::CoreError;
use crate::storage::DownloadStore;
use crate::types::{now_epoch_ms, DownloadRecord, DownloadStatus, ProgressEvent};

#[cfg(windows)]
const YT_DLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
#[cfg(target_os = "macos")]
const YT_DLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos";
#[cfg(all(not(windows), not(target_os = "macos")))]
const YT_DLP_URL: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp";

#[cfg(windows)]
const FFMPEG_WINDOWS_ZIP_URL: &str =
    "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";

/// Directory where RustyDM stores optional on-demand downloaded tools (`yt-dlp`, `ffmpeg`).
pub fn managed_tools_dir() -> PathBuf {
    local_app_data_dir().join("rustydm").join("bin")
}

#[derive(Debug, Clone, Default)]
pub struct ExternalTools {
    pub yt_dlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
}

impl ExternalTools {
    /// Scans RustyDM's managed tools directory first, then `PATH`, for `yt-dlp` and `ffmpeg`.
    pub fn detect() -> Self {
        let mut search_dirs = vec![managed_tools_dir()];
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        search_dirs.extend(std::env::split_paths(&path_var));
        Self::detect_in_paths(search_dirs)
    }

    pub fn detect_in_paths<I>(paths: I) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let dirs: Vec<PathBuf> = paths.into_iter().collect();
        Self {
            yt_dlp: find_in_dirs(&dirs, "yt-dlp"),
            ffmpeg: find_in_dirs(&dirs, "ffmpeg"),
        }
    }
}

/// Downloads the official `yt-dlp` binary into `dest_dir` (defaults to `managed_tools_dir()`).
pub async fn download_yt_dlp(dest_dir: Option<&Path>) -> Result<PathBuf, CoreError> {
    let target_dir = dest_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(managed_tools_dir);
    tokio::fs::create_dir_all(&target_dir).await?;

    #[cfg(windows)]
    let bin_name = "yt-dlp.exe";
    #[cfg(not(windows))]
    let bin_name = "yt-dlp";

    let final_path = target_dir.join(bin_name);
    let tmp_path = target_dir.join(format!("{bin_name}.download.tmp"));

    stream_url_to_file(YT_DLP_URL, &tmp_path).await?;
    make_executable_if_unix(&tmp_path)?;
    tokio::fs::rename(&tmp_path, &final_path).await?;

    Ok(final_path)
}

/// Downloads and extracts `ffmpeg` into `dest_dir` (defaults to `managed_tools_dir()`).
pub async fn download_ffmpeg(dest_dir: Option<&Path>) -> Result<PathBuf, CoreError> {
    let target_dir = dest_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(managed_tools_dir);
    tokio::fs::create_dir_all(&target_dir).await?;

    #[cfg(windows)]
    {
        let zip_path = target_dir.join("ffmpeg-release-essentials.tmp.zip");
        let extract_dir = target_dir.join("ffmpeg-extract-tmp");
        if extract_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&extract_dir).await;
        }

        stream_url_to_file(FFMPEG_WINDOWS_ZIP_URL, &zip_path).await?;

        let zip_clone = zip_path.clone();
        let extract_clone = extract_dir.clone();
        let target_clone = target_dir.clone();

        let result = tokio::task::spawn_blocking(move || -> Result<PathBuf, CoreError> {
            let ps_script = format!(
                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                zip_clone.display().to_string().replace('\'', "''"),
                extract_clone.display().to_string().replace('\'', "''"),
            );
            let output = Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    &ps_script,
                ])
                .output()
                .map_err(|e| CoreError::Media(format!("failed launching Expand-Archive: {e}")))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(CoreError::Media(format!(
                    "failed extracting ffmpeg archive: {}",
                    stderr.trim()
                )));
            }

            let ffmpeg_src =
                find_file_recursive(&extract_clone, "ffmpeg.exe").ok_or_else(|| {
                    CoreError::Media("ffmpeg.exe not found inside downloaded archive".to_string())
                })?;
            let ffmpeg_dst = target_clone.join("ffmpeg.exe");
            std::fs::copy(&ffmpeg_src, &ffmpeg_dst)?;

            if let Some(ffprobe_src) = find_file_recursive(&extract_clone, "ffprobe.exe") {
                let _ = std::fs::copy(&ffprobe_src, target_clone.join("ffprobe.exe"));
            }

            Ok(ffmpeg_dst)
        })
        .await
        .map_err(|e| CoreError::Media(format!("ffmpeg extraction task panicked: {e}")))?;

        let _ = tokio::fs::remove_file(&zip_path).await;
        let _ = tokio::fs::remove_dir_all(&extract_dir).await;
        result
    }

    #[cfg(not(windows))]
    {
        let _ = target_dir;
        Err(CoreError::Media(
            "Automatic ffmpeg binary download is currently supported on Windows; install ffmpeg via your OS package manager (e.g. brew install ffmpeg or apt install ffmpeg)".to_string(),
        ))
    }
}

#[cfg(windows)]
fn find_file_recursive(root: &Path, filename: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, filename) {
                return Some(found);
            }
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(filename))
        {
            return Some(path);
        }
    }
    None
}

async fn stream_url_to_file(url: &str, dest: &Path) -> Result<(), CoreError> {
    let client = reqwest::Client::builder()
        .user_agent("RustyDM/0.1")
        .connect_timeout(std::time::Duration::from_secs(20))
        .build()?;
    let resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: format!("failed downloading tool from {url}"),
        });
    }

    let mut file = std::fs::File::create(dest)?;
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::with_capacity(65_536);

    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        let mut slice = bytes.as_ref();
        while !slice.is_empty() {
            let space = 65_536usize.saturating_sub(buf.len());
            let take = slice.len().min(space);
            buf.extend_from_slice(&slice[..take]);
            slice = &slice[take..];
            if buf.len() >= 65_536 {
                file.write_all(&buf)?;
                buf.clear();
            }
        }
    }
    if !buf.is_empty() {
        file.write_all(&buf)?;
    }
    file.sync_all()?;
    Ok(())
}

fn make_executable_if_unix(_path: &Path) -> Result<(), CoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(_path)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(_path, perms)?;
    }
    Ok(())
}

fn find_in_dirs(dirs: &[PathBuf], bin_name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let candidates = [format!("{bin_name}.exe"), bin_name.to_string()];
    #[cfg(not(windows))]
    let candidates = [bin_name.to_string()];

    for dir in dirs {
        for cand in &candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

/// Returns `true` when `url` points to an HLS/DASH manifest or a known web video platform.
pub fn is_media_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };

    let path_lower = parsed.path().to_ascii_lowercase();
    if path_lower.ends_with(".m3u8") || path_lower.ends_with(".mpd") {
        return true;
    }

    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    const MEDIA_HOSTS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "vimeo.com",
        "twitch.tv",
        "dailymotion.com",
        "tiktok.com",
        "soundcloud.com",
    ];
    MEDIA_HOSTS
        .iter()
        .any(|domain| host_lower == *domain || host_lower.ends_with(&format!(".{domain}")))
}

#[derive(Debug, Clone, PartialEq)]
pub struct YtDlpProgress {
    pub percent: f64,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: Option<u64>,
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
}

/// Parses a `yt-dlp --newline` progress line, e.g.:
/// `[download]  45.2% of  120.50MiB at    3.45MiB/s ETA 00:18`
pub fn parse_yt_dlp_progress_line(line: &str) -> Option<YtDlpProgress> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("[download]")?.trim();
    let pct_end = rest.find('%')?;
    let percent: f64 = rest[..pct_end].trim().parse().ok()?;

    let mut total_bytes = None;
    if let Some(of_idx) = rest.find(" of ") {
        let after_of = rest[of_idx + 4..].trim_start();
        let size_token = after_of
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches('~');
        total_bytes = parse_human_size(size_token);
    }

    let mut speed_bps = 0u64;
    if let Some(at_idx) = rest.find(" at ") {
        let after_at = rest[at_idx + 4..].trim_start();
        let speed_token = after_at.split_whitespace().next().unwrap_or("");
        let speed_clean = speed_token.trim_end_matches("/s");
        if let Some(bps) = parse_human_size(speed_clean) {
            speed_bps = bps;
        }
    }

    let mut eta_seconds = None;
    if let Some(eta_idx) = rest.find(" ETA ") {
        let after_eta = rest[eta_idx + 5..].trim_start();
        let eta_token = after_eta.split_whitespace().next().unwrap_or("");
        eta_seconds = parse_eta_hms(eta_token);
    }

    let downloaded_bytes = total_bytes.map(|t| ((t as f64) * (percent / 100.0)).round() as u64);

    Some(YtDlpProgress {
        percent,
        total_bytes,
        downloaded_bytes,
        speed_bps,
        eta_seconds,
    })
}

fn parse_human_size(token: &str) -> Option<u64> {
    let t = token.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("unknown") || t == "N/A" {
        return None;
    }
    let idx = t.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let num: f64 = t[..idx].parse().ok()?;
    let unit = t[idx..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((num * mult) as u64)
}

fn parse_eta_hms(token: &str) -> Option<u64> {
    let parts: Vec<&str> = token.trim().split(':').collect();
    match parts.len() {
        2 => {
            let m: u64 = parts[0].parse().ok()?;
            let s: u64 = parts[1].parse().ok()?;
            Some(m * 60 + s)
        }
        3 => {
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            let s: u64 = parts[2].parse().ok()?;
            Some(h * 3600 + m * 60 + s)
        }
        _ => None,
    }
}

fn parse_destination_line(line: &str) -> Option<PathBuf> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("[download] Destination:") {
        let p = rest.trim();
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    if let Some(rest) = trimmed.strip_prefix("[Merger] Merging formats into \"") {
        let p = rest.trim_end_matches('"');
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    None
}

pub(crate) async fn download_with_yt_dlp(
    tools: &ExternalTools,
    record: &mut DownloadRecord,
    store: Arc<DownloadStore>,
    events_tx: broadcast::Sender<ProgressEvent>,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<(), CoreError> {
    let Some(yt_dlp_bin) = tools.yt_dlp.clone() else {
        return Err(CoreError::Media(
            "yt-dlp was not found on PATH; install yt-dlp (and optionally ffmpeg) to download media streams".to_string(),
        ));
    };

    tokio::fs::create_dir_all(&record.output_dir).await?;

    let mut cmd = Command::new(&yt_dlp_bin);
    cmd.arg("--newline").arg("--no-color").arg("--no-part");

    if let Some(ffmpeg_path) = &tools.ffmpeg {
        if let Some(parent) = ffmpeg_path.parent() {
            cmd.arg("--ffmpeg-location").arg(parent);
        }
    }

    if let Some(limit_bps) = record.speed_limit_bps {
        cmd.arg("--limit-rate").arg(limit_bps.to_string());
    }

    for (k, v) in &record.headers {
        cmd.arg("--add-header").arg(format!("{k}:{v}"));
    }

    let output_template = if record.explicit_filename {
        record.output_path.to_string_lossy().into_owned()
    } else {
        record
            .output_dir
            .join("%(title)s.%(ext)s")
            .to_string_lossy()
            .into_owned()
    };

    cmd.arg("-o").arg(output_template).arg(&record.url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    record.status = DownloadStatus::Downloading;
    record.updated_at_epoch_ms = now_epoch_ms();
    store.upsert(record)?;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_clone = Arc::clone(&cancel_flag);
    let mut ctrl_watch = control_rx.clone();
    let watcher = tokio::spawn(async move {
        loop {
            if *ctrl_watch.borrow() != ControlSignal::Run {
                cancel_clone.store(true, Ordering::SeqCst);
                break;
            }
            if ctrl_watch.changed().await.is_err() {
                break;
            }
        }
    });

    let rec_snapshot = record.clone();
    let store_clone = Arc::clone(&store);
    let tx_clone = events_tx.clone();

    let res = tokio::task::spawn_blocking(move || -> Result<DownloadRecord, CoreError> {
        let mut child = cmd
            .spawn()
            .map_err(|e| CoreError::Media(format!("failed to spawn yt-dlp: {e}")))?;
        let mut rec = rec_snapshot;

        // Drain stderr concurrently so verbose warnings never fill the pipe buffer and deadlock.
        let stderr_handle = child.stderr.take().map(|stderr| {
            std::thread::spawn(move || {
                let mut last_err = String::new();
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        last_err = trimmed.to_string();
                    }
                }
                last_err
            })
        });

        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if cancel_flag.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(CoreError::Cancelled);
                }
                let Ok(line) = line else {
                    break;
                };

                if let Some(dest) = parse_destination_line(&line) {
                    if let Some(fname) = dest.file_name().and_then(|n| n.to_str()) {
                        rec.filename = fname.to_string();
                    }
                    rec.output_path = dest;
                    let _ = store_clone.upsert(&rec);
                }

                if let Some(prog) = parse_yt_dlp_progress_line(&line) {
                    if let Some(t) = prog.total_bytes {
                        rec.total_size = Some(t);
                    }
                    if let Some(d) = prog.downloaded_bytes {
                        rec.downloaded_bytes = d;
                    }
                    let _ = tx_clone.send(ProgressEvent {
                        id: rec.id,
                        status: DownloadStatus::Downloading,
                        downloaded_bytes: rec.downloaded_bytes,
                        total_size: rec.total_size,
                        speed_bps: prog.speed_bps,
                        eta_seconds: prog.eta_seconds,
                        segments: Vec::new(),
                    });
                }
            }
        }

        if cancel_flag.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            return Err(CoreError::Cancelled);
        }

        let status = child
            .wait()
            .map_err(|e| CoreError::Media(format!("failed waiting on yt-dlp: {e}")))?;
        let stderr_tail = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let detail = if stderr_tail.is_empty() {
                format!("yt-dlp exited with status {status}")
            } else {
                format!("yt-dlp exited with status {status}: {stderr_tail}")
            };
            return Err(CoreError::Media(detail));
        }

        if let Ok(meta) = std::fs::metadata(&rec.output_path) {
            rec.total_size = Some(meta.len());
            rec.downloaded_bytes = meta.len();
        }
        Ok(rec)
    })
    .await
    .map_err(|e| CoreError::Media(format!("yt-dlp worker panicked: {e}")))??;

    watcher.abort();
    *record = res;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn detects_media_urls() {
        assert!(is_media_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_media_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(is_media_url(
            "https://cdn.example.com/live/stream.m3u8?token=1"
        ));
        assert!(is_media_url("https://cdn.example.com/dash/manifest.mpd"));
        assert!(!is_media_url("https://releases.ubuntu.com/ubuntu.iso"));
    }

    #[test]
    fn parses_yt_dlp_progress_output() {
        let p =
            parse_yt_dlp_progress_line("[download]  50.0% of  100.00MiB at    2.50MiB/s ETA 00:20")
                .unwrap();
        assert!((p.percent - 50.0).abs() < 0.01);
        assert_eq!(p.total_bytes, Some(100 * 1024 * 1024));
        assert_eq!(p.downloaded_bytes, Some(50 * 1024 * 1024));
        assert_eq!(p.speed_bps, (2.5 * 1024.0 * 1024.0) as u64);
        assert_eq!(p.eta_seconds, Some(20));
    }

    #[test]
    fn detects_tools_in_custom_path() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let name = "yt-dlp.exe";
        #[cfg(not(windows))]
        let name = "yt-dlp";

        File::create(tmp.path().join(name)).unwrap();
        let tools = ExternalTools::detect_in_paths([tmp.path().to_path_buf()]);
        assert!(tools.yt_dlp.is_some());
        assert!(tools.ffmpeg.is_none());
    }
}
