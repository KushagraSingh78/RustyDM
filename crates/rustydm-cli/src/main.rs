mod browser_hook;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use rustydm_core::{
    download_ffmpeg, download_yt_dlp, managed_tools_dir, ChecksumSpec, DownloadCategory,
    DownloadEngine, DownloadId, DownloadRecord, DownloadRequest, DownloadStatus, EngineConfig,
    ExternalTools,
};
use rustydm_ipc::protocol::AddParams;
use rustydm_ipc::{default_endpoint, IpcClient, IpcServer};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "rustydm",
    version,
    about = "Ultra-low-RAM pure Rust download manager"
)]
struct Cli {
    /// Local IPC endpoint (Unix socket path or Windows named pipe)
    #[arg(long, global = true)]
    endpoint: Option<String>,

    /// Path to redb state database (used by daemon or standalone fallback)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run headless download daemon with local IPC server
    Daemon {
        /// Default number of connections per download
        #[arg(long, default_value_t = 8)]
        connections: u8,

        /// Global speed limit (e.g. 10M, 500K, 1048576)
        #[arg(long)]
        limit: Option<String>,
    },

    /// Add a new download URL
    Add {
        /// URL to download
        url: String,

        /// Number of parallel range connections (1-32)
        #[arg(short = 'c', long)]
        connections: Option<u8>,

        /// Per-download speed limit (e.g. 5M, 512K)
        #[arg(short = 'l', long)]
        limit: Option<String>,

        /// Output directory or destination file path
        #[arg(short = 'o', long)]
        output: Option<PathBuf>,

        /// Expected checksum (<algo>:<hex>, e.g. sha256:...)
        #[arg(long)]
        checksum: Option<String>,

        /// Custom HTTP header in 'Key: Value' format (repeatable)
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,

        /// Mark download as Video/Media
        #[arg(long)]
        media: bool,

        /// Queue download without waiting for completion
        #[arg(long)]
        no_wait: bool,
    },

    /// Pause an active download
    Pause { id: DownloadId },

    /// Resume a paused or failed download
    Resume { id: DownloadId },

    /// Cancel a download
    Cancel { id: DownloadId },

    /// List all downloads
    List {
        #[arg(long)]
        json: bool,
    },

    /// Show detailed status for a download
    Status {
        id: DownloadId,
        #[arg(long)]
        json: bool,
    },

    /// Register Native Messaging manifests/registry keys for Chrome, Edge, Brave, and Firefox
    InstallBrowserHook {
        /// Explicit path to rustydm-native-host binary
        #[arg(long)]
        host_path: Option<PathBuf>,

        /// Chromium/Chrome/Edge extension ID (repeatable)
        #[arg(long = "chrome-extension-id")]
        chrome_extension_ids: Vec<String>,

        /// Firefox extension ID (repeatable, defaults to rustydm@rustydm.local)
        #[arg(long = "firefox-extension-id")]
        firefox_extension_ids: Vec<String>,

        /// Only integrate browsers detected on this system
        #[arg(long)]
        detected_only: bool,

        /// Print actions without writing files or registry keys
        #[arg(long)]
        dry_run: bool,
    },

    /// Remove Native Messaging registration for RustyDM
    UninstallBrowserHook {
        /// Print actions without deleting files or registry keys
        #[arg(long)]
        dry_run: bool,
    },

