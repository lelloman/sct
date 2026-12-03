//! Deferred retirement of history kept beyond the count rule only by the
//! retention floor. Runs as a system maintenance job owning the root.
use crate::{
    content_catalog::lock_content_root,
    error::{Result, id, require},
    lease::Writer,
    maintenance::{MaintenanceClaim, MaintenanceProgress},
    operations::check_fence,
    policy::{AGE, age, effective, floor_protected, rotatable},
    transfer_io::TransferEngine,
};
use sct_protocol::*;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::collections::BTreeMap;

#[derive(Default, Serialize, Deserialize)]
struct Cursor {
    #[serde(default)]
    cleanup: bool,
    #[serde(default)]
    entry: String,
    #[serde(default)]
    seq: i64,
    #[serde(default)]
    ord: u64,
    /// Earliest epoch second at which floor-held beyond-count history elapses.
    #[serde(default)]
    next_due: Option<f64>,
}

impl Writer {
    /// Queues bounded system jobs for enabled roots whose expiry is due. The
    /// active-job index deduplicates; the due marker is consumed either way.
    pub async fn schedule_retention_expiry(&self) -> Result<()> {
        let mut tx = self.transaction().await?;
        let roots: Vec<String> = sqlx::query_scalar("SELECT id FROM roots WHERE retention_due_at<=clock_timestamp() AND state='enabled' ORDER BY retention_due_at,id LIMIT 64 FOR UPDATE SKIP LOCKED")
            .fetch_all(&mut *tx)
            .await?;
        for root in &roots {
            sqlx::query("INSERT INTO maintenance_jobs(id,root_id,key,request,kind,revision) VALUES($1,$2,'retention-expiry:'||$1,$3,'retention_expiry',$4) ON CONFLICT DO NOTHING")
                .bind(id()).bind(root).bind(serde_json::json!({"kind":"retention_expiry","root_id":root})).bind(id()).execute(&mut *tx).await?;
        }
        sqlx::query("UPDATE roots SET retention_due_at=NULL WHERE id=ANY($1)")
            .bind(&roots)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl TransferEngine {
    pub(crate) async fn retention_expiry_batch(
        &self,
        claim: &MaintenanceClaim,
    ) -> Result<MaintenanceProgress> {
        let mut cursor: Cursor = serde_json::from_value(claim.cursor().clone())?;
        let fence = claim.operation();
        if !cursor.cleanup {
            let mut tx = self.writer.transaction().await?;
            lock_content_root(&mut tx, &fence.root).await?;
            check_fence(&mut tx, fence, self.writer.epoch).await?;
            // Same (entry, -sequence) order and index as policy previews; ordinals
            // count retained versions newest-first, so retiring beyond-count
            // history never changes a later decision.
            let rows=sqlx::query(&format!("SELECT v.id,v.entry_id,v.sequence,extract(epoch FROM v.superseded_at)::float8 AS superseded,{AGE} FROM file_versions v WHERE v.root_id=$1 AND NOT v.retired AND (v.entry_id,-v.sequence)>($2,$3) ORDER BY v.entry_id,-v.sequence LIMIT 64"))
                .bind(&fence.root).bind(&cursor.entry).bind(cursor.seq).fetch_all(&mut *tx).await?;
            let mut policies = BTreeMap::new();
            for version in &rows {
                let entry: String = version.get("entry_id");
                cursor.ord = if entry == cursor.entry {
                    cursor.ord + 1
                } else {
                    0
                };
                cursor.entry = entry.clone();
                cursor.seq = -version.get::<i64, _>("sequence");
                if !policies.contains_key(&entry) {
                    let policy = effective(&mut tx, &fence.root, Some(&entry)).await?.policy;
                    policies.insert(entry.clone(), policy);
                }
                let policy = &policies[&entry];
                let age = age(version.get("age"));
                let id: String = version.get("id");
                if rotatable(policy, cursor.ord, age) {
                    let retired=sqlx::query("UPDATE file_versions SET retired=true WHERE root_id=$1 AND id=$2 AND NOT retired AND NOT EXISTS(SELECT 1 FROM entries WHERE root_id=$1 AND current_version_id=$2)")
                        .bind(&fence.root).bind(&id).execute(&mut *tx).await?.rows_affected();
                    if retired == 1 {
                        sqlx::query("INSERT INTO transfer_audit(root_id,operation_id,event,details) VALUES($1,$2,'retention_expiry_retirement',$3)")
                            .bind(&fence.root).bind(&fence.id).bind(serde_json::json!({"version_id":id})).execute(&mut *tx).await?;
                    }
                } else if cursor.ord >= policy.keep_versions.get()
                    && floor_protected(policy, cursor.ord, age)
                    && let Some(superseded) = version.get::<Option<f64>, _>("superseded")
                {
                    let due = superseded + (policy.min_superseded_days.get() * 86_400) as f64;
                    cursor.next_due = Some(cursor.next_due.map_or(due, |d| d.min(due)));
                }
            }
            cursor.cleanup = rows.len() < 64;
            let progress = MaintenanceProgress {
                cursor: serde_json::to_value(&cursor)?,
                processed: rows.len() as u64,
                complete: false,
            };
            tx.commit().await?;
            return Ok(progress);
        }
        // Reclaim payload no longer reachable from any retained version or pin.
        for _ in 0..16 {
            if self.collect_unreferenced(fence).await? < 64 {
                self.cleanup_copies(fence).await?;
                let mut tx = self.writer.transaction().await?;
                lock_content_root(&mut tx, &fence.root).await?;
                check_fence(&mut tx, fence, self.writer.epoch).await?;
                let pending:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM object_copies WHERE operation_id=$1 AND state IN ('writing','deleting'))").bind(&fence.id).fetch_one(&mut *tx).await?;
                require(!pending, ErrorCode::DestinationUnavailable)?;
                crate::inspection::refresh_retained_unique(&mut tx, &fence.root).await?;
                sqlx::query("UPDATE roots SET retention_due_at=LEAST(retention_due_at,to_timestamp($2)) WHERE id=$1")
                    .bind(&fence.root)
                    .bind(cursor.next_due)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                return Ok(MaintenanceProgress {
                    cursor: serde_json::to_value(&cursor)?,
                    processed: 0,
                    complete: true,
                });
            }
        }
        // Large graphs continue in the next scheduling pass.
        Ok(MaintenanceProgress {
            cursor: serde_json::to_value(&cursor)?,
            processed: 0,
            complete: false,
        })
    }
}
