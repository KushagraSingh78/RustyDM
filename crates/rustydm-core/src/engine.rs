use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, RANGE, RETRY_AFTER};
use reqwest::StatusCode;
use tokio::sync::{broadcast, watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

use crate::checksum;
use crate::error::CoreError;
use crate::io::PositionedFile;
use crate::media::{download_with_yt_dlp, is_media_url, ExternalTools};
use crate::probe::{
    build_header_map, extract_filename, probe_url, sanitize_filename, unique_output_path,
    ProbeResult,
};
use crate::ratelimit::TokenBucket;
use crate::storage::DownloadStore;
use crate::types::{
    now_epoch_ms, DownloadCategory, DownloadId, DownloadRecord, DownloadRequest, DownloadStatus,
    ProgressEvent, SegmentProgress, SegmentState,
};

const DEFAULT_BUFFER_SIZE: usize = 262_144;
const DEFAULT_MIN_SPLIT_BYTES: u64 = 1_048_576;
const PROGRESS_CHANNEL_CAPACITY: usize = 256;
const MAX_RETRIES: u32 = 8;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub db_path: PathBuf,
    pub default_connections: u8,
    pub min_split_bytes: u64,
    pub global_speed_limit_bps: Option<u64>,
    pub buffer_size: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from("rustydm.redb"),
            default_connections: 8,
            min_split_bytes: DEFAULT_MIN_SPLIT_BYTES,
            global_speed_limit_bps: None,
            buffer_size: DEFAULT_BUFFER_SIZE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlSignal {
    Run,
    Pause,
    Cancel,
}

struct ActiveTask {
    control_tx: watch::Sender<ControlSignal>,
    handle: JoinHandle<()>,
}

/// Coordinates dynamic segment ranges and work-stealing across workers.
struct SegmentCoordinator {
    inner: StdMutex<CoordinatorInner>,
}

struct CoordinatorInner {
    segments: Vec<SegmentState>,
    active: Vec<bool>,
}

impl SegmentCoordinator {
    fn new(segments: Vec<SegmentState>) -> Self {
        let len = segments.len();
        Self {
            inner: StdMutex::new(CoordinatorInner {
                segments,
                active: vec![false; len],
            }),
        }
    }

    /// Assigns the next available unfinished segment, or steals half of the largest
    /// remaining active segment above `min_split_bytes`.
    fn acquire_work(&self, min_split_bytes: u64) -> Option<usize> {
        let mut guard = self.inner.lock().ok()?;

        // 1. Prefer an existing unowned, unfinished segment.
        for idx in 0..guard.segments.len() {
            let seg = &guard.segments[idx];
            if !guard.active[idx] && !seg.done && seg.current < seg.end {
                guard.active[idx] = true;
                return Some(idx);
            }
        }

        // 2. Steal half of the largest remaining segment.
        let threshold = min_split_bytes.max(2);
        let mut best_idx: Option<usize> = None;
        let mut best_remaining: u64 = 0;

        for (idx, seg) in guard.segments.iter().enumerate() {
            let rem = seg.remaining();
            if rem >= threshold && rem > best_remaining {
                best_remaining = rem;
                best_idx = Some(idx);
            }
        }

        let target_idx = best_idx?;
        let old_end = guard.segments[target_idx].end;
        let cur = guard.segments[target_idx].current;
        let rem = old_end.saturating_sub(cur);
        if rem < threshold {
            return None;
        }

        let mid = cur + rem / 2;
        if mid <= cur || mid >= old_end {
            return None;
        }

        guard.segments[target_idx].end = mid;
        let new_id = guard.segments.len();
        guard.segments.push(SegmentState {
            id: new_id,
            start: mid,
            current: mid,
            end: old_end,
            done: false,
        });
        guard.active.push(true);
        debug!(
            stolen_from = target_idx,
            new_seg = new_id,
            mid,
            old_end,
            "dynamically split segment"
        );
        Some(new_id)
    }

    fn release_worker(&self, idx: usize) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(flag) = guard.active.get_mut(idx) {
                *flag = false;
            }
        }
    }

    fn segment_bounds(&self, idx: usize) -> Option<(u64, u64, bool)> {
        let guard = self.inner.lock().ok()?;
        let seg = guard.segments.get(idx)?;
        Some((seg.current, seg.end, seg.done))
    }

    /// Reserves up to `desired` bytes from segment `idx`'s remaining range `[current, end)`
    /// and advances `current` atomically before disk write so stealers cannot overlap.
    /// Returns `Some((write_offset, clamped_len))`.
    fn claim_write(&self, idx: usize, desired: usize) -> Option<(u64, usize)> {
        let mut guard = self.inner.lock().ok()?;
        let seg = guard.segments.get_mut(idx)?;
        if seg.done || seg.current >= seg.end {
            seg.done = true;
            return None;
        }
        let avail = seg.end - seg.current;
        let to_write = (desired as u64).min(avail) as usize;
        let offset = seg.current;
        seg.current += to_write as u64;
        if seg.current >= seg.end {
            seg.done = true;
        }
        Some((offset, to_write))
    }

    /// Rolls back a claimed write on disk I/O failure so resume remains exact.
    fn rollback_write(&self, idx: usize, offset: u64, len: usize) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(seg) = guard.segments.get_mut(idx) {
                if seg.current == offset + len as u64 {
                    seg.current = offset;
                    seg.done = false;
                }
            }
        }
    }

    fn mark_done(&self, idx: usize) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(seg) = guard.segments.get_mut(idx) {
                if seg.current >= seg.end {
                    seg.done = true;
                }
            }
        }
    }

    fn all_done(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.segments.iter().all(|s| s.done || s.current >= s.end))
            .unwrap_or(false)
    }

    fn snapshot(&self) -> (Vec<SegmentState>, u64) {
        match self.inner.lock() {
            Ok(guard) => {
                let downloaded = guard
                    .segments
                    .iter()
                    .map(|s| s.current.saturating_sub(s.start))
                    .sum();
                (guard.segments.clone(), downloaded)
            }
            Err(_) => (Vec::new(), 0),
        }
    }
}

