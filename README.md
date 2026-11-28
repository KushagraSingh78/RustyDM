# RustyDM

An ultra-low-RAM, high-speed, 100% Rust download manager with a dark-first native desktop UI, headless daemon, and local JSON-RPC IPC bridge.

## Key Features

- **Zero-Merge Direct Disk I/O:** Pre-allocates files and writes chunks directly to byte offsets (`write_at` on Unix, `seek_write` on Windows) — no temporary `.part` files or 99% merge stalls.
- **Multi-Connection Range Engine with Dynamic Work Stealing:** Splits downloads across parallel HTTP Range workers; when a worker finishes early, it steals half of the slowest remaining segment (above `min_split_bytes`).
- **Flat Memory Ceiling:** Streams HTTP responses through fixed-size bounded reusable buffers (64 KiB per worker) regardless of file size.
- **Crash-Safe Resume:** Persists metadata and per-segment byte cursors atomically in `redb`, validating `ETag`, `Last-Modified`, and `Accept-Ranges` before resuming.
- **Rate Limiting & Resilient Backoff:** Per-download and global token-bucket rate limiters, plus exponential backoff on `429` (`Retry-After`) and transient network drops.
- **Integrity Verification:** Streaming `SHA-256`, `BLAKE3`, and `MD5` verification.
- **Zero Idle CPU:** Event-driven async engine and `iced` UI subscription (coalesced ~18 FPS updates during active transfers, 0% CPU when idle).
- **Optional Media Hooks:** Auto-detects `yt-dlp` and `ffmpeg` on `PATH` (never bundled) for web video and HLS/DASH (`.m3u8` / `.mpd`) streams.

## Workspace Architecture

- `crates/rustydm-core`: Async download engine, HTTP probing, dynamic segment coordinator, positioned file I/O, token-bucket limiter, checksum verifier, `redb` store, and optional `yt-dlp`/`ffmpeg` integration.
- `crates/rustydm-ipc`: Line-delimited JSON-RPC 2.0 server and client over Unix Domain Sockets (Linux/macOS) and Named Pipes (`\\.\pipe\rustydm` on Windows).
- `crates/rustydm-cli`: `rustydm` CLI client, headless daemon, `install-browser-hook` setup command, and `rustydm-native-host` Native Messaging host (`clap`).
- `crates/rustydm-gui`: GPU-accelerated native desktop UI (`iced`) with System Tray, Minimize-to-Tray, and OS-event-driven Clipboard Watcher.
- `extensions/browser`: Manifest V3 browser extension for Chromium (Chrome/Edge/Brave) and Firefox.

## Build & Run

### Prerequisites
- Rust toolchain (Edition 2021+)
- Optional for Video/Media streams: `yt-dlp` and `ffmpeg` available on `PATH`

### Build Release Binaries

```bash
cargo build --release
```

Release binaries are written to `target/release/rustydm` and `target/release/rustydm-gui` (with `lto = "thin"`, `codegen-units = 1`, `strip = true`).

### CLI Usage

Start the headless daemon:

```bash
cargo run -p rustydm-cli -- daemon --connections 8 --limit 25M
```

Queue downloads (automatically connects to a running daemon, or runs standalone):

```bash
cargo run -p rustydm-cli -- add https://example.com/archive.tar.gz \
  --connections 8 \
  --limit 10M \
  --output ./downloads \
  --checksum sha256:0123456789abcdef... \
  --header "Referer: https://example.com"
```

Manage active or queued downloads:

```bash
cargo run -p rustydm-cli -- list
cargo run -p rustydm-cli -- pause <DOWNLOAD_ID>
cargo run -p rustydm-cli -- resume <DOWNLOAD_ID>
cargo run -p rustydm-cli -- status <DOWNLOAD_ID>
cargo run -p rustydm-cli -- cancel <DOWNLOAD_ID>
```

Queue a web video or HLS/DASH stream (requires `yt-dlp` on `PATH`):

```bash
cargo run -p rustydm-cli -- add "https://example.com/live/master.m3u8" --media --output ./videos
```

### Desktop GUI (System Tray & Clipboard Watcher)

```bash
cargo run --release -p rustydm-gui
```

- **System Tray & Minimize-to-Tray:** Closing the window hides RustyDM to the system tray (keeping the embedded engine and `\\.\pipe\rustydm` IPC server alive with 0% idle CPU). Left-click the tray icon or choose **Show RustyDM** / **Add URL...** / **Quit** from its menu.
- **Clipboard Watcher:** Uses OS clipboard change events (`WM_CLIPBOARDUPDATE` on Windows) to pop open the Add-URL modal whenever you copy a direct download link (`.zip`, `.iso`, `.exe`, `.mp4`, etc.) or video/stream URL. Both features can be toggled in **Settings**.

### Browser Extension (Manifest V3) & Native Messaging Hook

The extension in `extensions/browser/` intercepts downloads (forwarding `Cookie`, `Referer`, and `User-Agent` to `\\.\pipe\rustydm` via `rustydm-native-host`) and sniffs `.m3u8` / `.mpd` video streams on active tabs.

1. Build the release binaries (`rustydm` and `rustydm-native-host`):
   ```bash
   cargo build --release -p rustydm-cli
   ```
2. Load `extensions/browser/` as an unpacked extension in `chrome://extensions` or `edge://extensions` (or `extensions/browser/manifest.firefox.json` via `about:debugging` in Firefox).
3. Register the Native Messaging host for Chrome, Edge, Brave, and Firefox:
   ```bash
   ./target/release/rustydm install-browser-hook --chrome-extension-id <YOUR_EXTENSION_ID>
   ```
   (Use `--dry-run` to preview the generated manifests and Windows `HKCU` registry keys, or `uninstall-browser-hook` to remove them.)

## Verification & Benchmarks

Run formatting, strict Clippy lints, and full unit + `axum` integration tests:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Inspect release binary footprint and runtime memory usage:

```bash
# Release binary sizes (Linux/macOS)
ls -lh target/release/rustydm target/release/rustydm-gui

# Release binary sizes (Windows PowerShell)
Get-Item target\release\rustydm.exe, target\release\rustydm-gui.exe | Select-Object Name, Length

# Benchmark a local download against the CLI
./target/release/rustydm add http://127.0.0.1:8080/large-file.bin --connections 8 --output ./downloads
```
