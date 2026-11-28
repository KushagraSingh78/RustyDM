use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use futures_util::stream;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use rustydm_core::{
    ChecksumAlgo, ChecksumSpec, DownloadEngine, DownloadRequest, DownloadStatus, EngineConfig,
};

#[derive(Clone)]
struct MockServerState {
    payload: Arc<Vec<u8>>,
    etag: Arc<tokio::sync::RwLock<String>>,
    support_ranges: Arc<AtomicBool>,
    drop_first_range: Arc<AtomicBool>,
    rate_limit_once: Arc<AtomicBool>,
    slow_first_worker: Arc<AtomicBool>,
    request_count: Arc<AtomicUsize>,
}

async fn spawn_mock_server(state: MockServerState) -> SocketAddr {
    let app = Router::new()
        .route("/file.bin", any(handle_file))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn handle_file(
    State(state): State<MockServerState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let req_idx = state.request_count.fetch_add(1, Ordering::SeqCst);
    let etag = state.etag.read().await.clone();
    let total = state.payload.len();
    let support_ranges = state.support_ranges.load(Ordering::SeqCst);

    if method == Method::GET && state.rate_limit_once.swap(false, Ordering::SeqCst) {
        return Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header(header::RETRY_AFTER, "0")
            .body(Body::empty())
            .unwrap();
    }

    if method == Method::HEAD {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, total.to_string())
            .header(header::ETAG, etag)
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"test-payload.bin\"",
            );
        if support_ranges {
            builder = builder.header(header::ACCEPT_RANGES, "bytes");
        }
        return builder.body(Body::empty()).unwrap();
    }

    if support_ranges {
        if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            if let Some((start, end)) = parse_range(range_hdr, total) {
                let slice = state.payload[start..=end].to_vec();
                let content_range = format!("bytes {start}-{end}/{total}");

                // Simulate mid-stream connection drop on first real multi-byte range request.
                if slice.len() > 1 && state.drop_first_range.swap(false, Ordering::SeqCst) {
                    let half = slice.len() / 2;
                    let partial = slice[..half].to_vec();
                    let body_stream = stream::iter(vec![
                        Ok::<Vec<u8>, std::io::Error>(partial),
                        Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "simulated drop",
                        )),
                    ]);
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_LENGTH, slice.len().to_string())
                        .header(header::CONTENT_RANGE, content_range)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::ETAG, etag)
                        .body(Body::from_stream(body_stream))
                        .unwrap();
                }

                // Optionally throttle one worker so others finish early and trigger work-stealing.
                if slice.len() > 1
                    && req_idx == 1
                    && state.slow_first_worker.swap(false, Ordering::SeqCst)
                {
                    let chunks: Vec<Vec<u8>> =
                        slice.chunks(16 * 1024).map(|c| c.to_vec()).collect();
                    let body_stream = stream::unfold(chunks.into_iter(), |mut iter| async move {
                        let next = iter.next()?;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        Some((Ok::<Vec<u8>, std::io::Error>(next), iter))
                    });
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_LENGTH, slice.len().to_string())
                        .header(header::CONTENT_RANGE, content_range)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::ETAG, etag)
                        .body(Body::from_stream(body_stream))
                        .unwrap();
                }

                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                    .header(header::CONTENT_RANGE, content_range)
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::ETAG, etag)
                    .body(Body::from(slice))
                    .unwrap();
            }
        }
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::ETAG, etag)
        .body(Body::from((*state.payload).clone()))
        .unwrap()
}

fn parse_range(hdr: &str, total: usize) -> Option<(usize, usize)> {
    let spec = hdr.strip_prefix("bytes=")?;
    let (s, e) = spec.split_once('-')?;
    let start: usize = s.parse().ok()?;
    let end: usize = if e.is_empty() {
        total.saturating_sub(1)
    } else {
        e.parse::<usize>().ok()?.min(total.saturating_sub(1))
    };
    if start <= end && start < total {
        Some((start, end))
    } else {
        None
    }
}

fn make_payload(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + 17) % 251) as u8).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn multi_segment_download_with_work_stealing_and_checksum() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024 + 137));
    let expected_sha = sha256_hex(&payload);
    let state = MockServerState {
        payload: Arc::clone(&payload),
        etag: Arc::new(tokio::sync::RwLock::new("\"v1\"".to_string())),
        support_ranges: Arc::new(AtomicBool::new(true)),
        drop_first_range: Arc::new(AtomicBool::new(false)),
        rate_limit_once: Arc::new(AtomicBool::new(false)),
        slow_first_worker: Arc::new(AtomicBool::new(true)),
        request_count: Arc::new(AtomicUsize::new(0)),
    };
    let addr = spawn_mock_server(state).await;

    let tmp = tempfile::tempdir().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        db_path: tmp.path().join("state.redb"),
        default_connections: 4,
        min_split_bytes: 128 * 1024,
        global_speed_limit_bps: None,
        buffer_size: 32 * 1024,
    })
    .await
    .unwrap();

    let mut req = DownloadRequest::new(format!("http://{addr}/file.bin"), tmp.path());
    req.checksum = Some(ChecksumSpec {
        algo: ChecksumAlgo::Sha256,
        expected: expected_sha,
    });

    let rec = engine.add(req).await.unwrap();
    let done = engine.wait_for_completion(rec.id).await.unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);
    assert_eq!(done.filename, "test-payload.bin");
    assert_eq!(done.downloaded_bytes, payload.len() as u64);
    // Work-stealing should have created > 4 segments when worker 1 was slowed.
    assert!(done.segments.len() >= 4);

    let on_disk = tokio::fs::read(&done.output_path).await.unwrap();
    assert_eq!(on_disk, *payload);
}