pub struct DownloadEngine {
    config: EngineConfig,
    client: reqwest::Client,
    store: Arc<DownloadStore>,
    global_limiter: Arc<TokenBucket>,
    active_tasks: Arc<Mutex<HashMap<DownloadId, ActiveTask>>>,
    events_tx: broadcast::Sender<ProgressEvent>,
}

impl DownloadEngine {
    pub async fn new(config: EngineConfig) -> Result<Self, CoreError> {
        let store = Arc::new(DownloadStore::open(&config.db_path)?);
        let client = reqwest::Client::builder()
            .user_agent("RustyDM/0.1")
            .pool_max_idle_per_host(16)
            .connect_timeout(Duration::from_secs(20))
            .build()?;

        let global_limiter = Arc::new(TokenBucket::new(config.global_speed_limit_bps));
        let (events_tx, _) = broadcast::channel(PROGRESS_CHANNEL_CAPACITY);

        Ok(Self {
            config,
            client,
            store,
            global_limiter,
            active_tasks: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
        })
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ProgressEvent> {
        self.events_tx.subscribe()
    }

    pub async fn set_global_limit(&self, limit_bps: Option<u64>) {
        self.global_limiter.set_limit(limit_bps).await;
    }

    pub async fn global_limit(&self) -> Option<u64> {
        self.global_limiter.limit().await
    }

    pub fn list(&self) -> Result<Vec<DownloadRecord>, CoreError> {
        self.store.list_all()
    }

    pub fn get(&self, id: DownloadId) -> Result<Option<DownloadRecord>, CoreError> {
        self.store.get(id)
    }

    pub async fn add(&self, req: DownloadRequest) -> Result<DownloadRecord, CoreError> {
        let parsed = Url::parse(&req.url).map_err(|e| CoreError::InvalidUrl(e.to_string()))?;
        let explicit_filename = matches!(&req.filename, Some(name) if !name.trim().is_empty());
        let (initial_filename, output_path) = match &req.filename {
            Some(name) if !name.trim().is_empty() => {
                let clean = sanitize_filename(name);
                unique_output_path(&req.output_dir, &clean)
            }
            _ => {
                let extracted = extract_filename(&HeaderMap::new(), &parsed);
                unique_output_path(&req.output_dir, &extracted)
            }
        };
        let connections = req
            .connections
            .unwrap_or(self.config.default_connections)
            .clamp(1, 32);
        let category = if is_media_url(&req.url) {
            DownloadCategory::VideoMedia
        } else {
            req.category
        };
        let now = now_epoch_ms();

        let record = DownloadRecord {
            id: Uuid::new_v4(),
            url: req.url,
            output_dir: req.output_dir,
            output_path,
            filename: initial_filename,
            total_size: None,
            downloaded_bytes: 0,
            accept_ranges: false,
            etag: None,
            last_modified: None,
            connections,
            speed_limit_bps: req.speed_limit_bps,
            headers: req.headers,
            checksum: req.checksum,
            category,
            status: DownloadStatus::Queued,
            segments: Vec::new(),
            explicit_filename,
            created_at_epoch_ms: now,
            updated_at_epoch_ms: now,
        };

        self.store.upsert(&record)?;
        emit_record_event(&self.events_tx, &record, 0, None);

        if req.auto_start {
            self.start(record.id).await?;
        }

        self.store
            .get(record.id)?
            .ok_or(CoreError::NotFound(record.id))
    }

    pub async fn start(&self, id: DownloadId) -> Result<(), CoreError> {
        let mut tasks = self.active_tasks.lock().await;
        if let Some(existing) = tasks.get(&id) {
            if !existing.handle.is_finished() {
                return Err(CoreError::InvalidState(
                    "download is already running".to_string(),
                ));
            }
        }

        let mut record = self.store.get(id)?.ok_or(CoreError::NotFound(id))?;
        if matches!(
            record.status,
            DownloadStatus::Completed | DownloadStatus::Cancelled
        ) {
            return Err(CoreError::InvalidState(format!(
                "cannot start download in state {}",
                record.status.label()
            )));
        }

        record.status = DownloadStatus::Probing;
        record.updated_at_epoch_ms = now_epoch_ms();
        self.store.upsert(&record)?;
        emit_record_event(&self.events_tx, &record, 0, None);

        let (control_tx, control_rx) = watch::channel(ControlSignal::Run);
        let ctx = TaskContext {
            id,
            explicit_filename: record.explicit_filename,
            config: self.config.clone(),
            client: self.client.clone(),
            store: Arc::clone(&self.store),
            global_limiter: Arc::clone(&self.global_limiter),
            events_tx: self.events_tx.clone(),
            active_tasks: Arc::clone(&self.active_tasks),
        };

        let handle = tokio::spawn(async move {
            run_download_task(ctx, control_rx).await;
        });

        tasks.insert(id, ActiveTask { control_tx, handle });
        Ok(())
    }

    pub async fn pause(&self, id: DownloadId) -> Result<(), CoreError> {
        let handle = {
            let mut tasks = self.active_tasks.lock().await;
            if let Some(task) = tasks.remove(&id) {
                let _ = task.control_tx.send(ControlSignal::Pause);
                Some(task.handle)
            } else {
                None
            }
        };

        if let Some(h) = handle {
            let _ = h.await;
            return Ok(());
        }

        let mut record = self.store.get(id)?.ok_or(CoreError::NotFound(id))?;
        if matches!(record.status, DownloadStatus::Queued) || record.status.is_active() {
            record.status = DownloadStatus::Paused;
            record.updated_at_epoch_ms = now_epoch_ms();
            self.store.upsert(&record)?;
            emit_record_event(&self.events_tx, &record, 0, None);
        }
        Ok(())
    }

    pub async fn resume(&self, id: DownloadId) -> Result<(), CoreError> {
        let record = self.store.get(id)?.ok_or(CoreError::NotFound(id))?;
        match record.status {
            DownloadStatus::Paused | DownloadStatus::Failed(_) | DownloadStatus::Queued => {
                self.start(id).await
            }
            DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Verifying => {
                Ok(())
            }
            _ => Err(CoreError::InvalidState(format!(
                "cannot resume download in state {}",
                record.status.label()
            ))),
        }
    }

    pub async fn cancel(&self, id: DownloadId) -> Result<(), CoreError> {
        let handle = {
            let mut tasks = self.active_tasks.lock().await;
            if let Some(task) = tasks.remove(&id) {
                let _ = task.control_tx.send(ControlSignal::Cancel);
                Some(task.handle)
            } else {
                None
            }
        };

        if let Some(h) = handle {
            let _ = h.await;
            return Ok(());
        }

        let mut record = self.store.get(id)?.ok_or(CoreError::NotFound(id))?;
        record.status = DownloadStatus::Cancelled;
        record.updated_at_epoch_ms = now_epoch_ms();
        self.store.upsert(&record)?;
        emit_record_event(&self.events_tx, &record, 0, None);
        Ok(())
    }

    pub async fn delete(&self, id: DownloadId, remove_file: bool) -> Result<(), CoreError> {
        let _ = self.cancel(id).await;
        let record = self.store.get(id)?;
        if let Some(rec) = record {
            if remove_file && rec.output_path.exists() {
                for attempt in 0..5 {
                    match tokio::fs::remove_file(&rec.output_path).await {
                        Ok(()) => break,
                        Err(_) if attempt < 4 => {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        Err(err) => {
                            warn!(path = %rec.output_path.display(), error = %err, "failed removing file on delete");
                            break;
                        }
                    }
                }
            }
            self.store.delete(id)?;
            Ok(())
        } else {
            Err(CoreError::NotFound(id))
        }
    }

    /// Waits for a download to reach a terminal state (`Completed`, `Failed`, `Cancelled`, or `Paused`).
    pub async fn wait_for_completion(&self, id: DownloadId) -> Result<DownloadRecord, CoreError> {
        let mut rx = self.subscribe();
        if let Some(rec) = self.store.get(id)? {
            if is_terminal(&rec.status) {
                return Ok(rec);
            }
        } else {
            return Err(CoreError::NotFound(id));
        }

        loop {
            match rx.recv().await {
                Ok(ev) if ev.id == id && is_terminal(&ev.status) => {
                    return self.store.get(id)?.ok_or(CoreError::NotFound(id));
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(rec) = self.store.get(id)? {
                        if is_terminal(&rec.status) {
                            return Ok(rec);
                        }
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return self.store.get(id)?.ok_or(CoreError::NotFound(id));
                }
            }
        }
    }

    /// Gracefully pauses all active downloads and flushes state to `redb`.
    pub async fn shutdown(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self.active_tasks.lock().await;
            tasks
                .drain()
                .map(|(_, task)| {
                    let _ = task.control_tx.send(ControlSignal::Pause);
                    task.handle
                })
                .collect()
        };

        for handle in handles {
            let _ = handle.await;
        }
    }
}

fn is_terminal(status: &DownloadStatus) -> bool {
    matches!(
        status,
        DownloadStatus::Completed
            | DownloadStatus::Failed(_)
            | DownloadStatus::Cancelled
            | DownloadStatus::Paused
    )
}

#[derive(Clone)]
struct TaskContext {
    id: DownloadId,
    explicit_filename: bool,
    config: EngineConfig,
    client: reqwest::Client,
    store: Arc<DownloadStore>,
    global_limiter: Arc<TokenBucket>,
    events_tx: broadcast::Sender<ProgressEvent>,
    active_tasks: Arc<Mutex<HashMap<DownloadId, ActiveTask>>>,
}

async fn run_download_task(ctx: TaskContext, mut control_rx: watch::Receiver<ControlSignal>) {
    let result = execute_download(&ctx, &mut control_rx).await;

    if let Err(err) = result {
        if let Ok(Some(mut record)) = ctx.store.get(ctx.id) {
            match *control_rx.borrow() {
                ControlSignal::Pause => {
                    record.status = DownloadStatus::Paused;
                }
                ControlSignal::Cancel => {
                    record.status = DownloadStatus::Cancelled;
                }
                ControlSignal::Run => {
                    record.status = match err {
                        CoreError::Cancelled => DownloadStatus::Cancelled,
                        other => DownloadStatus::Failed(other.to_string()),
                    };
                }
            }
            record.updated_at_epoch_ms = now_epoch_ms();
            let _ = ctx.store.upsert(&record);
            emit_record_event(&ctx.events_tx, &record, 0, None);
        }
    }

    let mut tasks = ctx.active_tasks.lock().await;
    tasks.remove(&ctx.id);
}

async fn execute_download(
    ctx: &TaskContext,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<(), CoreError> {
    let mut record = ctx.store.get(ctx.id)?.ok_or(CoreError::NotFound(ctx.id))?;
    check_control(control_rx)?;

    // 0. Optional external media tool hook (yt-dlp + ffmpeg) for video/HLS/DASH URLs.
    if record.category == DownloadCategory::VideoMedia || is_media_url(&record.url) {
        let tools = ExternalTools::detect();
        if tools.yt_dlp.is_some() || is_media_url(&record.url) {
            download_with_yt_dlp(
                &tools,
                &mut record,
                Arc::clone(&ctx.store),
                ctx.events_tx.clone(),
                control_rx,
            )
            .await?;

            if let Some(spec) = record.checksum.clone() {
                record.status = DownloadStatus::Verifying;
                record.updated_at_epoch_ms = now_epoch_ms();
                ctx.store.upsert(&record)?;
                emit_record_event(&ctx.events_tx, &record, 0, None);

                let verify_path = record.output_path.clone();
                tokio::task::spawn_blocking(move || checksum::verify_file(&verify_path, &spec))
                    .await
                    .map_err(|e| CoreError::Other(format!("checksum task panicked: {e}")))??;
            }

            record.status = DownloadStatus::Completed;
            record.updated_at_epoch_ms = now_epoch_ms();
            ctx.store.upsert(&record)?;
            emit_record_event(&ctx.events_tx, &record, 0, Some(0));
            return Ok(());
        }
    }

    // 1. Probe metadata with retry on transient errors / 429.
    let probe = probe_with_retry(&ctx.client, &record.url, &record.headers, control_rx).await?;
    check_control(control_rx)?;

    // 2. Validate resume metadata (ETag / Last-Modified / size / range support).
    let is_resuming = !record.segments.is_empty();
    let metadata_changed = is_resuming && has_remote_changed(&record, &probe);

    if metadata_changed {
        info!(id = %record.id, "remote ETag/metadata changed; restarting download cleanly");
        record.segments.clear();
        record.downloaded_bytes = 0;
    }

    // Update filename if not already finalized from a prior probe and output file didn't exist yet.
    if !ctx.explicit_filename
        && !is_resuming
        && record.filename != probe.filename
        && !record.output_path.exists()
    {
        let (unique_name, unique_path) = unique_output_path(&record.output_dir, &probe.filename);
        record.filename = unique_name;
        record.output_path = unique_path;
    }

    record.total_size = probe.total_size;
    record.accept_ranges = probe.accept_ranges;
    record.etag = probe.etag.clone();
    record.last_modified = probe.last_modified.clone();

    let per_download_limiter = Arc::new(TokenBucket::new(record.speed_limit_bps));

    let use_multi_segment = record.accept_ranges && matches!(record.total_size, Some(sz) if sz > 0);

    if use_multi_segment {
        let total_size = record.total_size.unwrap_or(0);
        if record.segments.is_empty() {
            record.segments =
                build_initial_segments(total_size, record.connections, ctx.config.min_split_bytes);
            record.downloaded_bytes = 0;
        }

        record.status = DownloadStatus::Downloading;
        record.updated_at_epoch_ms = now_epoch_ms();
        ctx.store.upsert(&record)?;

        let out_path = record.output_path.clone();
        let file = Arc::new(
            tokio::task::spawn_blocking(move || {
                PositionedFile::open_preallocated(&out_path, Some(total_size))
            })
            .await
            .map_err(|e| CoreError::Other(format!("file open panicked: {e}")))??,
        );
        let coordinator = Arc::new(SegmentCoordinator::new(record.segments.clone()));

        run_multi_segment(
            ctx,
            &mut record,
            &probe,
            file,
            coordinator,
            per_download_limiter,
            control_rx,
        )
        .await?;
    } else {
        // Single-stream fallback (either server doesn't support Range or total_size is unknown).
        record.segments = vec![SegmentState {
            id: 0,
            start: 0,
            current: 0,
            end: record.total_size.unwrap_or(0),
            done: false,
        }];
        record.downloaded_bytes = 0;
        record.status = DownloadStatus::Downloading;
        record.updated_at_epoch_ms = now_epoch_ms();
        ctx.store.upsert(&record)?;

        let out_path = record.output_path.clone();
        let file = Arc::new(
            tokio::task::spawn_blocking(move || PositionedFile::create_truncated(&out_path))
                .await
                .map_err(|e| CoreError::Other(format!("file open panicked: {e}")))??,
        );
        run_single_stream(
            ctx,
            &mut record,
            &probe,
            file,
            per_download_limiter,
            control_rx,
        )
        .await?;
    }

    // 3. Optional checksum verification.
    if let Some(spec) = record.checksum.clone() {
        record.status = DownloadStatus::Verifying;
        record.updated_at_epoch_ms = now_epoch_ms();
        ctx.store.upsert(&record)?;
        emit_record_event(&ctx.events_tx, &record, 0, None);

        let verify_path = record.output_path.clone();
        tokio::task::spawn_blocking(move || checksum::verify_file(&verify_path, &spec))
            .await
            .map_err(|e| CoreError::Other(format!("checksum task panicked: {e}")))??;
    }

    record.status = DownloadStatus::Completed;
    record.updated_at_epoch_ms = now_epoch_ms();
    ctx.store.upsert(&record)?;
    emit_record_event(&ctx.events_tx, &record, 0, Some(0));

    Ok(())
}

fn has_remote_changed(record: &DownloadRecord, probe: &ProbeResult) -> bool {
    if let (Some(old_etag), Some(new_etag)) = (&record.etag, &probe.etag) {
        if old_etag != new_etag {
            return true;
        }
    } else if let (Some(old_lm), Some(new_lm)) = (&record.last_modified, &probe.last_modified) {
        if old_lm != new_lm {
            return true;
        }
    }

    if let (Some(old_sz), Some(new_sz)) = (record.total_size, probe.total_size) {
        if old_sz != new_sz {
            return true;
        }
    }

    record.accept_ranges && !probe.accept_ranges
}

fn build_initial_segments(
    total_size: u64,
    connections: u8,
    min_split_bytes: u64,
) -> Vec<SegmentState> {
    if total_size == 0 {
        return vec![SegmentState {
            id: 0,
            start: 0,
            current: 0,
            end: 0,
            done: true,
        }];
    }

    let min_split = min_split_bytes.max(1);
    let max_by_size = (total_size / min_split).max(1);
    let count = (connections as u64).max(1).min(max_by_size) as usize;

    let chunk = total_size / count as u64;
    let mut segments = Vec::with_capacity(count);
    let mut offset = 0u64;

    for i in 0..count {
        let end = if i + 1 == count {
            total_size
        } else {
            offset + chunk
        };
        segments.push(SegmentState {
            id: i,
            start: offset,
            current: offset,
            end,
            done: false,
        });
        offset = end;
    }

    segments
}

async fn run_multi_segment(
    ctx: &TaskContext,
    record: &mut DownloadRecord,
    probe: &ProbeResult,
    file: Arc<PositionedFile>,
    coordinator: Arc<SegmentCoordinator>,
    per_download_limiter: Arc<TokenBucket>,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<(), CoreError> {
    let header_map = build_header_map(&record.headers)?;
    let worker_count = (record.connections as usize).max(1);
    let done_flag = Arc::new(AtomicBool::new(false));

    let mut worker_handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let w_ctx = WorkerParams {
            client: ctx.client.clone(),
            url: probe.final_url.clone(),
            headers: header_map.clone(),
            file: Arc::clone(&file),
            coordinator: Arc::clone(&coordinator),
            global_limiter: Arc::clone(&ctx.global_limiter),
            download_limiter: Arc::clone(&per_download_limiter),
            control_rx: control_rx.clone(),
            min_split_bytes: ctx.config.min_split_bytes,
            buffer_size: ctx.config.buffer_size.max(4096),
        };
        worker_handles.push(tokio::spawn(
            async move { segment_worker_loop(w_ctx).await },
        ));
    }

    // Periodic progress reporter & redb checkpoint while active (terminates immediately on finish).
    let (reporter_stop_tx, mut reporter_stop_rx) = watch::channel(false);
    let rep_store = Arc::clone(&ctx.store);
    let rep_coord = Arc::clone(&coordinator);
    let rep_tx = ctx.events_tx.clone();
    let rep_record_base = record.clone();
    let rep_done_flag = Arc::clone(&done_flag);

    let reporter_handle = tokio::spawn(async move {
        let mut last_bytes = rep_record_base.downloaded_bytes;
        let mut last_time = Instant::now();
        let mut tick_count: u64 = 0;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if rep_done_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let (segs, downloaded) = rep_coord.snapshot();
                    let now = Instant::now();
                    let elapsed = now.duration_since(last_time).as_secs_f64();
                    let delta = downloaded.saturating_sub(last_bytes);
                    let speed_bps = if elapsed > 0.01 {
                        (delta as f64 / elapsed) as u64
                    } else {
                        0
                    };
                    last_bytes = downloaded;
                    last_time = now;

                    let eta_seconds = match (rep_record_base.total_size, speed_bps) {
                        (Some(total), spd) if spd > 0 && total > downloaded => {
                            Some((total - downloaded) / spd)
                        }
                        _ => None,
                    };

                    let _ = rep_tx.send(ProgressEvent {
                        id: rep_record_base.id,
                        status: DownloadStatus::Downloading,
                        downloaded_bytes: downloaded,
                        total_size: rep_record_base.total_size,
                        speed_bps,
                        eta_seconds,
                        segments: segs.iter().map(SegmentProgress::from).collect(),
                    });

                    tick_count += 1;
                    if tick_count.is_multiple_of(4) {
                        let mut snap = rep_record_base.clone();
                        snap.segments = segs;
                        snap.downloaded_bytes = downloaded;
                        snap.updated_at_epoch_ms = now_epoch_ms();
                        let store_ref = Arc::clone(&rep_store);
                        let _ = tokio::task::spawn_blocking(move || store_ref.upsert(&snap)).await;
                    }
                }
                _ = reporter_stop_rx.changed() => {
                    break;
                }
            }
        }
    });

