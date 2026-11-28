use std::path::{Path, PathBuf};

use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE,
};
use reqwest::StatusCode;
use url::Url;

use crate::error::CoreError;

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub final_url: String,
    pub filename: String,
    pub total_size: Option<u64>,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Probes a URL via `HEAD` (falling back to `GET Range: bytes=0-0` if unsupported
/// or missing size metadata) to discover file metadata and range support.
pub async fn probe_url(
    client: &reqwest::Client,
    url: &str,
    custom_headers: &[(String, String)],
) -> Result<ProbeResult, CoreError> {
    let parsed_url = Url::parse(url).map_err(|e| CoreError::InvalidUrl(e.to_string()))?;
    let header_map = build_header_map(custom_headers)?;

    let head_resp = client
        .head(parsed_url.clone())
        .headers(header_map.clone())
        .send()
        .await;

    let mut head_fallback: Option<ProbeResult> = None;

    if let Ok(resp) = head_resp {
        let status = resp.status();
        if status.is_success() {
            let headers = resp.headers().clone();
            let final_url = resp.url().to_string();
            let total_size = parse_content_length(&headers);
            let accept_ranges = header_accepts_ranges(&headers);
            let etag = header_str(&headers, ETAG);
            let last_modified = header_str(&headers, LAST_MODIFIED);
            let filename = extract_filename(&headers, resp.url());

            let candidate = ProbeResult {
                final_url,
                filename,
                total_size,
                accept_ranges,
                etag,
                last_modified,
            };
            if total_size.is_some() && accept_ranges {
                return Ok(candidate);
            }
            if total_size.is_some() || accept_ranges {
                head_fallback = Some(candidate);
            }
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                message: "rate limited during probe".to_string(),
            });
        }
    }

    // Fallback: GET Range: bytes=0-0 (also verifies range support if HEAD omitted Accept-Ranges).
    let mut range_headers = header_map;
    range_headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

    let resp = match client.get(parsed_url).headers(range_headers).send().await {
        Ok(r) => r,
        Err(err) => {
            if let Some(fb) = head_fallback {
                return Ok(fb);
            }
            return Err(CoreError::Http(err));
        }
    };
    let status = resp.status();
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        if let Some(fb) = head_fallback {
            return Ok(fb);
        }
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: format!("probe failed with HTTP {status}"),
        });
    }

    let headers = resp.headers().clone();
    let final_url = resp.url().to_string();
    let filename = extract_filename(&headers, resp.url());
    let etag = header_str(&headers, ETAG);
    let last_modified = header_str(&headers, LAST_MODIFIED);

    let (total_size, accept_ranges) = if status == StatusCode::PARTIAL_CONTENT {
        let total = parse_content_range_total(&headers).or_else(|| parse_content_length(&headers));
        (total, true)
    } else {
        (
            parse_content_length(&headers),
            header_accepts_ranges(&headers),
        )
    };

    Ok(ProbeResult {
        final_url,
        filename,
        total_size,
        accept_ranges,
        etag,
        last_modified,
    })
}

pub fn build_header_map(custom_headers: &[(String, String)]) -> Result<HeaderMap, CoreError> {
    let mut map = HeaderMap::new();
    for (k, v) in custom_headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .map_err(|e| CoreError::Other(format!("invalid header name '{k}': {e}")))?;
        let val = HeaderValue::from_str(v.trim())
            .map_err(|e| CoreError::Other(format!("invalid header value for '{k}': {e}")))?;
        map.insert(name, val);
    }
    Ok(map)
}

fn header_str(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn header_accepts_ranges(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false)
}

fn parse_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn parse_content_range_total(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    // Format: "bytes 0-0/12345" or "bytes 0-0/*"
    let (_, total_part) = raw.split_once('/')?;
    let total_trimmed = total_part.trim();
    if total_trimmed == "*" {
        None
    } else {
        total_trimmed.parse::<u64>().ok()
    }
}

pub fn extract_filename(headers: &HeaderMap, url: &Url) -> String {
    if let Some(cd) = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(name) = parse_content_disposition_filename(cd) {
            let sanitized = sanitize_filename(&name);
            if !sanitized.is_empty() {
                return sanitized;
            }
        }
    }

    if let Some(segments) = url.path_segments() {
        if let Some(last) = segments.rev().find(|s| !s.is_empty()) {
            let decoded = percent_decode_lossy(last);
            let sanitized = sanitize_filename(&decoded);
            if !sanitized.is_empty() {
                return sanitized;
            }
        }
    }

    "download.bin".to_string()
}

fn parse_content_disposition_filename(cd: &str) -> Option<String> {
    for part in cd.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let orig_rest = &part[part.len() - rest.len()..];
            let value = orig_rest.trim_matches('"');
            if let Some((_, encoded)) = value.rsplit_once("''") {
                return Some(percent_decode_lossy(encoded));
            }
            return Some(percent_decode_lossy(value));
        }
    }
    for part in cd.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename=") {
            let orig_rest = &part[part.len() - rest.len()..];
            let value = orig_rest.trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strips directory traversal and characters invalid on Windows/POSIX filesystems.
pub fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').trim();
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns a non-colliding `(filename, full_path)` inside `dir`, appending ` (1)`, ` (2)`, etc.
/// if `dir.join(filename)` already exists on disk.
pub fn unique_output_path(dir: &Path, filename: &str) -> (String, PathBuf) {
    let clean = sanitize_filename(filename);
    let direct = dir.join(&clean);
    if !direct.exists() {
        return (clean, direct);
    }

    let (stem, ext) = split_stem_ext(&clean);
    for idx in 1..=9999u32 {
        let candidate_name = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        let candidate_path = dir.join(&candidate_name);
        if !candidate_path.exists() {
            return (candidate_name, candidate_path);
        }
    }

    (clean, direct)
}

fn split_stem_ext(filename: &str) -> (&str, &str) {
    let lower = filename.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2"] {
        if lower.ends_with(compound) && filename.len() > compound.len() {
            let split = filename.len() - compound.len();
            return (&filename[..split], &filename[split + 1..]);
        }
    }
    match filename.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, e),
        _ => (filename, ""),
    }
}

/// Extracts a filename hint directly from a raw URL string without network probing.
pub fn filename_hint_from_url(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    let seg = parsed.path_segments()?.rev().find(|s| !s.is_empty())?;
    let decoded = percent_decode_lossy(seg);
    let clean = sanitize_filename(&decoded);
    if clean == "download.bin" {
        None
    } else {
        Some(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_invalid_chars() {
        assert_eq!(sanitize_filename("../../evil:file?.bin"), "evil_file_.bin");
        assert_eq!(sanitize_filename("..."), "download.bin");
    }

    #[test]
    fn parse_cd_filename() {
        assert_eq!(
            parse_content_disposition_filename("attachment; filename=\"ubuntu-24.04.iso\""),
            Some("ubuntu-24.04.iso".to_string())
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename*=UTF-8''my%20file.zip"),
            Some("my file.zip".to_string())
        );
    }

    #[test]
    fn unique_output_path_avoids_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("archive.tar.gz"), b"x").unwrap();
        let (name, path) = unique_output_path(tmp.path(), "archive.tar.gz");
        assert_eq!(name, "archive (1).tar.gz");
        assert_eq!(path, tmp.path().join("archive (1).tar.gz"));
    }
}
