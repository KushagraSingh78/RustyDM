use std::io;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::error::IpcError;

const MAX_LINE_BYTES: usize = 1024 * 1024;

pub fn default_endpoint() -> String {
    #[cfg(windows)]
    {
        r"\\.\pipe\rustydm".to_string()
    }
    #[cfg(unix)]
    {
        if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
            return format!("{dir}/rustydm.sock");
        }
        std::env::temp_dir()
            .join("rustydm.sock")
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(windows)]
pub type RawStream = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
pub type RawClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
pub type RawStream = tokio::net::UnixStream;
#[cfg(unix)]
pub type RawClientStream = tokio::net::UnixStream;

pub enum StreamInner {
    #[cfg(windows)]
    Server(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    Client(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl StreamInner {
    async fn readable(&self) -> io::Result<()> {
        match self {
            #[cfg(windows)]
            Self::Server(s) => s.readable().await,
            #[cfg(windows)]
            Self::Client(c) => c.readable().await,
            #[cfg(unix)]
            Self::Unix(u) => u.readable().await,
        }
    }

    fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(windows)]
            Self::Server(s) => s.try_read(buf),
            #[cfg(windows)]
            Self::Client(c) => c.try_read(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.try_read(buf),
        }
    }

    async fn writable(&self) -> io::Result<()> {
        match self {
            #[cfg(windows)]
            Self::Server(s) => s.writable().await,
            #[cfg(windows)]
            Self::Client(c) => c.writable().await,
            #[cfg(unix)]
            Self::Unix(u) => u.writable().await,
        }
    }

    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(windows)]
            Self::Server(s) => s.try_write(buf),
            #[cfg(windows)]
            Self::Client(c) => c.try_write(buf),
            #[cfg(unix)]
            Self::Unix(u) => u.try_write(buf),
        }
    }
}

/// Line-delimited JSON transport built directly on `tokio::net` readiness methods
/// (without requiring `tokio/io-util`).
pub struct LineConnection {
    stream: Arc<StreamInner>,
    read_buf: Mutex<Vec<u8>>,
    write_lock: Mutex<()>,
}

impl LineConnection {
    pub fn new(stream: StreamInner) -> Self {
        Self {
            stream: Arc::new(stream),
            read_buf: Mutex::new(Vec::with_capacity(4096)),
            write_lock: Mutex::new(()),
        }
    }

    pub async fn read_line(&self) -> Result<Option<String>, IpcError> {
        let mut guard = self.read_buf.lock().await;
        let mut tmp = [0u8; 4096];

        loop {
            if let Some(pos) = guard.iter().position(|&b| b == b'\n') {
                let mut line_bytes: Vec<u8> = guard.drain(..=pos).collect();
                if line_bytes.last() == Some(&b'\n') {
                    line_bytes.pop();
                }
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                let line = String::from_utf8(line_bytes)
                    .map_err(|e| IpcError::Protocol(format!("invalid utf-8: {e}")))?;
                return Ok(Some(line));
            }

            if guard.len() > MAX_LINE_BYTES {
                return Err(IpcError::Protocol("RPC frame exceeded 1 MiB".to_string()));
            }

            self.stream.readable().await?;
            match self.stream.try_read(&mut tmp) {
                Ok(0) => {
                    if guard.is_empty() {
                        return Ok(None);
                    }
                    let remaining = std::mem::take(&mut *guard);
                    let line = String::from_utf8(remaining)
                        .map_err(|e| IpcError::Protocol(format!("invalid utf-8: {e}")))?;
                    return Ok(Some(line));
                }
                Ok(n) => guard.extend_from_slice(&tmp[..n]),
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(ref e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(None),
                Err(e) => return Err(IpcError::Io(e)),
            }
        }
    }

    pub async fn write_line(&self, line: &str) -> Result<(), IpcError> {
        let _guard = self.write_lock.lock().await;
        let mut payload = Vec::with_capacity(line.len() + 1);
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');

        let mut written = 0;
        while written < payload.len() {
            self.stream.writable().await?;
            match self.stream.try_write(&payload[written..]) {
                Ok(0) => return Err(IpcError::Closed),
                Ok(n) => written += n,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(IpcError::Io(e)),
            }
        }
        Ok(())
    }
}

pub async fn connect_client(endpoint: &str) -> Result<LineConnection, IpcError> {
    #[cfg(windows)]
    {
        use std::time::Duration;
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;
        let mut attempts = 0u32;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(LineConnection::new(StreamInner::Client(client))),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 25 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(IpcError::Io(e)),
            }
        }
    }

    #[cfg(unix)]
    {
        let stream = tokio::net::UnixStream::connect(endpoint).await?;
        Ok(LineConnection::new(StreamInner::Unix(stream)))
    }
}