    let mut first_err: Option<CoreError> = None;
    for handle in worker_handles {
        match handle.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(CoreError::Other(format!("worker panicked: {e}")));
                }
            }
        }
    }

    done_flag.store(true, Ordering::Relaxed);
    let _ = reporter_stop_tx.send(true);
    let _ = reporter_handle.await;

    let sync_file = Arc::clone(&file);
    let _ = tokio::task::spawn_blocking(move || sync_file.sync_data()).await;
    let (segs, downloaded) = coordinator.snapshot();
    record.segments = segs;
    record.downloaded_bytes = downloaded;
    record.updated_at_epoch_ms = now_epoch_ms();
    let rec_snap = record.clone();
    let store_ref = Arc::clone(&ctx.store);
    let _ = tokio::task::spawn_blocking(move || store_ref.upsert(&rec_snap)).await;

    if let Some(err) = first_err {
        return Err(err);
    }

    check_control(control_rx)?;

    if !coordinator.all_done() {
        return Err(CoreError::Other(
            "download stopped before all segments completed".to_string(),
        ));
    }

    ctx.store.upsert(record)?;
    Ok(())
}

struct WorkerParams {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    file: Arc<PositionedFile>,
    coordinator: Arc<SegmentCoordinator>,
    global_limiter: Arc<TokenBucket>,
    download_limiter: Arc<TokenBucket>,
    control_rx: watch::Receiver<ControlSignal>,
    min_split_bytes: u64,
    buffer_size: usize,
}

