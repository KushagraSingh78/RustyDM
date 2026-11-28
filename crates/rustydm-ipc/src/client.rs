use std::sync::atomic::{AtomicU64, Ordering};

use rustydm_core::{DownloadId, DownloadRecord, ProgressEvent};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::error::IpcError;
use crate::protocol::{
    AckResult, AddParams, DeleteParams, IdParams, LimitResult, PromptAddResult, RpcNotification,
    RpcRequest, RpcResponse, SetLimitParams, StatusResult,
};
use crate::transport::{connect_client, LineConnection};

pub struct IpcClient {
    conn: LineConnection,
    next_id: AtomicU64,
}

impl IpcClient {
    pub async fn connect(endpoint: &str) -> Result<Self, IpcError> {
        let conn = connect_client(endpoint).await?;
        Ok(Self {
            conn,
            next_id: AtomicU64::new(1),
        })
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T, IpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = RpcRequest::new(id, method, params);
        let json = serde_json::to_string(&req)?;
        self.conn.write_line(&json).await?;

        let line = self.conn.read_line().await?.ok_or(IpcError::Closed)?;
        let resp: RpcResponse = serde_json::from_str(&line)?;
        if let Some(err) = resp.error {
            return Err(IpcError::Rpc {
                code: err.code,
                message: err.message,
            });
        }
        let result = resp.result.unwrap_or(Value::Null);
        Ok(serde_json::from_value(result)?)
    }

    pub async fn add(&self, params: AddParams) -> Result<DownloadRecord, IpcError> {
        self.call("add", serde_json::to_value(params)?).await
    }

    pub async fn prompt_add(&self, params: AddParams) -> Result<PromptAddResult, IpcError> {
        self.call("prompt_add", serde_json::to_value(params)?).await
    }

    pub async fn pause(&self, id: DownloadId) -> Result<(), IpcError> {
        let _: AckResult = self
            .call("pause", serde_json::to_value(IdParams { id })?)
            .await?;
        Ok(())
    }

    pub async fn resume(&self, id: DownloadId) -> Result<(), IpcError> {
        let _: AckResult = self
            .call("resume", serde_json::to_value(IdParams { id })?)
            .await?;
        Ok(())
    }

    pub async fn cancel(&self, id: DownloadId) -> Result<(), IpcError> {
        let _: AckResult = self
            .call("cancel", serde_json::to_value(IdParams { id })?)
            .await?;
        Ok(())
    }

    pub async fn delete(&self, id: DownloadId, remove_file: bool) -> Result<(), IpcError> {
        let _: AckResult = self
            .call(
                "delete",
                serde_json::to_value(DeleteParams { id, remove_file })?,
            )
            .await?;
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<DownloadRecord>, IpcError> {
        self.call("list", Value::Null).await
    }

    pub async fn status(&self, id: DownloadId) -> Result<DownloadRecord, IpcError> {
        let res: StatusResult = self
            .call("status", serde_json::to_value(IdParams { id })?)
            .await?;
        Ok(res.record)
    }

    pub async fn set_global_limit(&self, limit_bps: Option<u64>) -> Result<(), IpcError> {
        let _: AckResult = self
            .call(
                "set_global_limit",
                serde_json::to_value(SetLimitParams { limit_bps })?,
            )
            .await?;
        Ok(())
    }

    pub async fn global_limit(&self) -> Result<Option<u64>, IpcError> {
        let res: LimitResult = self.call("global_limit", Value::Null).await?;
        Ok(res.limit_bps)
    }

    /// Consumes this connection to subscribe to live progress events via a bounded channel.
    pub async fn subscribe(self) -> Result<mpsc::Receiver<ProgressEvent>, IpcError> {
        let _: AckResult = self.call("subscribe", Value::Null).await?;
        let (tx, rx) = mpsc::channel(256);

        tokio::spawn(async move {
            while let Ok(Some(line)) = self.conn.read_line().await {
                if let Ok(notif) = serde_json::from_str::<RpcNotification>(&line) {
                    if notif.method == "progress" {
                        if let Ok(ev) = serde_json::from_value::<ProgressEvent>(notif.params) {
                            if tx.send(ev).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(rx)
    }
}
