use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::CoreError;

#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::sync::Mutex;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn DeviceIoControl(
        h_device: *mut std::ffi::c_void,
        dw_io_control_code: u32,
        lp_in_buffer: *const std::ffi::c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut std::ffi::c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut std::ffi::c_void,
    ) -> i32;

    fn GetDiskFreeSpaceExW(
        lp_directory_name: *const u16,
        lp_free_bytes_available_to_caller: *mut u64,
        lp_total_number_of_bytes: *mut u64,
        lp_total_number_of_free_bytes: *mut u64,
    ) -> i32;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    pub root: String,
    pub default_download_dir: PathBuf,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Lists available storage drives/volumes with free & total space and suggested download directory.
pub fn list_available_drives() -> Vec<DriveInfo> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        let system_drive = std::env::var("SystemDrive")
            .unwrap_or_else(|_| "C:".to_string())
            .to_ascii_uppercase();
        let user_downloads = std::env::var_os("USERPROFILE")
            .map(|h| PathBuf::from(h).join("Downloads"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Downloads"));

        let mut drives = Vec::new();
        for letter in b'C'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            let root_path = Path::new(&root);
            if !root_path.exists() {
                continue;
            }

            let wide: Vec<u16> = root_path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut free_avail: u64 = 0;
            let mut total_bytes: u64 = 0;
            let mut total_free: u64 = 0;

            // SAFETY: Valid null-terminated UTF-16 path and valid output pointers.
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut free_avail,
                    &mut total_bytes,
                    &mut total_free,
                )
            };
            if ok == 0 || total_bytes == 0 {
                continue;
            }

            let default_download_dir = if root.starts_with(&system_drive) {
                user_downloads.clone()
            } else {
                root_path.join("Downloads")
            };

            drives.push(DriveInfo {
                root,
                default_download_dir,
                free_bytes: free_avail,
                total_bytes,
            });
        }
        drives
    }

    #[cfg(not(windows))]
    {
        let dl = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Downloads"))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        vec![DriveInfo {
            root: "/".to_string(),
            default_download_dir: dl,
            free_bytes: 0,
            total_bytes: 0,
        }]
    }
}

/// Marks a Windows NTFS file as sparse so high-offset multi-segment writes
/// (e.g. 100+ GB) do not synchronously zero-fill gigabytes of disk on first write.
#[cfg(windows)]
fn try_set_sparse(file: &File) {
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    let mut bytes_returned: u32 = 0;
    // SAFETY: Valid Win32 file handle and null optional buffers for FSCTL_SET_SPARSE.
    unsafe {
        let _ = DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        );
    }
}

/// Thread-safe, positioned file writer that writes directly to byte offsets
/// without creating temporary `.part` files or needing a final merge step.
pub struct PositionedFile {
    #[cfg(unix)]
    file: File,
    #[cfg(windows)]
    file: Mutex<File>,
}

impl PositionedFile {
    /// Opens or creates the target file and pre-allocates `total_size` bytes when known.
    pub fn open_preallocated(path: &Path, total_size: Option<u64>) -> Result<Self, CoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        #[cfg(windows)]
        try_set_sparse(&file);

        if let Some(size) = total_size {
            let current_len = file.metadata()?.len();
            if current_len != size {
                file.set_len(size)?;
            }
        }

        Ok(Self {
            #[cfg(unix)]
            file,
            #[cfg(windows)]
            file: Mutex::new(file),
        })
    }

    /// Creates or truncates a file for a fresh single-stream download of unknown size.
    pub fn create_truncated(path: &Path) -> Result<Self, CoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;

        Ok(Self {
            #[cfg(unix)]
            file,
            #[cfg(windows)]
            file: Mutex::new(file),
        })
    }

    /// Writes `data` completely starting at `offset`.
    pub fn write_all_at(&self, mut offset: u64, mut data: &[u8]) -> Result<(), CoreError> {
        #[cfg(unix)]
        {
            while !data.is_empty() {
                let written = self.file.write_at(data, offset)?;
                if written == 0 {
                    return Err(CoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "write_at wrote 0 bytes",
                    )));
                }
                offset += written as u64;
                data = &data[written..];
            }
            Ok(())
        }

        #[cfg(windows)]
        {
            // `FileExt::seek_write` on Windows mutates the shared file handle offset,
            // so concurrent workers must serialize handle access via Mutex.
            let guard = self
                .file
                .lock()
                .map_err(|_| CoreError::Other("file mutex poisoned".to_string()))?;
            while !data.is_empty() {
                let written = guard.seek_write(data, offset)?;
                if written == 0 {
                    return Err(CoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "seek_write wrote 0 bytes",
                    )));
                }
                offset += written as u64;
                data = &data[written..];
            }
            Ok(())
        }
    }

    /// Offloads a positioned write to Tokio's blocking thread pool while reusing `buf`
    /// with zero per-write heap allocations.
    pub async fn write_chunk_async(
        self: &Arc<Self>,
        offset: u64,
        mut buf: Vec<u8>,
        len: usize,
    ) -> (Vec<u8>, Result<(), CoreError>) {
        let file = Arc::clone(self);
        match tokio::task::spawn_blocking(move || {
            let res = file.write_all_at(offset, &buf[..len]);
            buf.clear();
            (buf, res)
        })
        .await
        {
            Ok(pair) => pair,
            Err(err) => (
                Vec::new(),
                Err(CoreError::Other(format!("disk write task panicked: {err}"))),
            ),
        }
    }

    /// Flushes file data to disk.
    pub fn sync_data(&self) -> Result<(), CoreError> {
        #[cfg(unix)]
        {
            self.file.sync_data()?;
            Ok(())
        }

        #[cfg(windows)]
        {
            let guard = self
                .file
                .lock()
                .map_err(|_| CoreError::Other("file mutex poisoned".to_string()))?;
            guard.sync_data()?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::time::Instant;

    #[test]
    fn sparse_high_offset_write_is_instant() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("huge-sparse.bin");
        let two_gib: u64 = 2 * 1024 * 1024 * 1024;
        let start = Instant::now();

        let pf = PositionedFile::open_preallocated(&path, Some(two_gib)).unwrap();
        let pattern = vec![0x5Au8; 4096];
        let high_offset = two_gib - 4096;
        pf.write_all_at(high_offset, &pattern).unwrap();
        pf.sync_data().unwrap();

        assert!(
            start.elapsed().as_secs() < 2,
            "high-offset write took {:?}, expected instant sparse write",
            start.elapsed()
        );

        let mut verify = File::open(&path).unwrap();
        verify.seek(SeekFrom::Start(high_offset)).unwrap();
        let mut read_back = vec![0u8; 4096];
        verify.read_exact(&mut read_back).unwrap();
        assert_eq!(read_back, pattern);
    }

    #[test]
    fn lists_at_least_one_drive() {
        let drives = list_available_drives();
        assert!(!drives.is_empty());
        assert!(!drives[0].root.is_empty());
    }
}