async fn segment_worker_loop(mut params: WorkerParams) -> Result<(), CoreError> {
    // Reusable fixed-size buffer for this worker (flat RAM ceiling).
    let mut buffer = Vec::with_capacity(params.buffer_size);

    loop {
        check_control(&params.control_rx)?;
        let Some(seg_idx) = params.coordinator.acquire_work(params.min_split_bytes) else {
            return Ok(());
        };

        let res = download_segment_with_retries(&mut params, seg_idx, &mut buffer).await;
        params.coordinator.release_worker(seg_idx);
        res?;
    }
}

async fn download_segment_with_retries(
    params: &mut WorkerParams,
    seg_idx: usize,
    buffer: &mut Vec<u8>,
) -> Result<(), CoreError> {
    let mut attempt: u32 = 0;

    loop {
        check_control(&params.control_rx)?;
        let Some((current, end, done)) = params.coordinator.segment_bounds(seg_idx) else {
            return Ok(());
        };
        if done || current >= end {
            params.coordinator.mark_done(seg_idx);
            return Ok(());
        }

        match stream_segment_once(params, seg_idx, current, end, buffer).await {
            Ok(()) => return Ok(()),
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(err) => {
                if attempt >= MAX_RETRIES {
                    return Err(err);
                }
                attempt += 1;
                let backoff = compute_backoff(attempt, &err);
                warn!(seg_idx, attempt, ?backoff, error = %err, "segment error, retrying");
                sleep_interruptible(backoff, &mut params.control_rx).await?;
            }
        }
    }
}

