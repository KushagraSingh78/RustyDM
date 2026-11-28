use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{broadcast, watch};
use url::Url;

use crate::engine::ControlSignal;
use crate::error::CoreError;
use crate::storage::DownloadStore;
use crate::types::{now_epoch_ms, DownloadRecord, DownloadStatus, ProgressEvent};

#[derive(Debug, Clone, Default)]
pub struct ExternalTools {
    pub yt_dlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
}

impl ExternalTools {
    /// Scans `PATH` for optional `yt-dlp` and `ffmpeg` binaries (never bundled).
    pub fn detect() -> Self {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        Self::detect_in_paths(std::env::split_paths(&path_var))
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

        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if cancel_flag.load(Ordering::SeqCst) {
                    let _ = child.kill();
                    let _ = child.wait();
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
            return Err(CoreError::Cancelled);
        }

        let status = child
            .wait()
            .map_err(|e| CoreError::Media(format!("failed waiting on yt-dlp: {e}")))?;
        if !status.success() {
            return Err(CoreError::Media(format!(
                "yt-dlp exited with status {status}"
            )));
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
