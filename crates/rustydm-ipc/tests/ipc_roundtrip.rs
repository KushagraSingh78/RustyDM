use std::sync::Arc;
use std::time::Duration;

use rustydm_core::{DownloadCategory, DownloadEngine, DownloadStatus, EngineConfig};
use rustydm_ipc::protocol::AddParams;
use rustydm_ipc::{IpcClient, IpcServer};
use tokio::sync::watch;
use uuid::Uuid;

fn unique_test_endpoint() -> String {
    let id = Uuid::new_v4();
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\rustydm-test-{id}")
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("rustydm-test-{id}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

#[tokio::test]
async fn ipc_roundtrip_add_list_status_pause_resume_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig {
            db_path: tmp.path().join("ipc.redb"),
            ..EngineConfig::default()
        })
        .await
        .unwrap(),
    );

    let endpoint = unique_test_endpoint();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::channel(8);

    let srv_endpoint = endpoint.clone();
    let srv_engine = Arc::clone(&engine);
    let srv_handle = tokio::spawn(async move {
        let _ =
            IpcServer::serve_with_prompt(srv_endpoint, srv_engine, Some(prompt_tx), shutdown_rx)
                .await;
    });

    // Give listener a moment to bind.
    tokio::time::sleep(Duration::from_millis(40)).await;

    let client = IpcClient::connect(&endpoint).await.unwrap();
    let initial = client.list().await.unwrap();
    assert!(initial.is_empty());

    let prompt_res = client
        .prompt_add(AddParams {
            url: "https://example.com/big.iso".to_string(),
            output_dir: tmp.path().to_path_buf(),
            filename: Some("big.iso".to_string()),
            connections: Some(8),
            speed_limit_bps: None,
            headers: vec![],
            checksum: None,
            category: DownloadCategory::General,
            auto_start: true,
        })
        .await
        .unwrap();
    assert!(prompt_res.ok);
    assert!(prompt_res.prompted);
    let prompted_params = prompt_rx.recv().await.unwrap();
    assert_eq!(prompted_params.url, "https://example.com/big.iso");

    let added = client
        .add(AddParams {
            url: "https://example.com/archive.tar.gz".to_string(),
            output_dir: tmp.path().to_path_buf(),
            filename: Some("archive.tar.gz".to_string()),
            connections: Some(4),
            speed_limit_bps: Some(500_000),
            headers: vec![("X-Test".to_string(), "1".to_string())],
            checksum: None,
            category: DownloadCategory::General,
            auto_start: false,
        })
        .await
        .unwrap();

    assert_eq!(added.filename, "archive.tar.gz");
    assert_eq!(added.status, DownloadStatus::Queued);

    let list = client.list().await.unwrap();
    assert_eq!(list.len(), 1);

    let status = client.status(added.id).await.unwrap();
    assert_eq!(status.id, added.id);

    client.pause(added.id).await.unwrap();
    let paused = client.status(added.id).await.unwrap();
    assert_eq!(paused.status, DownloadStatus::Paused);

    client.set_global_limit(Some(1_048_576)).await.unwrap();
    assert_eq!(client.global_limit().await.unwrap(), Some(1_048_576));

    client.cancel(added.id).await.unwrap();
    let cancelled = client.status(added.id).await.unwrap();
    assert_eq!(cancelled.status, DownloadStatus::Cancelled);

    client.delete(added.id, false).await.unwrap();
    assert!(client.list().await.unwrap().is_empty());

    let _ = shutdown_tx.send(true);
    engine.shutdown().await;
    let _ = srv_handle.await;
}