    /// Download optional external media tools (yt-dlp and/or ffmpeg) into RustyDM's managed bin directory
    InstallTools {
        /// Download yt-dlp
        #[arg(long)]
        yt_dlp: bool,

        /// Download ffmpeg (Windows)
        #[arg(long)]
        ffmpeg: bool,

        /// Download both yt-dlp and ffmpeg
        #[arg(long)]
        all: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();
    let endpoint = cli.endpoint.unwrap_or_else(default_endpoint);
    let db_path = cli.db.unwrap_or_else(default_db_path);

    match cli.command {
        Commands::Daemon { connections, limit } => {
            let limit_bps = match limit {
                Some(raw) => Some(parse_rate_limit(&raw)?),
                None => None,
            };
            run_daemon(endpoint, db_path, connections, limit_bps).await?;
        }
        Commands::Add {
            url,
            connections,
            limit,
            output,
            checksum,
            headers,
            media,
            no_wait,
        } => {
            let speed_limit_bps = match limit {
                Some(raw) => Some(parse_rate_limit(&raw)?),
                None => None,
            };
            let parsed_headers = parse_headers(&headers)?;
            let (output_dir, filename) = resolve_output_target(output.as_deref())?;
            let category = if media {
                DownloadCategory::VideoMedia
            } else {
                DownloadCategory::General
            };

            if let Ok(client) = IpcClient::connect(&endpoint).await {
                let record = client
                    .add(AddParams {
                        url,
                        output_dir,
                        filename,
                        connections,
                        speed_limit_bps,
                        headers: parsed_headers,
                        checksum,
                        category,
                        auto_start: true,
                    })
                    .await
                    .context("failed to add download via daemon")?;
                println!("Queued {} -> {}", record.id, record.output_path.display());
                if !no_wait {
                    wait_via_ipc(&endpoint, record.id).await?;
                }
            } else {
                // Standalone fallback when daemon is not running.
                let engine = Arc::new(
                    DownloadEngine::new(EngineConfig {
                        db_path,
                        default_connections: connections.unwrap_or(8),
                        ..EngineConfig::default()
                    })
                    .await?,
                );
                let mut req = DownloadRequest::new(url, output_dir);
                req.filename = filename;
                req.connections = connections;
                req.speed_limit_bps = speed_limit_bps;
                req.headers = parsed_headers;
                req.checksum = match checksum {
                    Some(raw) => Some(ChecksumSpec::parse(&raw)?),
                    None => None,
                };
                req.category = category;
                req.auto_start = true;

                let record = engine.add(req).await?;
                println!(
                    "Downloading {} -> {}",
                    record.id,
                    record.output_path.display()
                );

                if !no_wait {
                    let mut rx = engine.subscribe();
                    let id = record.id;
                    let printer = tokio::spawn(async move {
                        while let Ok(ev) = rx.recv().await {
                            if ev.id == id {
                                print_progress_line(&ev);
                                if matches!(
                                    ev.status,
                                    DownloadStatus::Completed
                                        | DownloadStatus::Failed(_)
                                        | DownloadStatus::Cancelled
                                ) {
                                    break;
                                }
                            }
                        }
                    });
                    let final_rec = engine.wait_for_completion(id).await?;
                    let _ = printer.await;
                    println!();
                    match final_rec.status {
                        DownloadStatus::Completed => {
                            println!("Completed: {}", final_rec.output_path.display());
                        }
                        DownloadStatus::Failed(err) => {
                            return Err(anyhow!("download failed: {err}"));
                        }
                        other => {
                            println!("Stopped with status: {}", other.label());
                        }
                    }
                }
                engine.shutdown().await;
            }
        }
        Commands::Pause { id } => {
            let client = IpcClient::connect(&endpoint)
                .await
                .context("daemon is not running; start with `rustydm daemon`")?;
            client.pause(id).await?;
            println!("Paused {id}");
        }
        Commands::Resume { id } => {
            if let Ok(client) = IpcClient::connect(&endpoint).await {
                client.resume(id).await?;
                println!("Resumed {id}");
            } else {
                let engine = Arc::new(
                    DownloadEngine::new(EngineConfig {
                        db_path,
                        ..EngineConfig::default()
                    })
                    .await?,
                );
                engine.resume(id).await?;
                let rec = engine.wait_for_completion(id).await?;
                println!("Finished {id}: {}", rec.status.label());
                engine.shutdown().await;
            }
        }
        Commands::Cancel { id } => {
            let client = IpcClient::connect(&endpoint)
                .await
                .context("daemon is not running; start with `rustydm daemon`")?;
            client.cancel(id).await?;
            println!("Cancelled {id}");
        }
        Commands::List { json } => {
            let records = if let Ok(client) = IpcClient::connect(&endpoint).await {
                client.list().await?
            } else {
                let engine = DownloadEngine::new(EngineConfig {
                    db_path,
                    ..EngineConfig::default()
                })
                .await?;
                engine.list()?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&records)?);
            } else {
                print_records_table(&records);
            }
        }
        Commands::Status { id, json } => {
            let record = if let Ok(client) = IpcClient::connect(&endpoint).await {
                client.status(id).await?
            } else {
                let engine = DownloadEngine::new(EngineConfig {
                    db_path,
                    ..EngineConfig::default()
                })
                .await?;
                engine
                    .get(id)?
                    .ok_or_else(|| anyhow!("download {id} not found"))?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&record)?);
            } else {
                print_record_detail(&record);
            }
        }
        Commands::InstallBrowserHook {
            host_path,
            chrome_extension_ids,
            firefox_extension_ids,
            detected_only,
            dry_run,
        } => {
            browser_hook::install_browser_hook(&browser_hook::HookInstallOptions {
                host_path,
                chrome_extension_ids,
                firefox_extension_ids,
                detected_only,
                dry_run,
            })?;
        }
        Commands::UninstallBrowserHook { dry_run } => {
            browser_hook::uninstall_browser_hook(dry_run)?;
        }
        Commands::InstallTools {
            yt_dlp,
            ffmpeg,
            all,
        } => {
            let want_all = all || (!yt_dlp && !ffmpeg);
            let want_yt = want_all || yt_dlp;
            let want_ff = want_all || ffmpeg;
            let tools_dir = managed_tools_dir();
            println!("Tools directory: {}", tools_dir.display());

            if want_yt {
                println!("Downloading yt-dlp...");
                let path = download_yt_dlp(Some(&tools_dir)).await?;
                println!("Installed yt-dlp -> {}", path.display());
            }
            if want_ff {
                println!("Downloading ffmpeg...");
                let path = download_ffmpeg(Some(&tools_dir)).await?;
                println!("Installed ffmpeg -> {}", path.display());
            }
        }
    }

    Ok(())
}