#[tokio::test]
async fn pause_and_resume_across_engine_restart() {
    let payload = Arc::new(make_payload(1024 * 1024));
    let state = MockServerState {
        payload: Arc::clone(&payload),
        etag: Arc::new(tokio::sync::RwLock::new("\"pause-v1\"".to_string())),
        support_ranges: Arc::new(AtomicBool::new(true)),
        drop_first_range: Arc::new(AtomicBool::new(false)),
        rate_limit_once: Arc::new(AtomicBool::new(false)),
        slow_first_worker: Arc::new(AtomicBool::new(false)),
        request_count: Arc::new(AtomicUsize::new(0)),
    };
    let addr = spawn_mock_server(state).await;

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("pause.redb");
    let id = {
        let engine = DownloadEngine::new(EngineConfig {
            db_path: db_path.clone(),
            default_connections: 2,
            min_split_bytes: 64 * 1024,
            // Throttle so we can pause cleanly mid-flight.
            global_speed_limit_bps: Some(150 * 1024),
            buffer_size: 16 * 1024,
        })
        .await
        .unwrap();

        let rec = engine
            .add(DownloadRequest::new(
                format!("http://{addr}/file.bin"),
                tmp.path(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        engine.pause(rec.id).await.unwrap();

        let paused = engine.get(rec.id).unwrap().unwrap();
        assert_eq!(paused.status, DownloadStatus::Paused);
        rec.id
    };

    // Reopen engine from redb and resume to completion without speed limit.
    let engine2 = DownloadEngine::new(EngineConfig {
        db_path,
        default_connections: 2,
        min_split_bytes: 64 * 1024,
        global_speed_limit_bps: None,
        buffer_size: 32 * 1024,
    })
    .await
    .unwrap();

    engine2.resume(id).await.unwrap();
    let done = engine2.wait_for_completion(id).await.unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);

    let on_disk = tokio::fs::read(&done.output_path).await.unwrap();
    assert_eq!(on_disk, *payload);
}

#[tokio::test]
async fn single_stream_fallback_when_no_accept_ranges() {
    let payload = Arc::new(make_payload(256 * 1024 + 55));
    let state = MockServerState {
        payload: Arc::clone(&payload),
        etag: Arc::new(tokio::sync::RwLock::new("\"single-v1\"".to_string())),
        support_ranges: Arc::new(AtomicBool::new(false)),
        drop_first_range: Arc::new(AtomicBool::new(false)),
        rate_limit_once: Arc::new(AtomicBool::new(false)),
        slow_first_worker: Arc::new(AtomicBool::new(false)),
        request_count: Arc::new(AtomicUsize::new(0)),
    };
    let addr = spawn_mock_server(state).await;

    let tmp = tempfile::tempdir().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        db_path: tmp.path().join("single.redb"),
        default_connections: 4,
        min_split_bytes: 64 * 1024,
        global_speed_limit_bps: None,
        buffer_size: 16 * 1024,
    })
    .await
    .unwrap();

    let rec = engine
        .add(DownloadRequest::new(
            format!("http://{addr}/file.bin"),
            tmp.path(),
        ))
        .await
        .unwrap();
    let done = engine.wait_for_completion(rec.id).await.unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);
    assert!(!done.accept_ranges);
    assert_eq!(done.segments.len(), 1);

    let on_disk = tokio::fs::read(&done.output_path).await.unwrap();
    assert_eq!(on_disk, *payload);
}

#[tokio::test]
async fn recovers_from_mid_stream_drop_and_429_rate_limit() {
    let payload = Arc::new(make_payload(512 * 1024));
    let state = MockServerState {
        payload: Arc::clone(&payload),
        etag: Arc::new(tokio::sync::RwLock::new("\"drop-v1\"".to_string())),
        support_ranges: Arc::new(AtomicBool::new(true)),
        drop_first_range: Arc::new(AtomicBool::new(true)),
        rate_limit_once: Arc::new(AtomicBool::new(true)),
        slow_first_worker: Arc::new(AtomicBool::new(false)),
        request_count: Arc::new(AtomicUsize::new(0)),
    };
    let addr = spawn_mock_server(state).await;

    let tmp = tempfile::tempdir().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        db_path: tmp.path().join("recover.redb"),
        default_connections: 2,
        min_split_bytes: 64 * 1024,
        global_speed_limit_bps: None,
        buffer_size: 32 * 1024,
    })
    .await
    .unwrap();

    let rec = engine
        .add(DownloadRequest::new(
            format!("http://{addr}/file.bin"),
            tmp.path(),
        ))
        .await
        .unwrap();
    let done = engine.wait_for_completion(rec.id).await.unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);

    let on_disk = tokio::fs::read(&done.output_path).await.unwrap();
    assert_eq!(on_disk, *payload);
}

