# AGENTS.md — RustyDM

## Mission
Build **RustyDM**, an ultra-lightweight, cutting-edge, 100% Rust download manager that matches or beats IDM in speed and features while keeping idle RAM under **15 MB** and active multi-stream RAM flat regardless of file size.

Everything prioritizes **speed, stability, and low resource overhead**. Zero Electron, zero WebViews, zero bloat.

---

## Architecture (Cargo Workspace)
Strictly decouple the engine from interfaces so RustyDM can run as a desktop app, CLI, or headless daemon:

- `crates/rustydm-core`: Async download engine, dynamic segment splitter, direct-offset disk writer, rate limiter, checksum verifier, and crash-safe state persistence.
- `crates/rustydm-ipc`: Lightweight local JSON-RPC over Unix Domain Sockets (Linux/macOS) and Named Pipes (Windows) for CLI, GUI, and browser extension communication.
- `crates/rustydm-cli`: Fast CLI client and headless daemon runner (`clap`).
- `crates/rustydm-gui`: Pure Rust, GPU-accelerated native desktop UI (`iced`) — minimal, modern, dark-first, zero animations that burn CPU when idle.

---

## Approved Tech Stack (Minimal Dependencies)
- **Async Runtime:** `tokio` (enable ONLY required features: `rt-multi-thread`, `macros`, `net`, `fs`, `sync`, `time`, `signal` — never `features = ["full"]`).
- **HTTP Client:** `reqwest` with `rustls-tls`, `http2`, `stream`, `gzip`, `brotli` (no OpenSSL dependency).
- **State Persistence:** `redb` (pure Rust, ACID, crash-safe embedded store for download metadata and chunk cursors).
- **Disk I/O:** Pre-allocated files + cross-platform positioned writes (`std::os::unix::fs::FileExt::write_at` / `std::os::windows::fs::FileExt::seek_write`) wrapped in `rustydm-core::io`. **Never** write temporary part files that require a merge step at 99%.
- **Hashing:** `sha2`, `blake3`, `md-5`.
- **GUI:** `iced` (native Rust, Elm-like architecture, reactive only on state changes).
- **Errors & Logging:** `thiserror` in library crates, `anyhow` in binaries, `tracing` + `tracing-subscriber` for structured logs.

---

## Hard Performance & Stability Rules
1. **Flat Memory Ceiling:** Stream sockets through fixed-size, bounded reusable byte buffers (e.g., 32–64 KB per worker). Never buffer whole chunks or files in RAM.
2. **Bounded Channels Only:** Use `tokio::sync::mpsc::channel` with explicit capacities for all backpressure. Never use `unbounded_channel` on data paths.
3. **Zero `unwrap()` / `expect()` in Production:** Handle every network drop, disk full error, permission failure, and malformed header gracefully. `unwrap()` is only permitted in `#[cfg(test)]`.
4. **Crash-Safe Resume:** Persist chunk byte cursors (`start`, `current`, `end`) atomically on interval and on pause/shutdown. Always validate `ETag` / `Last-Modified` / `Accept-Ranges` before resuming; fall back cleanly to single-stream if range requests are unsupported.
5. **Dynamic Work Stealing:** When a segment worker finishes early, split the largest remaining active segment in half and reassign it (above a minimum chunk threshold, e.g., 1 MB).
6. **Zero Idle CPU:** When no downloads are active, the engine and GUI must sleep completely (0% CPU polling loops are forbidden).

---

## Git & Verification Workflow
- **Small, Atomic Commits:** Commit after every working milestone using Conventional Commits (`feat(core): ...`, `fix(io): ...`, `perf(net): ...`, `test(core): ...`).
- **Mandatory Gates Before Every Commit:**
  1. `cargo fmt --all -- --check`
  2. `cargo clippy --workspace --all-targets -- -D warnings`
  3. `cargo test --workspace`
- **Integration Tests:** Use a local mock HTTP server (`axum` or `tiny_http` / `wiremock` in `dev-dependencies`) to test range requests, forced mid-download disconnects, corrupt ETags, `429` backoff, and byte-for-byte hash integrity.