async fn stream_segment_once(
    params: &mut WorkerParams,
    seg_idx: usize,
    start_offset: u64,
    initial_end: u64,
    buffer: &mut Vec<u8>,
) -> Result<(), CoreError> {
    buffer.clear();
    let mut headers = params.headers.clone();
    let range_val = format!("bytes={}-{}", start_offset, initial_end - 1);
    headers.insert(
        RANGE,
        HeaderValue::from_str(&range_val)
            .map_err(|e| CoreError::Other(format!("invalid range header: {e}")))?,
    );

    let resp = tokio::select! {
        res = params.client.get(&params.url).headers(headers).send() => res?,
        _ = params.control_rx.changed() => {
            return Err(CoreError::Cancelled);
        }
    };

    let status = resp.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_secs = parse_retry_after(resp.headers());
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: retry_secs
                .map(|s| format!("retry-after:{s}"))
                .unwrap_or_else(|| "rate limited".to_string()),
        });
    }
    let valid_status = if start_offset > 0 {
        status == StatusCode::PARTIAL_CONTENT
    } else {
        status == StatusCode::PARTIAL_CONTENT || status == StatusCode::OK
    };
    if !valid_status {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: format!("unexpected HTTP status {status} for range request"),
        });
    }

    let mut stream = resp.bytes_stream();

    loop {
        let next_chunk = tokio::select! {
            chunk = stream.next() => chunk,
            _ = params.control_rx.changed() => {
                flush_segment_buffer(params, seg_idx, buffer).await?;
                return Err(CoreError::Cancelled);
            }
        };

        match next_chunk {
            Some(Ok(bytes)) => {
                let mut slice = bytes.as_ref();
                while !slice.is_empty() {
                    let (_, cur_end, done) = params
                        .coordinator
                        .segment_bounds(seg_idx)
                        .unwrap_or((0, 0, true));
                    if done {
                        flush_segment_buffer(params, seg_idx, buffer).await?;
                        return Ok(());
                    }

                    let space = params.buffer_size.saturating_sub(buffer.len());
                    let take = slice.len().min(space);
                    buffer.extend_from_slice(&slice[..take]);
                    slice = &slice[take..];

                    if buffer.len() >= params.buffer_size {
                        let len = buffer.len() as u64;
                        params.download_limiter.acquire(len).await;
                        params.global_limiter.acquire(len).await;

                        let still_remaining = flush_segment_buffer(params, seg_idx, buffer).await?;
                        if !still_remaining {
                            return Ok(());
                        }
                    }

                    // Stop early if work stealing shrunk our end boundary.
                    let (cur_pos, new_end, now_done) = params
                        .coordinator
                        .segment_bounds(seg_idx)
                        .unwrap_or((0, cur_end, true));
                    if now_done || cur_pos + buffer.len() as u64 >= new_end {
                        let len = buffer.len() as u64;
                        if len > 0 {
                            params.download_limiter.acquire(len).await;
                            params.global_limiter.acquire(len).await;
                        }
                        flush_segment_buffer(params, seg_idx, buffer).await?;
                        return Ok(());
                    }
                }
            }
            Some(Err(e)) => {
                flush_segment_buffer(params, seg_idx, buffer).await?;
                return Err(CoreError::Http(e));
            }
            None => {
                let len = buffer.len() as u64;
                if len > 0 {
                    params.download_limiter.acquire(len).await;
                    params.global_limiter.acquire(len).await;
                }
                flush_segment_buffer(params, seg_idx, buffer).await?;

                let (cur, end, done) = params
                    .coordinator
                    .segment_bounds(seg_idx)
                    .unwrap_or((0, 0, true));
                if !done && cur < end {
                    return Err(CoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!("stream ended early at {cur}/{end}"),
                    )));
                }
                return Ok(());
            }
        }
    }
}

