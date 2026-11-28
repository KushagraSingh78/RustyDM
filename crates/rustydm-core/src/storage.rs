use std::path::Path;

use redb::{Database, ReadableTable, TableDefinition};

use crate::error::CoreError;
use crate::types::{DownloadId, DownloadRecord, DownloadStatus};

const DOWNLOADS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("downloads");

/// Crash-safe ACID download metadata & cursor store backed by `redb`.
pub struct DownloadStore {
    db: Database,
}

impl DownloadStore {
    /// Opens or creates the `redb` database at `path` and resets any interrupted
    /// active downloads to `Paused` so they can be resumed safely.
    pub fn open(path: &Path) -> Result<Self, CoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let db = Database::create(path)?;
        {
            let write_txn = db.begin_write()?;
            {
                let _ = write_txn.open_table(DOWNLOADS_TABLE)?;
            }
            write_txn.commit()?;
        }

        let store = Self { db };
        store.recover_interrupted()?;
        Ok(store)
    }

    fn recover_interrupted(&self) -> Result<(), CoreError> {
        let records = self.list_all()?;
        let interrupted: Vec<DownloadRecord> = records
            .into_iter()
            .filter(|r| r.status.is_active())
            .map(|mut r| {
                r.status = DownloadStatus::Paused;
                r
            })
            .collect();

        if interrupted.is_empty() {
            return Ok(());
        }

        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(DOWNLOADS_TABLE)?;
            for rec in &interrupted {
                let key = rec.id.to_string();
                let bytes = serde_json::to_vec(rec)
                    .map_err(|e| CoreError::Storage(format!("serialize failed: {e}")))?;
                table.insert(key.as_str(), bytes.as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn upsert(&self, record: &DownloadRecord) -> Result<(), CoreError> {
        let key = record.id.to_string();
        let bytes = serde_json::to_vec(record)
            .map_err(|e| CoreError::Storage(format!("serialize failed: {e}")))?;
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(DOWNLOADS_TABLE)?;
            table.insert(key.as_str(), bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn get(&self, id: DownloadId) -> Result<Option<DownloadRecord>, CoreError> {
        let key = id.to_string();
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(DOWNLOADS_TABLE)?;
        let Some(value) = table.get(key.as_str())? else {
            return Ok(None);
        };
        let record = serde_json::from_slice::<DownloadRecord>(value.value())
            .map_err(|e| CoreError::Storage(format!("deserialize failed: {e}")))?;
        Ok(Some(record))
    }

    pub fn list_all(&self) -> Result<Vec<DownloadRecord>, CoreError> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(DOWNLOADS_TABLE)?;
        let mut records = Vec::new();
        for entry in table.iter()? {
            let (_, val) = entry?;
            let record = serde_json::from_slice::<DownloadRecord>(val.value())
                .map_err(|e| CoreError::Storage(format!("deserialize failed: {e}")))?;
            records.push(record);
        }
        records.sort_by_key(|a| std::cmp::Reverse(a.created_at_epoch_ms));
        Ok(records)
    }

    pub fn delete(&self, id: DownloadId) -> Result<bool, CoreError> {
        let key = id.to_string();
        let write_txn = self.db.begin_write()?;
        let removed = {
            let mut table = write_txn.open_table(DOWNLOADS_TABLE)?;
            let res = table.remove(key.as_str())?.is_some();
            res
        };
        write_txn.commit()?;
        Ok(removed)
    }
}
