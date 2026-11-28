use std::sync::Arc;

use rustydm_core::{ChecksumSpec, DownloadEngine, DownloadRequest};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use crate::error::IpcError;
use crate::protocol::{
    AckResult, AddParams, DeleteParams, IdParams, LimitResult, PromptAddResult, RpcNotification,
    RpcRequest, RpcResponse, SetLimitParams, StatusResult,
};
use crate::transport::{LineConnection, StreamInner};

pub struct IpcServer;

impl IpcServer {
    pub async fn serve(
        endpoint: String,
        engine: Arc<DownloadEngine>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), IpcError> {
        Self::serve_with_prompt(endpoint, engine, None, shutdown_rx).await
    }

    pub async fn serve_with_prompt(
        endpoint: String,
        engine: Arc<DownloadEngine>,
        prompt_tx: Option<mpsc::Sender<AddParams>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), IpcError> {
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;

            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&endpoint)?;

            loop {
                tokio::select! {
                    res = server.connect() => {
                        res?;
                        let connected = server;
                        server = ServerOptions::new().create(&endpoint)?;
                        let eng = Arc::clone(&engine);
                        let p_tx = prompt_tx.clone();
                        let sub_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let conn = LineConnection::new(StreamInner::Server(connected));
                            if let Err(err) = handle_connection(conn, eng, p_tx, sub_shutdown).await {
                                debug!(error = %err, "IPC connection ended");
                            }
                        });
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            Ok(())
        }

        #[cfg(unix)]
        {
            let path = std::path::Path::new(&endpoint);
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }

            let listener = tokio::net::UnixListener::bind(&endpoint)?;
            loop {
                tokio::select! {
                    res = listener.accept() => {
                        let (stream, _) = res?;
                        let eng = Arc::clone(&engine);
                        let p_tx = prompt_tx.clone();
                        let sub_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let conn = LineConnection::new(StreamInner::Unix(stream));
                            if let Err(err) = handle_connection(conn, eng, p_tx, sub_shutdown).await {
                                debug!(error = %err, "IPC connection ended");
                            }
                        });
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(path);
            Ok(())
        }
    }
}

async fn handle_connection(
    conn: LineConnection,
    engine: Arc<DownloadEngine>,
    prompt_tx: Option<mpsc::Sender<AddParams>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), IpcError> {
    let conn = Arc::new(conn);

    loop {
        let line = tokio::select! {
            res = conn.read_line() => res?,
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return Ok(());
                }
                continue;
            }
        };

        let Some(line) = line else {
            return Ok(());
        };
        if line.trim().is_empty() {
            continue;
        }

        let req: RpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = RpcResponse::err(Value::Null, -32700, format!("parse error: {e}"));
                let json = serde_json::to_string(&resp)?;
                conn.write_line(&json).await?;
                continue;
            }
        };

        let id = req.id.clone().unwrap_or(Value::Null);
        if req.method == "subscribe" {
            let ack = RpcResponse::ok(id, serde_json::to_value(AckResult { ok: true })?);
            conn.write_line(&serde_json::to_string(&ack)?).await?;
            stream_events(Arc::clone(&conn), Arc::clone(&engine), shutdown_rx).await?;
            return Ok(());
        }

        let resp = dispatch(&engine, prompt_tx.as_ref(), id, &req.method, req.params).await;
        let json = serde_json::to_string(&resp)?;
        conn.write_line(&json).await?;
    }
}

