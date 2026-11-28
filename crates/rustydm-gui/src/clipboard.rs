use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use arboard::Clipboard;
use clipboard_master::{CallbackResult, ClipboardHandler, Master};
use rustydm_core::{is_media_url, DownloadCategory};
use tokio::sync::mpsc;

const DIRECT_DOWNLOAD_EXTS: &[&str] = &[
    ".zip",
    ".tar.gz",
    ".tgz",
    ".tar.xz",
    ".tar.zst",
    ".tar.bz2",
    ".7z",
    ".rar",
    ".iso",
    ".img",
    ".exe",
    ".msi",
    ".dmg",
    ".pkg",
    ".deb",
    ".rpm",
    ".apk",
    ".appimage",
    ".mp4",
    ".mkv",
    ".webm",
    ".mov",
    ".avi",
    ".mp3",
    ".flac",
    ".wav",
    ".pdf",
    ".bin",
];

struct WatcherHandler {
    enabled: Arc<AtomicBool>,
    tx: mpsc::Sender<(String, DownloadCategory)>,
    clipboard: Option<Clipboard>,
    last_url: Option<String>,
}

impl ClipboardHandler for WatcherHandler {
    fn on_clipboard_change(&mut self) -> CallbackResult {
        if !self.enabled.load(Ordering::Relaxed) {
            return CallbackResult::Next;
        }

        if self.clipboard.is_none() {
            self.clipboard = Clipboard::new().ok();
        }
        let Some(cb) = self.clipboard.as_mut() else {
            return CallbackResult::Next;
        };

        let Ok(text) = cb.get_text() else {
            return CallbackResult::Next;
        };

        if let Some((url, category)) = classify_clipboard_url(&text) {
            if self.last_url.as_deref() != Some(url.as_str()) {
                self.last_url = Some(url.clone());
                let _ = self.tx.try_send((url, category));
            }
        }

        CallbackResult::Next
    }

    fn on_clipboard_error(&mut self, _error: io::Error) -> CallbackResult {
        CallbackResult::Next
    }
}

/// Spawns an OS-event-driven clipboard monitor (`WM_CLIPBOARDUPDATE` on Windows,
/// zero CPU when idle) and emits detected download/media URLs on a bounded channel.
pub fn start_clipboard_watcher(
    enabled: Arc<AtomicBool>,
) -> mpsc::Receiver<(String, DownloadCategory)> {
    let (tx, rx) = mpsc::channel(16);

    let _ = std::thread::Builder::new()
        .name("rustydm-clipboard".to_string())
        .spawn(move || {
            let handler = WatcherHandler {
                enabled,
                tx,
                clipboard: Clipboard::new().ok(),
                last_url: None,
            };
            if let Ok(mut master) = Master::new(handler) {
                let _ = master.run();
            }
        });

    rx
}

/// Returns `Some((url, category))` when `raw` is a clean single-line HTTP(S) URL
/// pointing to a media stream/platform or direct downloadable file extension.
pub fn classify_clipboard_url(raw: &str) -> Option<(String, DownloadCategory)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.contains(char::is_whitespace)
        || (!trimmed.starts_with("http://") && !trimmed.starts_with("https://"))
    {
        return None;
    }

    if is_media_url(trimmed) {
        return Some((trimmed.to_string(), DownloadCategory::VideoMedia));
    }

    let path_only = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();

    if DIRECT_DOWNLOAD_EXTS
        .iter()
        .any(|ext| path_only.ends_with(ext))
    {
        return Some((trimmed.to_string(), DownloadCategory::General));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_direct_and_media_clipboard_urls() {
        assert_eq!(
            classify_clipboard_url("  https://releases.example.com/ubuntu-24.04.iso?mirror=1  "),
            Some((
                "https://releases.example.com/ubuntu-24.04.iso?mirror=1".to_string(),
                DownloadCategory::General
            ))
        );
        assert_eq!(
            classify_clipboard_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            Some((
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
                DownloadCategory::VideoMedia
            ))
        );
        assert_eq!(
            classify_clipboard_url("https://cdn.example.com/live/master.m3u8"),
            Some((
                "https://cdn.example.com/live/master.m3u8".to_string(),
                DownloadCategory::VideoMedia
            ))
        );
        assert_eq!(classify_clipboard_url("https://example.com/about"), None);
        assert_eq!(classify_clipboard_url("not a url\nwith newline"), None);
    }
}
