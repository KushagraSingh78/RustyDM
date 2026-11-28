use std::fs::{File, OpenOptions};
use std::path::Path;

use crate::error::CoreError;

#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
#[cfg(windows)]
use std::sync::Mutex;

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