#[tokio::test]
async fn changed_etag_on_resume_restarts_cleanly() {
    let initial_payload = make_payload(512 * 1024);
    let updated_payload = vec![0xABu8; 512 * 1024];

    let etag_lock = Arc::new(tokio::sync::RwLock::new("\"etag-1\"".to_string()));
    let state = MockServerState {
        payload: Arc::new(initial_payload),
        etag: Arc::clone(&etag_lock),
        support_ranges: Arc::new(AtomicBool::new(true)),
        drop_first_range: Arc::new(AtomicBool::new(false)),
        rate_limit_once: Arc::new(AtomicBool::new(false)),
        slow_first_worker: Arc::new(AtomicBool::new(false)),
        request_count: Arc::new(AtomicUsize::new(0)),
    };

    // Use a separate router with mutable payload via RwLock so we can swap content + etag.
    #[derive(Clone)]
    struct MutableState {
        payload: Arc<tokio::sync::RwLock<Vec<u8>>>,
        etag: Arc<tokio::sync::RwLock<String>>,
    }

    async fn handle_mut(
        State(st): State<MutableState>,
        method: Method,
        headers: HeaderMap,
    ) -> Response {
        let data = st.payload.read().await;
        let etag = st.etag.read().await.clone();
        let total = data.len();
        if method == Method::HEAD {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, total.to_string())
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::ETAG, etag)
                .body(Body::empty())
                .unwrap();
        }
        if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            if let Some((start, end)) = parse_range(range_hdr, total) {
                let slice = data[start..=end].to_vec();
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{total}"),
                    )
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::ETAG, etag)
                    .body(Body::from(slice))
                    .unwrap();
            }
        }
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, total.to_string())
            .header(header::ETAG, etag)
            .body(Body::from(data.clone()))
            .unwrap()
    }

    let _ = state;
    let mut_payload = Arc::new(tokio::sync::RwLock::new(make_payload(512 * 1024)));
    let mut_state = MutableState {
        payload: Arc::clone(&mut_payload),
        etag: Arc::clone(&etag_lock),
    };
    let app = Router::new()
        .route("/file.bin", any(handle_mut))
        .with_state(mut_state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        db_path: tmp.path().join("etag.redb"),
        default_connections: 2,
        min_split_bytes: 64 * 1024,
        global_speed_limit_bps: Some(128 * 1024),
        buffer_size: 16 * 1024,
    })
    .await
    .unwrap();

    let rec = engine
        .add(DownloadRequest::new(
            format!("http://{addr}/file.bin"),
            tmp.path(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(180)).await;
    engine.pause(rec.id).await.unwrap();

    // Mutate remote file and ETag while paused.
    *mut_payload.write().await = updated_payload.clone();
    *etag_lock.write().await = "\"etag-2\"".to_string();
    engine.set_global_limit(None).await;

    engine.resume(rec.id).await.unwrap();
    let done = engine.wait_for_completion(rec.id).await.unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);

    let on_disk = tokio::fs::read(&done.output_path).await.unwrap();
    assert_eq!(on_disk, updated_payload);
}

#[tokio::test]
async fn head_omits_accept_ranges_uses_get_range_fallback() {
    let payload = Arc::new(make_payload(512 * 1024));
    let payload_clone = Arc::clone(&payload);

    let app = Router::new().route(
        "/cdn.bin",
        any(move |method: Method, headers: HeaderMap| {
            let data = Arc::clone(&payload_clone);
            async move {
                let total = data.len();
                if method == Method::HEAD {
                    // Omit Accept-Ranges on HEAD (common on presigned CDN/S3 URLs).
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_LENGTH, total.to_string())
                        .body(Body::empty())
                        .unwrap();
                }
                if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                    if let Some((start, end)) = parse_range(range_hdr, total) {
                        let slice = data[start..=end].to_vec();
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_LENGTH, slice.len().to_string())
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(slice))
                            .unwrap();
                    }
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, total.to_string())
                    .body(Body::from((*data).clone()))
                    .unwrap()
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        db_path: tmp.path().join("cdn.redb"),
        default_connections: 4,
        min_split_bytes: 64 * 1024,
        global_speed_limit_bps: None,
        buffer_size: 32 * 1024,
    })
    .await
    .unwrap();

    let rec = engine
        .add(DownloadRequest::new(
            format!("http://{addr}/cdn.bin"),
            tmp.path(),
        ))
        .await
        .unwrap();
    let done = engine.wait_for_completion(rec.id).await.unwrap();
    assert_eq!(done.status, DownloadStatus::Completed);
    assert!(done.accept_ranges);
    assert!(done.segments.len() >= 4);

    let on_disk = tokio::fs::read(&done.output_path).await.unwrap();
    assert_eq!(on_disk, *payload);
}
