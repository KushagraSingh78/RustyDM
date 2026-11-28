pub mod autostart;
pub mod browser;
pub mod checksum;
pub mod engine;
pub mod error;
pub mod io;
pub mod media;
pub mod probe;
pub mod ratelimit;
pub mod storage;
pub mod types;

pub use autostart::{is_autostart_enabled, set_autostart};
pub use browser::{
    detect_installed_browsers, find_extension_dir, integrate_browsers, resolve_native_host_binary,
    uninstall_browsers, BrowserKind, DetectedBrowser, IntegrationReport,
};
pub use engine::{DownloadEngine, EngineConfig};
pub use error::CoreError;
pub use io::{list_available_drives, DriveInfo};
pub use media::{download_ffmpeg, download_yt_dlp, is_media_url, managed_tools_dir, ExternalTools};
pub use types::{
    ChecksumAlgo, ChecksumSpec, DownloadCategory, DownloadId, DownloadRecord, DownloadRequest,
    DownloadStatus, ProgressEvent, SegmentProgress, SegmentState,
};
