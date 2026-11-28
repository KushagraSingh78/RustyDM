use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::CoreError;

pub type DownloadId = Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadStatus {
    Queued,
    Probing,
    Downloading,
    Paused,
    Verifying,
    Completed,
    Failed(String),
    Cancelled,
}

impl DownloadStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Probing | Self::Downloading | Self::Verifying)
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Queued => "Queued",
            Self::Probing => "Probing",
            Self::Downloading => "Downloading",
            Self::Paused => "Paused",
            Self::Verifying => "Verifying",
            Self::Completed => "Completed",
            Self::Failed(_) => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DownloadCategory {
    #[default]
    General,
    VideoMedia,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChecksumAlgo {
    Sha256,
    Blake3,
    Md5,
}

impl ChecksumAlgo {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Blake3 => "blake3",
            Self::Md5 => "md5",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksumSpec {
    pub algo: ChecksumAlgo,
    pub expected: String,
}

impl ChecksumSpec {
    /// Parses `<algo>:<hex>` such as `sha256:abcd...`, `blake3:...`, or `md5:...`.
    pub fn parse(input: &str) -> Result<Self, CoreError> {
        let trimmed = input.trim();
        let (prefix, digest) = trimmed.split_once(':').ok_or_else(|| {
            CoreError::InvalidChecksumFormat("expected <algo>:<hex> (e.g. sha256:...)".to_string())
        })?;
        let algo = match prefix.trim().to_ascii_lowercase().as_str() {
            "sha256" | "sha-256" => ChecksumAlgo::Sha256,
            "blake3" | "b3" => ChecksumAlgo::Blake3,
            "md5" => ChecksumAlgo::Md5,
            other => {
                return Err(CoreError::InvalidChecksumFormat(format!(
                    "unsupported checksum algorithm '{other}'"
                )));
            }
        };
        let expected = digest.trim().to_ascii_lowercase();
        if expected.is_empty() || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(CoreError::InvalidChecksumFormat(
                "checksum digest must be non-empty hexadecimal".to_string(),
            ));
        }
        Ok(Self { algo, expected })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentState {
    pub id: usize,
    /// Inclusive start byte offset.
    pub start: u64,
    /// Next byte offset to write (cursor).
    pub current: u64,
    /// Exclusive end byte offset.
    pub end: u64,
    pub done: bool,
}

impl SegmentState {
    pub fn remaining(&self) -> u64 {
        if self.done || self.current >= self.end {
            0
        } else {
            self.end - self.current
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    pub output_dir: PathBuf,
    pub filename: Option<String>,
    pub connections: Option<u8>,
    pub speed_limit_bps: Option<u64>,
    pub headers: Vec<(String, String)>,
    pub checksum: Option<ChecksumSpec>,
    pub category: DownloadCategory,
    pub auto_start: bool,
}

impl DownloadRequest {
    pub fn new(url: impl Into<String>, output_dir: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            output_dir: output_dir.into(),
            filename: None,
            connections: None,
            speed_limit_bps: None,
            headers: Vec::new(),
            checksum: None,
            category: DownloadCategory::General,
            auto_start: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub id: DownloadId,
    pub url: String,
    pub output_dir: PathBuf,
    pub output_path: PathBuf,
    pub filename: String,
    pub total_size: Option<u64>,
    pub downloaded_bytes: u64,
    pub accept_ranges: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub connections: u8,
    pub speed_limit_bps: Option<u64>,
    pub headers: Vec<(String, String)>,
    pub checksum: Option<ChecksumSpec>,
    pub category: DownloadCategory,
    pub status: DownloadStatus,
    pub segments: Vec<SegmentState>,
    #[serde(default)]
    pub explicit_filename: bool,
    pub created_at_epoch_ms: u64,
    pub updated_at_epoch_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentProgress {
    pub id: usize,
    pub start: u64,
    pub current: u64,
    pub end: u64,
    pub done: bool,
}

impl From<&SegmentState> for SegmentProgress {
    fn from(seg: &SegmentState) -> Self {
        Self {
            id: seg.id,
            start: seg.start,
            current: seg.current,
            end: seg.end,
            done: seg.done,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub id: DownloadId,
    pub status: DownloadStatus,
    pub downloaded_bytes: u64,
    pub total_size: Option<u64>,
    pub speed_bps: u64,
    pub eta_seconds: Option<u64>,
    pub segments: Vec<SegmentProgress>,
}

pub fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_parse_variants() {
        let s = ChecksumSpec::parse("SHA256:AABBCC").unwrap();
        assert_eq!(s.algo, ChecksumAlgo::Sha256);
        assert_eq!(s.expected, "aabbcc");

        let b = ChecksumSpec::parse("blake3:00ff").unwrap();
        assert_eq!(b.algo, ChecksumAlgo::Blake3);

        assert!(ChecksumSpec::parse("invalid").is_err());
        assert!(ChecksumSpec::parse("sha256:xyz").is_err());
    }
}
