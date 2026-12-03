//! Service-wide aggregate metrics: no principal, root, path, digest or generation labels.
use crate::{
    auth::{self, Actor},
    error::Result,
    lease::Writer,
};
use sqlx::Row;

pub struct ServiceMetrics {
    pub root_states: Vec<(String, i64)>,
    pub operation_states: Vec<(String, i64)>,
    pub maintenance_states: Vec<(String, i64)>,
    pub checkpoint_states: Vec<(String, i64)>,
    pub freshness: Vec<(String, i64)>,
    pub backend_health: Vec<(String, i64)>,
    pub capacity: Vec<(&'static str, String)>,
    /// Per root, the fullest allocation's occupied/capacity; aggregated only.
    pub allocation_utilization: Utilization,
    /// Cached retained unique bytes against each root's quota; aggregated only.
    pub quota_utilization: Utilization,
    /// Roots whose quota usage has not been computed since the upgrade.
    pub quota_stale_roots: i64,
}
/// Aggregate utilization without root identities: the maximum ratio and root
/// counts in the fixed bands `below_80`, `80_to_95` and `at_least_95`.
pub struct Utilization {
    pub max_ratio: f64,
    pub bands: Vec<(String, i64)>,
}
pub const UTILIZATION_BANDS: [&str; 3] = ["below_80", "80_to_95", "at_least_95"];
/// `ratios` yields one `ratio` row per root.
async fn utilization(db: &mut sqlx::PgConnection, ratios: &str) -> Result<Utilization> {
    let max_ratio = sqlx::query_scalar(&format!(
        "SELECT COALESCE(max(ratio),0)::float8 FROM ({ratios}) r"
    ))
    .fetch_one(&mut *db)
    .await?;
    let bands = sqlx::query_as(&format!("SELECT CASE WHEN ratio<0.8 THEN 'below_80' WHEN ratio<0.95 THEN '80_to_95' ELSE 'at_least_95' END band,count(*)::bigint FROM ({ratios}) r GROUP BY band")).fetch_all(db).await?;
    Ok(Utilization { max_ratio, bands })
}
impl Writer {
    pub async fn service_metrics(&self, actor: &Actor) -> Result<ServiceMetrics> {
        // Inspection must remain available during a checkpoint's write fence.
        let mut tx = self.control_transaction().await?;
        auth::admin(&mut tx, actor).await?;
        let root_states = sqlx::query_as("SELECT state,count(*)::bigint FROM roots GROUP BY state")
            .fetch_all(&mut *tx)
            .await?;
        let operation_states =
            sqlx::query_as("SELECT state,count(*)::bigint FROM operations GROUP BY state")
                .fetch_all(&mut *tx)
                .await?;
        let maintenance_states =
            sqlx::query_as("SELECT state,count(*)::bigint FROM maintenance_jobs GROUP BY state")
                .fetch_all(&mut *tx)
                .await?;
        let checkpoint_states =
            sqlx::query_as("SELECT state,count(*)::bigint FROM checkpoints GROUP BY state")
                .fetch_all(&mut *tx)
                .await?;
        let freshness = sqlx::query_as("SELECT CASE WHEN expected_upload_interval_seconds IS NULL THEN 'not_configured' WHEN last_commit_at IS NULL THEN 'never_committed' WHEN last_commit_at + expected_upload_interval_seconds * interval '1 second' < clock_timestamp() THEN 'overdue' ELSE 'on_time' END AS freshness,count(*)::bigint FROM roots GROUP BY freshness").fetch_all(&mut *tx).await?;
        let backend_health = sqlx::query_as("SELECT COALESCE(inspection->>'observed_health','unknown'),count(*)::bigint FROM backends GROUP BY 1").fetch_all(&mut *tx).await?;
        let row = sqlx::query("SELECT COALESCE(sum(capacity),0)::text AS capacity,COALESCE(sum(reserved),0)::text AS reserved,COALESCE(sum(occupied),0)::text AS occupied,COALESCE(sum(pending_cleanup),0)::text AS pending_cleanup FROM allocations").fetch_one(&mut *tx).await?;
        let capacity = ["capacity", "reserved", "occupied", "pending_cleanup"]
            .map(|name| (name, row.get::<String, _>(name)))
            .to_vec();
        let allocation_utilization = utilization(&mut tx, "SELECT root_id,max(CASE WHEN capacity=0 THEN (occupied>0)::int::numeric ELSE occupied::numeric/capacity END) ratio FROM allocations WHERE root_id IS NOT NULL GROUP BY root_id").await?;
        let quota_utilization = utilization(&mut tx, "SELECT id,CASE WHEN quota=0 THEN (retained_unique_bytes>0)::int::numeric ELSE retained_unique_bytes::numeric/quota END ratio FROM roots WHERE retained_unique_bytes IS NOT NULL").await?;
        let quota_stale_roots = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM roots WHERE retained_unique_bytes IS NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        Ok(ServiceMetrics {
            allocation_utilization,
            quota_utilization,
            quota_stale_roots,
            root_states,
            operation_states,
            maintenance_states,
            checkpoint_states,
            freshness,
            backend_health,
            capacity,
        })
    }
}