/// Flushes buffered bytes directly to disk at the segment's current offset on Tokio's blocking pool.
/// Returns `true` if the segment still has remaining bytes after flushing.
async fn flush_segment_buffer(
    params: &WorkerParams,
    seg_idx: usize,
    buffer: &mut Vec<u8>,
) -> Result<bool, CoreError> {
    if buffer.is_empty() {
        let (_, _, done) = params
            .coordinator
            .segment_bounds(seg_idx)
            .unwrap_or((0, 0, true));
        return Ok(!done);
    }

    let Some((offset, to_write)) = params.coordinator.claim_write(seg_idx, buffer.len()) else {
        buffer.clear();
        return Ok(false);
    };

    if to_write > 0 {
        let owned = std::mem::take(buffer);
        let (mut returned, res) = params.file.write_chunk_async(offset, owned, to_write).await;
        if returned.capacity() < params.buffer_size {
            returned.reserve(params.buffer_size);
        }
        *buffer = returned;
        if let Err(err) = res {
            params.coordinator.rollback_write(seg_idx, offset, to_write);
            return Err(err);
        }
    } else {
        buffer.clear();
    }

    let (cur, end, done) = params
        .coordinator
        .segment_bounds(seg_idx)
        .unwrap_or((0, 0, true));
    Ok(!done && cur < end)
}

