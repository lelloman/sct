//! Consistent catalog artifacts. This transaction never locks the writer lease.
use crate::{
    auth::{self, Actor},
    error::{Error, Result, id, require},
    lease::Writer,
    roots::json,
    transfer_io::TransferEngine,
};
use sct_protocol::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogHeader {
    pub format: u32,
    pub schema_version: i64,
    pub schema_digest: String,
    pub checkpoint_id: OperationId,
    pub generation_watermark: ByteCount,
    pub tables: Vec<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogRecord {
    pub table: String,
    pub row: serde_json::Value,
}
fn io(_: std::io::Error) -> Error {
    Error(ErrorCode::DestinationUnavailable)
}
pub(crate) fn identifier(value: &str) -> Result<String> {
    require(
        !value.is_empty()
            && value
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
        ErrorCode::InvalidRequest,
    )?;
    Ok(format!("\"{value}\""))
}
/// Rows per cursor fetch.
const EXPORT_BATCH: usize = 1024;
/// Checkpoint directories are often on network storage; write in large blocks.
const EXPORT_BUFFER: usize = 1 << 20;
struct Artifact {
    file: tokio::io::BufWriter<tokio::fs::File>,
    hash: Sha256,
}
impl Artifact {
    async fn create(path: &Path) -> Result<Self> {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .await
            .map_err(io)?;
        Ok(Self {
            file: tokio::io::BufWriter::with_capacity(EXPORT_BUFFER, file),
            hash: Sha256::new(),
        })
    }
    async fn line<T: Serialize>(&mut self, value: &T) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        self.bytes(&bytes).await
    }
    async fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.hash.update(bytes);
        self.file.write_all(bytes).await.map_err(io)
    }
    async fn finish(mut self) -> Result<ChunkDigest> {
        self.file.flush().await.map_err(io)?;
        self.file.get_ref().sync_all().await.map_err(io)?;
        Ok(format!("{:x}", self.hash.finalize()).parse()?)
    }
}
impl TransferEngine {
    pub fn with_checkpoint_directory(mut self, path: PathBuf) -> Self {
        self.checkpoint_directory = Some(path);
        self
    }
    pub fn checkpoint_directory(&self) -> Option<&Path> {
        self.checkpoint_directory.as_deref()
    }
    pub(crate) async fn export_ready_checkpoint(&self) -> Result<()> {
        let Some(directory) = &self.checkpoint_directory else {
            return Ok(());
        };
        let Ok(_export) = self.checkpoint_export.try_lock() else {
            return Ok(());
        };
        let checkpoint: Option<String> = {
            let mut tx = self.writer.control_transaction().await?;
            sqlx::query_scalar("SELECT c.id FROM checkpoints c JOIN checkpoint_barrier b ON b.checkpoint_id=c.id WHERE c.state='exporting' AND b.phase='capturing' ORDER BY c.created_at LIMIT 1").fetch_optional(&mut *tx).await?
        };
        let Some(checkpoint) = checkpoint else {
            return Ok(());
        };
        {
            let mut tx = self.writer.control_transaction().await?;
            sqlx::query(
                "UPDATE checkpoints SET export_server_epoch=$2 WHERE id=$1 AND state='exporting'",
            )
            .bind(&checkpoint)
            .bind(self.writer.epoch)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        let result = self.export_checkpoint(&checkpoint, directory).await;
        if let Err(error) = &result {
            let mut tx = self.writer.control_transaction().await?;
            sqlx::query("UPDATE checkpoints SET state='failed',failure=$2,revision=$3 WHERE id=$1 AND state='exporting' AND export_server_epoch=$4").bind(&checkpoint).bind(json(&error.0)?.as_str().unwrap()).bind(id()).bind(self.writer.epoch).execute(&mut *tx).await?;
            sqlx::query(
                "DELETE FROM checkpoint_barrier WHERE checkpoint_id=$1 AND server_epoch=$2",
            )
            .bind(&checkpoint)
            .bind(self.writer.epoch)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        result
    }
    async fn export_checkpoint(&self, checkpoint: &str, directory: &Path) -> Result<()> {
        // Establish the MVCC snapshot before releasing the capture barrier.
        let mut snapshot = self.writer.catalog.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *snapshot)
            .await?;
        sqlx::query("SET LOCAL TIME ZONE 'UTC'")
            .execute(&mut *snapshot)
            .await?;
        let row=sqlx::query("SELECT c.generation_watermark,c.principal_id,c.credential_id,b.server_epoch FROM checkpoints c JOIN checkpoint_barrier b ON b.checkpoint_id=c.id WHERE c.id=$1 AND c.state='exporting' AND b.phase='capturing'").bind(checkpoint).fetch_optional(&mut *snapshot).await?.ok_or(Error(ErrorCode::RevisionConflict))?;
        require(
            row.get::<i64, _>("server_epoch") == self.writer.epoch,
            ErrorCode::RevisionConflict,
        )?;
        let actor = Actor {
            principal: row.get("principal_id"),
            credential: row
                .get::<Option<String>, _>("credential_id")
                .unwrap_or_default(),
        };
        let watermark: ByteCount = (row.get::<i64, _>("generation_watermark") as u64).try_into()?;
        {
            let mut tx = self.writer.control_transaction().await?;
            auth::admin(&mut tx, &actor).await?;
            let changed = sqlx::query(
                "UPDATE checkpoints SET export_server_epoch=$2 WHERE id=$1 AND state='exporting'",
            )
            .bind(checkpoint)
            .bind(self.writer.epoch)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            require(changed == 1, ErrorCode::RevisionConflict)?;
            sqlx::query(
                "DELETE FROM checkpoint_barrier WHERE checkpoint_id=$1 AND server_epoch=$2",
            )
            .bind(checkpoint)
            .bind(self.writer.epoch)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        tokio::fs::create_dir_all(directory).await.map_err(io)?;
        let destination = directory.join(checkpoint);
        tokio::fs::create_dir(&destination).await.map_err(io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(io)?;
        }
        let schema: String = sqlx::query_scalar("SELECT current_schema()")
            .fetch_one(&mut *snapshot)
            .await?;
        let tables:Vec<String>=sqlx::query_scalar("SELECT tablename FROM pg_tables WHERE schemaname=current_schema() AND tablename<>'_sqlx_migrations' ORDER BY tablename").fetch_all(&mut *snapshot).await?;
        let migrations=sqlx::query("SELECT version,encode(checksum,'hex') checksum FROM _sqlx_migrations WHERE success ORDER BY version").fetch_all(&mut *snapshot).await?;
        let schema_version = migrations
            .last()
            .ok_or(Error(ErrorCode::IntegrityFailure))?
            .get("version");
        let mut schema_hash = Sha256::new();
        for migration in migrations {
            schema_hash.update(migration.get::<i64, _>("version").to_be_bytes());
            schema_hash.update(migration.get::<String, _>("checksum").as_bytes());
        }
        let mut catalog = Artifact::create(&destination.join("catalog.jsonl")).await?;
        catalog
            .line(&CatalogHeader {
                format: 1,
                schema_version,
                schema_digest: format!("{:x}", schema_hash.finalize()),
                checkpoint_id: checkpoint.parse()?,
                generation_watermark: watermark,
                tables: tables.clone(),
            })
            .await?;
        let fetch = format!("FETCH FORWARD {EXPORT_BATCH} FROM sct_export_cursor");
        for table in tables {
            // Recovery checks only this checkpoint's own pins and releases every
            // checkpoint. Exporting the others' too, which outlive their release,
            // made each export larger than the last.
            let own_pins = table == "checkpoint_objects";
            let query = format!(
                "DECLARE sct_export_cursor NO SCROLL CURSOR FOR SELECT to_jsonb(t)::text AS row FROM {}.{} t{}",
                identifier(&schema)?,
                identifier(&table)?,
                if own_pins {
                    " WHERE t.checkpoint_id=$1"
                } else {
                    ""
                }
            );
            let mut declare = sqlx::query(&query);
            if own_pins {
                declare = declare.bind(checkpoint);
            }
            declare.execute(&mut *snapshot).await?;
            // PostgreSQL already renders each row as one line of JSON, so copy it
            // into the CatalogRecord instead of parsing and serializing it again.
            let prefix = format!("{{\"table\":{},\"row\":", serde_json::to_string(&table)?);
            loop {
                let rows = sqlx::query(&fetch).fetch_all(&mut *snapshot).await?;
                let done = rows.len() < EXPORT_BATCH;
                let mut lines = Vec::new();
                for row in rows {
                    lines.extend_from_slice(prefix.as_bytes());
                    lines.extend_from_slice(row.get::<&str, _>("row").as_bytes());
                    lines.extend_from_slice(b"}\n");
                }
                catalog.bytes(&lines).await?;
                if done {
                    break;
                }
            }
            sqlx::query("CLOSE sct_export_cursor")
                .execute(&mut *snapshot)
                .await?;
        }
        let catalog_digest = catalog.finish().await?;
        let mut inventory = Artifact::create(&destination.join("inventory.jsonl")).await?;
        // Read the inventory to the end in one plan. Paging it by sequence probed
        // the pin index once per object, which is slow when it is not cached.
        sqlx::query("SET LOCAL cursor_tuple_fraction = 1")
            .execute(&mut *snapshot)
            .await?;
        sqlx::query("DECLARE sct_inventory_cursor NO SCROLL CURSOR FOR SELECT c.root_id,c.backend_id,c.digest,c.generation,c.bytes FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1 ORDER BY c.created_sequence").bind(checkpoint).execute(&mut *snapshot).await?;
        // Its own name: the cached statement for a FETCH keeps its columns.
        let fetch = format!("FETCH FORWARD {EXPORT_BATCH} FROM sct_inventory_cursor");
        loop {
            let rows = sqlx::query(&fetch).fetch_all(&mut *snapshot).await?;
            let done = rows.len() < EXPORT_BATCH;
            for row in rows {
                inventory
                    .line(&CheckpointObject {
                        root_id: row.get::<String, _>("root_id").parse()?,
                        backend_id: row.get::<String, _>("backend_id").parse()?,
                        digest: row.get::<String, _>("digest").parse()?,
                        generation: row.get("generation"),
                        bytes: (row.get::<i64, _>("bytes") as u64).try_into()?,
                    })
                    .await?;
            }
            if done {
                break;
            }
        }
        let inventory_digest = inventory.finish().await?;
        snapshot.commit().await?;
        let descriptor = CheckpointDescriptor {
            format: 1,
            checkpoint_id: checkpoint.parse()?,
            generation_watermark: watermark,
            catalog_digest,
            inventory_digest,
            package_state: RecoveryPackageState::CatalogOnly,
            storage_format_version: 1,
        };
        let mut artifact = Artifact::create(&destination.join("descriptor.json")).await?;
        artifact.line(&descriptor).await?;
        artifact.finish().await?;
        tokio::fs::File::open(&destination)
            .await
            .map_err(io)?
            .sync_all()
            .await
            .map_err(io)?;
        tokio::fs::File::open(directory)
            .await
            .map_err(io)?
            .sync_all()
            .await
            .map_err(io)?;
        let mut tx = self.writer.control_transaction().await?;
        auth::admin(&mut tx, &actor).await?;
        let changed=sqlx::query("UPDATE checkpoints SET state='exported',descriptor=$2,revision=$3 WHERE id=$1 AND state='exporting' AND export_server_epoch=$4").bind(checkpoint).bind(json(&descriptor)?).bind(id()).bind(self.writer.epoch).execute(&mut *tx).await?.rows_affected();
        require(changed == 1, ErrorCode::RevisionConflict)?;
        tx.commit().await?;
        Ok(())
    }
}

impl Writer {
    pub async fn checkpoint_descriptor(
        &self,
        actor: &Actor,
        checkpoint: &OperationId,
    ) -> Result<CheckpointDescriptor> {
        let mut tx = self.control_transaction().await?;
        auth::admin(&mut tx, actor).await?;
        let row = sqlx::query("SELECT state,descriptor FROM checkpoints WHERE id=$1")
            .bind(checkpoint.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error(ErrorCode::NotFound))?;
        require(
            row.get::<String, _>("state") == "exported",
            ErrorCode::RevisionConflict,
        )?;
        Ok(serde_json::from_value(
            row.get::<Option<serde_json::Value>, _>("descriptor")
                .ok_or(Error(ErrorCode::IntegrityFailure))?,
        )?)
    }
    pub async fn checkpoint_inventory(
        &self,
        actor: &Actor,
        checkpoint: &OperationId,
        request: &ListRequest,
    ) -> Result<CheckpointInventoryPage> {
        let mut tx = self.control_transaction().await?;
        auth::admin(&mut tx, actor).await?;
        let state: String = sqlx::query_scalar("SELECT state FROM checkpoints WHERE id=$1")
            .bind(checkpoint.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error(ErrorCode::NotFound))?;
        // Its pins are being deleted: a page could be incomplete.
        require(state != "released", ErrorCode::RevisionConflict)?;
        let scope = format!("checkpoint-inventory:{}", checkpoint.as_str());
        let after: i64 = match &request.cursor {
            Some(c) => {
                crate::paging::consume(&mut tx, actor, &scope, c, &json(&request.limit)?).await?
            }
            None => 0,
        };
        let rows=sqlx::query("SELECT c.* FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1 AND c.created_sequence>$2 ORDER BY c.created_sequence LIMIT $3").bind(checkpoint.as_str()).bind(after).bind(request.limit.get() as i64+1).fetch_all(&mut *tx).await?;
        let limit = request.limit.get() as usize;
        let next_cursor = if rows.len() > limit {
            Some(
                crate::paging::save(
                    &mut tx,
                    actor,
                    &scope,
                    json(&request.limit)?,
                    json(&rows[limit - 1].get::<i64, _>("created_sequence"))?,
                )
                .await?,
            )
        } else {
            None
        };
        let objects = rows
            .iter()
            .take(limit)
            .map(|row| -> Result<CheckpointObject> {
                Ok(CheckpointObject {
                    root_id: row.get::<String, _>("root_id").parse()?,
                    backend_id: row.get::<String, _>("backend_id").parse()?,
                    digest: row.get::<String, _>("digest").parse()?,
                    generation: row.get("generation"),
                    bytes: (row.get::<i64, _>("bytes") as u64).try_into()?,
                })
            })
            .collect::<Result<_>>()?;
        tx.commit().await?;
        Ok(CheckpointInventoryPage {
            objects,
            next_cursor,
        })
    }
}
impl TransferEngine {
    pub async fn checkpoint_artifact(
        &self,
        actor: &Actor,
        checkpoint: &OperationId,
        artifact: &str,
    ) -> Result<tokio::fs::File> {
        let descriptor = self.writer.checkpoint_descriptor(actor, checkpoint).await?;
        require(
            matches!(
                artifact,
                "catalog.jsonl" | "inventory.jsonl" | "descriptor.json"
            ),
            ErrorCode::NotFound,
        )?;
        // Use the canonical catalog identifier; user input is never a filesystem path.
        let directory = self
            .checkpoint_directory
            .as_ref()
            .ok_or(Error(ErrorCode::UnsupportedOperation))?;
        tokio::fs::File::open(
            directory
                .join(descriptor.checkpoint_id.as_str())
                .join(artifact),
        )
        .await
        .map_err(io)
    }
}