async fn run_daemon(
    endpoint: String,
    db_path: PathBuf,
    connections: u8,
    limit_bps: Option<u64>,
) -> Result<()> {
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig {
            db_path: db_path.clone(),
            default_connections: connections.clamp(1, 32),
            global_speed_limit_bps: limit_bps,
            ..EngineConfig::default()
        })
        .await?,
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let srv_engine = Arc::clone(&engine);
    let srv_endpoint = endpoint.clone();
    let srv_handle =
        tokio::spawn(async move { IpcServer::serve(srv_endpoint, srv_engine, shutdown_rx).await });

    let tools = ExternalTools::detect();
    println!("RustyDM daemon listening on {endpoint}");
    println!("Database: {}", db_path.display());
    println!(
        "Media tools: yt-dlp={} ffmpeg={}",
        tools
            .yt_dlp
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".to_string()),
        tools
            .ffmpeg
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".to_string()),
    );

    tokio::signal::ctrl_c().await?;
    println!("\nShutting down RustyDM daemon...");
    let _ = shutdown_tx.send(true);
    engine.shutdown().await;
    let _ = srv_handle.await;
    Ok(())
}

async fn wait_via_ipc(endpoint: &str, id: DownloadId) -> Result<()> {
    let sub_client = IpcClient::connect(endpoint).await?;
    let mut rx = sub_client.subscribe().await?;

    while let Some(ev) = rx.recv().await {
        if ev.id == id {
            print_progress_line(&ev);
            match &ev.status {
                DownloadStatus::Completed => {
                    println!("\nCompleted {id}");
                    return Ok(());
                }
                DownloadStatus::Failed(msg) => {
                    println!();
                    return Err(anyhow!("download failed: {msg}"));
                }
                DownloadStatus::Cancelled | DownloadStatus::Paused => {
                    println!("\nStopped: {}", ev.status.label());
                    return Ok(());
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn print_progress_line(ev: &rustydm_core::ProgressEvent) {
    let pct = match ev.total_size {
        Some(t) if t > 0 => format!("{:.1}%", (ev.downloaded_bytes as f64 / t as f64) * 100.0),
        _ => "?%".to_string(),
    };
    let total_str = ev
        .total_size
        .map(format_bytes)
        .unwrap_or_else(|| "?".to_string());
    let eta_str = ev
        .eta_seconds
        .map(|s| format!("{s}s"))
        .unwrap_or_else(|| "-".to_string());
    print!(
        "\r[{}] {} / {} ({}) @ {}/s ETA {}   ",
        ev.status.label(),
        format_bytes(ev.downloaded_bytes),
        total_str,
        pct,
        format_bytes(ev.speed_bps),
        eta_str
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

fn print_records_table(records: &[DownloadRecord]) {
    if records.is_empty() {
        println!("No downloads.");
        return;
    }
    println!("{:<36}  {:<12}  {:<14}  FILE", "ID", "STATUS", "PROGRESS");
    for rec in records {
        let prog = match rec.total_size {
            Some(t) if t > 0 => {
                format!("{}/{}", format_bytes(rec.downloaded_bytes), format_bytes(t))
            }
            _ => format_bytes(rec.downloaded_bytes),
        };
        println!(
            "{:<36}  {:<12}  {:<14}  {}",
            rec.id,
            rec.status.label(),
            prog,
            rec.filename
        );
    }
}

fn print_record_detail(rec: &DownloadRecord) {
    println!("ID:          {}", rec.id);
    println!("URL:         {}", rec.url);
    println!("File:        {}", rec.output_path.display());
    println!("Status:      {}", rec.status.label());
    println!(
        "Downloaded:  {} / {}",
        format_bytes(rec.downloaded_bytes),
        rec.total_size
            .map(format_bytes)
            .unwrap_or_else(|| "Unknown".to_string())
    );
    println!("Connections: {}", rec.connections);
    println!("Ranges:      {}", rec.accept_ranges);
    if let Some(etag) = &rec.etag {
        println!("ETag:        {etag}");
    }
    println!("Segments:    {}", rec.segments.len());
}

fn default_db_path() -> PathBuf {
    let base = dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("rustydm");
    base.join("rustydm.redb")
}

fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn resolve_output_target(output: Option<&Path>) -> Result<(PathBuf, Option<String>)> {
    let Some(path) = output else {
        return Ok((default_download_dir(), None));
    };

    if path.is_dir() || (path.extension().is_none() && !path.exists()) {
        return Ok((path.to_path_buf(), None));
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(default_download_dir);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string);
    Ok((parent, fname))
}

fn parse_headers(raw_headers: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(raw_headers.len());
    for h in raw_headers {
        let (k, v) = h
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid header '{h}', expected 'Key: Value'"))?;
        out.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok(out)
}

/// Parses human-readable byte rates such as `500K`, `10M`, `1GiB`, or raw bytes `1048576`.
pub fn parse_rate_limit(input: &str) -> Result<u64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty rate limit"));
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let num_part = &trimmed[..split_idx];
    let unit_part = trimmed[split_idx..].trim().to_ascii_lowercase();

    let value: u64 = num_part
        .parse()
        .with_context(|| format!("invalid numeric rate '{input}'"))?;

    let multiplier: u64 = match unit_part.as_str() {
        "" | "b" | "bps" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        _ => return Err(anyhow!("unsupported rate suffix '{unit_part}'")),
    };

    value
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow!("rate limit overflow for '{input}'"))
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GiB", b / GB)
    } else if b >= MB {
        format!("{:.2} MiB", b / MB)
    } else if b >= KB {
        format!("{:.1} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_human_readable_rates() {
        assert_eq!(parse_rate_limit("1024").unwrap(), 1024);
        assert_eq!(parse_rate_limit("500K").unwrap(), 500 * 1024);
        assert_eq!(parse_rate_limit("10M").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_rate_limit("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert!(parse_rate_limit("abc").is_err());
    }

    #[test]
    fn parses_header_pairs() {
        let parsed = parse_headers(&[
            "Cookie: a=b".to_string(),
            "Referer: https://x.test".to_string(),
        ])
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], ("Cookie".to_string(), "a=b".to_string()));
        assert!(parse_headers(&["badheader".to_string()]).is_err());
    }
}