async fn run_single_stream(
    ctx: &TaskContext,
    record: &mut DownloadRecord,
    probe: &ProbeResult,
    file: Arc<PositionedFile>,
    per_download_limiter: Arc<TokenBucket>,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<(), CoreError> {
    let headers = build_header_map(&record.headers)?;
    let buf_size = ctx.config.buffer_size.max(4096);
    let mut buffer = Vec::with_capacity(buf_size);
    let mut attempt: u32 = 0;

    loop {
        check_control(control_rx)?;
        buffer.clear();
        let mut downloaded: u64 = 0;

        let resp_res = tokio::select! {
            res = ctx.client.get(&probe.final_url).headers(headers.clone()).send() => res,
            _ = control_rx.changed() => return Err(CoreError::Cancelled),
        };

        let resp = match resp_res {
            Ok(r) => r,
            Err(e) => {
                if attempt >= MAX_RETRIES {
                    return Err(CoreError::Http(e));
                }
                attempt += 1;
                let backoff = compute_backoff(attempt, &CoreError::Other(e.to_string()));
                sleep_interruptible(backoff, control_rx).await?;
                continue;
            }
        };

        let status = resp.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_secs = parse_retry_after(resp.headers());
            let err = CoreError::HttpStatus {
                status: status.as_u16(),
                message: retry_secs
                    .map(|s| format!("retry-after:{s}"))
                    .unwrap_or_else(|| "rate limited".to_string()),
            };
            if attempt >= MAX_RETRIES {
                return Err(err);
            }
            attempt += 1;
            let backoff = compute_backoff(attempt, &err);
            sleep_interruptible(backoff, control_rx).await?;
            continue;
        }

        if !status.is_success() {
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                message: format!("single-stream HTTP {status}"),
            });
        }

        let expected_len = resp.content_length().or(record.total_size);
        if record.total_size.is_none() {
            record.total_size = expected_len;
        }

        let mut stream = resp.bytes_stream();
        let mut last_report_time = Instant::now();
        let mut last_report_bytes = 0u64;
        let mut stream_err: Option<CoreError> = None;

        loop {
            let next_chunk = tokio::select! {
                chunk = stream.next() => chunk,
                _ = control_rx.changed() => return Err(CoreError::Cancelled),
            };

            match next_chunk {
                Some(Ok(bytes)) => {
                    let mut slice = bytes.as_ref();
                    while !slice.is_empty() {
                        let space = buf_size.saturating_sub(buffer.len());
                        let take = slice.len().min(space);
                        buffer.extend_from_slice(&slice[..take]);
                        slice = &slice[take..];

                        if buffer.len() >= buf_size {
                            let len = buffer.len();
                            per_download_limiter.acquire(len as u64).await;
                            ctx.global_limiter.acquire(len as u64).await;
                            let owned = std::mem::take(&mut buffer);
                            let (mut returned, res) =
                                file.write_chunk_async(downloaded, owned, len).await;
                            if returned.capacity() < buf_size {
                                returned.reserve(buf_size);
                            }
                            buffer = returned;
                            res?;
                            downloaded += len as u64;
                        }
                    }

                    let now = Instant::now();
                    if now.duration_since(last_report_time) >= Duration::from_millis(250) {
                        let current_total = downloaded + buffer.len() as u64;
                        let elapsed = now.duration_since(last_report_time).as_secs_f64();
                        let speed = ((current_total.saturating_sub(last_report_bytes)) as f64
                            / elapsed.max(0.01)) as u64;
                        last_report_time = now;
                        last_report_bytes = current_total;

                        record.downloaded_bytes = current_total;
                        record.segments = vec![SegmentState {
                            id: 0,
                            start: 0,
                            current: current_total,
                            end: record.total_size.unwrap_or(current_total),
                            done: false,
                        }];
                        let eta = record.total_size.and_then(|t| {
                            if speed > 0 && t > current_total {
                                Some((t - current_total) / speed)
                            } else {
                                None
                            }
                        });
                        emit_record_event(&ctx.events_tx, record, speed, eta);
                    }
                }
                Some(Err(e)) => {
                    stream_err = Some(CoreError::Http(e));
                    break;
                }
                None => {
                    if !buffer.is_empty() {
                        let len = buffer.len();
                        per_download_limiter.acquire(len as u64).await;
                        ctx.global_limiter.acquire(len as u64).await;
                        let owned = std::mem::take(&mut buffer);
                        let (mut returned, res) =
                            file.write_chunk_async(downloaded, owned, len).await;
                        if returned.capacity() < buf_size {
                            returned.reserve(buf_size);
                        }
                        buffer = returned;
                        res?;
                        downloaded += len as u64;
                    }
                    break;
                }
            }
        }

        if let Some(err) = stream_err {
            if attempt >= MAX_RETRIES {
                return Err(err);
            }
            attempt += 1;
            let backoff = compute_backoff(attempt, &err);
            sleep_interruptible(backoff, control_rx).await?;
            continue;
        }

        if let Some(exp) = expected_len {
            if downloaded < exp {
                let err = CoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("single-stream ended early at {downloaded}/{exp}"),
                ));
                if attempt >= MAX_RETRIES {
                    return Err(err);
                }
                attempt += 1;
                let backoff = compute_backoff(attempt, &err);
                sleep_interruptible(backoff, control_rx).await?;
                continue;
            }
        }

        let sync_file = Arc::clone(&file);
        let _ = tokio::task::spawn_blocking(move || sync_file.sync_data()).await;
        record.total_size = record.total_size.or(Some(downloaded));
        record.downloaded_bytes = downloaded;
        record.segments = vec![SegmentState {
            id: 0,
            start: 0,
            current: downloaded,
            end: downloaded,
            done: true,
        }];
        record.updated_at_epoch_ms = now_epoch_ms();
        ctx.store.upsert(record)?;
        return Ok(());
    }
}