async fn stream_events(
    conn: Arc<LineConnection>,
    engine: Arc<DownloadEngine>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), IpcError> {
    let mut rx = engine.subscribe();

    loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(progress) => {
                        let notif = RpcNotification::new(
                            "progress",
                            serde_json::to_value(progress)?,
                        );
                        let line = serde_json::to_string(&notif)?;
                        if conn.write_line(&line).await.is_err() {
                            return Ok(());
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "IPC subscriber lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            read_res = conn.read_line() => {
                match read_res {
                    Ok(None) | Err(_) => return Ok(()),
                    Ok(Some(_)) => {}
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

async fn dispatch(
    engine: &DownloadEngine,
    prompt_tx: Option<&mpsc::Sender<AddParams>>,
    id: Value,
    method: &str,
    params: Value,
) -> RpcResponse {
    match dispatch_inner(engine, prompt_tx, method, params).await {
        Ok(val) => RpcResponse::ok(id, val),
        Err(err) => RpcResponse::err(id, -32000, err.to_string()),
    }
}

async fn dispatch_inner(
    engine: &DownloadEngine,
    prompt_tx: Option<&mpsc::Sender<AddParams>>,
    method: &str,
    params: Value,
) -> Result<Value, IpcError> {
    match method {
        "add" => {
            let p: AddParams = serde_json::from_value(params)?;
            let rec = add_params_to_engine(engine, p).await?;
            Ok(serde_json::to_value(rec)?)
        }
        "prompt_add" => {
            let p: AddParams = serde_json::from_value(params)?;
            let fallback_params = if let Some(tx) = prompt_tx {
                let fname = p.filename.clone();
                match tx.send(p).await {
                    Ok(()) => {
                        return Ok(serde_json::to_value(PromptAddResult {
                            ok: true,
                            prompted: true,
                            id: None,
                            filename: fname,
                        })?);
                    }
                    Err(send_err) => send_err.0,
                }
            } else {
                p
            };
            let rec = add_params_to_engine(engine, fallback_params).await?;
            Ok(serde_json::to_value(PromptAddResult {
                ok: true,
                prompted: false,
                id: Some(rec.id),
                filename: Some(rec.filename),
            })?)
        }
        "pause" => {
            let p: IdParams = serde_json::from_value(params)?;
            engine.pause(p.id).await?;
            Ok(serde_json::to_value(AckResult { ok: true })?)
        }
        "resume" => {
            let p: IdParams = serde_json::from_value(params)?;
            engine.resume(p.id).await?;
            Ok(serde_json::to_value(AckResult { ok: true })?)
        }
        "cancel" => {
            let p: IdParams = serde_json::from_value(params)?;
            engine.cancel(p.id).await?;
            Ok(serde_json::to_value(AckResult { ok: true })?)
        }
        "delete" => {
            let p: DeleteParams = serde_json::from_value(params)?;
            engine.delete(p.id, p.remove_file).await?;
            Ok(serde_json::to_value(AckResult { ok: true })?)
        }
        "list" => {
            let list = engine.list()?;
            Ok(serde_json::to_value(list)?)
        }
        "status" => {
            let p: IdParams = serde_json::from_value(params)?;
            let record = engine
                .get(p.id)?
                .ok_or(rustydm_core::CoreError::NotFound(p.id))?;
            Ok(serde_json::to_value(StatusResult { record })?)
        }
        "set_global_limit" => {
            let p: SetLimitParams = serde_json::from_value(params)?;
            engine.set_global_limit(p.limit_bps).await;
            Ok(serde_json::to_value(AckResult { ok: true })?)
        }
        "global_limit" => {
            let limit_bps = engine.global_limit().await;
            Ok(serde_json::to_value(LimitResult { limit_bps })?)
        }
        other => Err(IpcError::Rpc {
            code: -32601,
            message: format!("method not found: {other}"),
        }),
    }
}

async fn add_params_to_engine(
    engine: &DownloadEngine,
    p: AddParams,
) -> Result<rustydm_core::DownloadRecord, IpcError> {
    let checksum = match p.checksum {
        Some(raw) if !raw.trim().is_empty() => Some(ChecksumSpec::parse(&raw)?),
        _ => None,
    };
    let output_dir = if p.output_dir.as_os_str().is_empty() {
        rustydm_core::list_available_drives()
            .into_iter()
            .next()
            .map(|d| d.default_download_dir)
            .unwrap_or_else(std::env::temp_dir)
    } else {
        p.output_dir
    };
    let mut req = DownloadRequest::new(p.url, output_dir);
    req.filename = p.filename;
    req.connections = p.connections;
    req.speed_limit_bps = p.speed_limit_bps;
    req.headers = p.headers;
    req.checksum = checksum;
    req.category = p.category;
    req.auto_start = p.auto_start;

    Ok(engine.add(req).await?)
}
