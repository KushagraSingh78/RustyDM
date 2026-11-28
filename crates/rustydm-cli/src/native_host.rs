use std::io::{self, Read, Write};
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use rustydm_core::{is_media_url, DownloadCategory};
use rustydm_ipc::{default_endpoint, AddParams, IpcClient};
use serde::{Deserialize, Serialize};

const MAX_NATIVE_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostRequest {
    Ping,
    Download {
        url: String,
        #[serde(default)]
        filename: Option<String>,
        #[serde(default)]
        referer: Option<String>,
        #[serde(default)]
        cookies: Option<String>,
        #[serde(default)]
        user_agent: Option<String>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        connections: Option<u8>,
        #[serde(default)]
        output_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Serialize)]
struct HostResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    connected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl HostResponse {
    fn error(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            connected: None,
            version: None,
            id: None,
            filename: None,
            error: Some(msg.into()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Native Messaging uses stdout exclusively for 4-byte length-prefixed JSON frames.
    // Never write logs or diagnostics to stdout.
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();

    while let Some(raw_json) = read_native_message(&mut stdin)? {
        let resp = match serde_json::from_slice::<HostRequest>(&raw_json) {
            Ok(req) => handle_request(req).await,
            Err(err) => HostResponse::error(format!("invalid native request: {err}")),
        };
        let encoded = serde_json::to_vec(&resp)?;
        write_native_message(&mut stdout, &encoded)?;
    }

    Ok(())
}

async fn handle_request(req: HostRequest) -> HostResponse {
    let endpoint = default_endpoint();
    match req {
        HostRequest::Ping => {
            let connected = IpcClient::connect(&endpoint).await.is_ok();
            HostResponse {
                ok: true,
                connected: Some(connected),
                version: Some(env!("CARGO_PKG_VERSION")),
                id: None,
                filename: None,
                error: None,
            }
        }
        HostRequest::Download {
            url,
            filename,
            referer,
            cookies,
            user_agent,
            category,
            connections,
            output_dir,
        } => {
            if url.trim().is_empty() {
                return HostResponse::error("URL cannot be empty");
            }

            let headers = build_browser_headers(
                cookies.as_deref(),
                referer.as_deref(),
                user_agent.as_deref(),
            );
            let resolved_category = match category.as_deref() {
                Some("video_media") => DownloadCategory::VideoMedia,
                _ if is_media_url(&url) => DownloadCategory::VideoMedia,
                _ => DownloadCategory::General,
            };
            let target_dir = output_dir.unwrap_or_else(default_download_dir);

            let client = match IpcClient::connect(&endpoint).await {
                Ok(c) => c,
                Err(err) => {
                    return HostResponse::error(format!(
                        "RustyDM daemon/GUI is not running ({err}). Launch RustyDM first."
                    ));
                }
            };

            let params = AddParams {
                url,
                output_dir: target_dir,
                filename: filename.filter(|s| !s.trim().is_empty()),
                connections,
                speed_limit_bps: None,
                headers,
                checksum: None,
                category: resolved_category,
                auto_start: true,
            };

            match client.prompt_add(params).await {
                Ok(res) => HostResponse {
                    ok: res.ok,
                    connected: Some(true),
                    version: None,
                    id: res.id.map(|id| id.to_string()),
                    filename: res.filename,
                    error: None,
                },
                Err(err) => HostResponse::error(format!("failed to queue download: {err}")),
            }
        }
    }
}

pub fn read_native_message<R: Read>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err).context("failed reading native message length"),
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Ok(Some(Vec::new()));
    }
    if len > MAX_NATIVE_FRAME_BYTES {
        return Err(anyhow!(
            "native message frame {len} bytes exceeds {MAX_NATIVE_FRAME_BYTES} byte limit"
        ));
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .context("failed reading native message payload")?;
    Ok(Some(payload))
}

pub fn write_native_message<W: Write>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_NATIVE_FRAME_BYTES {
        return Err(anyhow!("outbound native message exceeds frame limit"));
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    writer.write_all(&len_bytes)?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

pub fn build_browser_headers(
    cookies: Option<&str>,
    referer: Option<&str>,
    user_agent: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(c) = cookies.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("Cookie".to_string(), c.to_string()));
    }
    if let Some(r) = referer.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("Referer".to_string(), r.to_string()));
    }
    if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("User-Agent".to_string(), ua.to_string()));
    }
    headers
}

fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn native_framing_roundtrip() {
        let msg = br#"{"type":"ping"}"#;
        let mut buf = Vec::new();
        write_native_message(&mut buf, msg).unwrap();

        assert_eq!(&buf[..4], &(msg.len() as u32).to_le_bytes());

        let mut cursor = Cursor::new(buf);
        let read_back = read_native_message(&mut cursor).unwrap().unwrap();
        assert_eq!(read_back, msg);
        assert!(read_native_message(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn rejects_oversized_native_frame() {
        let huge = (MAX_NATIVE_FRAME_BYTES as u32 + 1).to_le_bytes();
        let mut cursor = Cursor::new(huge.to_vec());
        assert!(read_native_message(&mut cursor).is_err());
    }

    #[test]
    fn builds_non_empty_browser_headers() {
        let headers = build_browser_headers(
            Some(" session=abc; theme=dark "),
            Some(""),
            Some("Mozilla/5.0"),
        );
        assert_eq!(
            headers,
            vec![
                ("Cookie".to_string(), "session=abc; theme=dark".to_string()),
                ("User-Agent".to_string(), "Mozilla/5.0".to_string())
            ]
        );
    }
}