async fn probe_with_retry(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<ProbeResult, CoreError> {
    let mut attempt = 0u32;
    loop {
        check_control(control_rx)?;
        let res = tokio::select! {
            p = probe_url(client, url, headers) => p,
            _ = control_rx.changed() => return Err(CoreError::Cancelled),
        };
        match res {
            Ok(p) => return Ok(p),
            Err(err) => {
                let retryable = matches!(
                    err,
                    CoreError::Http(_)
                        | CoreError::HttpStatus { status: 429, .. }
                        | CoreError::HttpStatus {
                            status: 500..=599,
                            ..
                        }
                );
                if !retryable || attempt >= 4 {
                    return Err(err);
                }
                attempt += 1;
                let backoff = compute_backoff(attempt, &err);
                sleep_interruptible(backoff, control_rx).await?;
            }
        }
    }
}

fn check_control(control_rx: &watch::Receiver<ControlSignal>) -> Result<(), CoreError> {
    match *control_rx.borrow() {
        ControlSignal::Run => Ok(()),
        ControlSignal::Pause | ControlSignal::Cancel => Err(CoreError::Cancelled),
    }
}

async fn sleep_interruptible(
    duration: Duration,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<(), CoreError> {
    tokio::select! {
        _ = tokio::time::sleep(duration) => check_control(control_rx),
        _ = control_rx.changed() => Err(CoreError::Cancelled),
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn compute_backoff(attempt: u32, err: &CoreError) -> Duration {
    if let CoreError::HttpStatus {
        status: 429,
        message,
    } = err
    {
        if let Some(raw) = message.strip_prefix("retry-after:") {
            if let Ok(secs) = raw.trim().parse::<u64>() {
                return Duration::from_secs(secs.min(30));
            }
        }
    }
    let ms = 150u64.saturating_mul(1u64 << attempt.min(6));
    Duration::from_millis(ms.min(10_000))
}

fn emit_record_event(
    tx: &broadcast::Sender<ProgressEvent>,
    record: &DownloadRecord,
    speed_bps: u64,
    eta_seconds: Option<u64>,
) {
    let _ = tx.send(ProgressEvent {
        id: record.id,
        status: record.status.clone(),
        downloaded_bytes: record.downloaded_bytes,
        total_size: record.total_size,
        speed_bps,
        eta_seconds,
        segments: record.segments.iter().map(SegmentProgress::from).collect(),
    });
}

pub fn default_db_path(base_dir: &Path) -> PathBuf {
    base_dir.join("rustydm.redb")
}
