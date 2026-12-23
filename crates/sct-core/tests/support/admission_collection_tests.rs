//! Admission collects unreferenced copies only when the root holds some or the
//! upload needs reclaimed space (docs/capacity-recovery.md, "Collection").
use super::*;
use sct_core::{
    payload::{MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

fn engine(writer: &Writer) -> TransferEngine {
    TransferEngine::new(
        writer.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        86400,
    )
    .unwrap()
}

async fn relaxed_root(writer: &Writer, actor: &Actor, mount: &str, quota: u64) -> RootInspection {
    let mut request = request(actor.principal_id(), mount, 4000);
    request.quota_bytes = quota.try_into().unwrap();
    request.default_policy = RetentionPolicy {
        mode: RetentionMode::Relaxed,
        keep_versions: 3.try_into().unwrap(),
        min_superseded_days: RetentionDays::default(),
    };
    let root = writer.create_root(actor, &request).await.unwrap();
    writer
        .update_root(
            actor,
            &root.id,
            &UpdateRootRequest {
                expected_revision: root.revision,
                display_name: root.display_name,
                state: RootState::Enabled,
                placement: root.placement,
                quota_bytes: root.quota_bytes,
            },
        )
        .await
        .unwrap()
}

/// Reachability marks and scan cursors the collector left for this root: a
/// collection pass leaves marks behind, and an unfinished one a scan row.
async fn collector_state(pool: &PgPool, root: &RootId) -> (i64, Vec<String>) {
    let scans: i64 = sqlx::query_scalar("SELECT count(*) FROM graph_scans WHERE root_id=$1")
        .bind(root.as_str())
        .fetch_one(pool)
        .await
        .unwrap();
    let marks: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT scan_id FROM graph_marks WHERE root_id=$1 ORDER BY scan_id",
    )
    .bind(root.as_str())
    .fetch_all(pool)
    .await
    .unwrap();
    (scans, marks)
}

async fn phase(pool: &PgPool, upload: &UploadId) -> String {
    sqlx::query_scalar("SELECT o.phase FROM operations o JOIN transfer_sessions s ON s.operation_id=o.id WHERE s.id=$1")
        .bind(upload.as_str())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Copy states of one chunk's payload in the root.
async fn copy_states(pool: &PgPool, root: &RootId, bytes: &[u8]) -> Vec<String> {
    sqlx::query_scalar("SELECT state FROM object_copies WHERE root_id=$1 AND digest=$2")
        .bind(root.as_str())
        .bind(digest(bytes))
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn admission_without_garbage_or_pressure_skips_collection() {
    let (writer, actor, pool) = setup().await;
    let root = root(&writer, &actor, "/ample", 4000).await;
    let engine = engine(&writer);
    for (name, bytes) in [("a", b"aaaa"), ("b", b"bbbb"), ("c", b"cccc")] {
        let upload = ready_bytes(&engine, &writer, &actor, &root.id, name, bytes)
            .await
            .unwrap();
        // Admitted without walking the root's graph: no pass started or ran.
        assert_eq!(collector_state(&pool, &root.id).await, (0, vec![]));
        engine
            .commit_upload(&actor, &root.id, &upload)
            .await
            .unwrap();
    }
    // Every upload was admitted and published normally.
    for (name, bytes) in [("a", b"aaaa"), ("b", b"bbbb"), ("c", b"cccc")] {
        assert_eq!(copy_states(&pool, &root.id, bytes).await, ["available"]);
        writer
            .resolve_path(&actor, &root.id, &format!("/{name}").parse().unwrap())
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn admission_collects_garbage_a_retirement_left_then_skips() {
    let (writer, actor, pool) = setup().await;
    let root = relaxed_root(&writer, &actor, "/garbage", 4000).await;
    let engine = engine(&writer);
    let first = ready_bytes(&engine, &writer, &actor, &root.id, "file", b"1111")
        .await
        .unwrap();
    let old = engine
        .commit_upload(&actor, &root.id, &first)
        .await
        .unwrap();
    let second = ready_bytes(&engine, &writer, &actor, &root.id, "file", b"2222")
        .await
        .unwrap();
    engine
        .commit_upload(&actor, &root.id, &second)
        .await
        .unwrap();
    assert_eq!(collector_state(&pool, &root.id).await, (0, vec![]));
    // Garbage that no operation swept: a retired version whose copies stayed
    // available, as a checkpoint release leaves the copies it pinned.
    sqlx::query("UPDATE file_versions SET retired=true WHERE id=$1")
        .bind(old.version_id.as_str())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(copy_states(&pool, &root.id, b"1111").await, ["available"]);
    // Space is ample, but the garbage is collected before this admission.
    let third = ready_bytes(&engine, &writer, &actor, &root.id, "other", b"3333")
        .await
        .unwrap();
    assert_eq!(copy_states(&pool, &root.id, b"1111").await, ["deleted"]);
    assert_eq!(copy_states(&pool, &root.id, b"2222").await, ["available"]);
    let (scans, collected) = collector_state(&pool, &root.id).await;
    assert_eq!(scans, 0);
    assert_eq!(collected.len(), 1);
    engine
        .commit_upload(&actor, &root.id, &third)
        .await
        .unwrap();
    // Nothing is left to collect, so the next admission does not collect.
    let fourth = ready_bytes(&engine, &writer, &actor, &root.id, "more", b"4444")
        .await
        .unwrap();
    assert_eq!(phase(&pool, &fourth).await, "staging");
    assert_eq!(collector_state(&pool, &root.id).await, (0, collected));
    engine
        .commit_upload(&actor, &root.id, &fourth)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn admission_that_does_not_fit_reclaims_and_succeeds() {
    let (writer, actor, pool) = setup().await;
    // Room for two four-byte versions but not three.
    let root = relaxed_root(&writer, &actor, "/tight", 10).await;
    let engine = engine(&writer);
    for bytes in [b"1111", b"2222"] {
        let upload = ready_bytes(&engine, &writer, &actor, &root.id, "file", bytes)
            .await
            .unwrap();
        engine
            .commit_upload(&actor, &root.id, &upload)
            .await
            .unwrap();
    }
    assert_eq!(collector_state(&pool, &root.id).await, (0, vec![]));
    let third = ready_bytes(&engine, &writer, &actor, &root.id, "file", b"3333")
        .await
        .unwrap();
    // The oldest version was retired for this upload and its copy swept.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM transfer_audit WHERE root_id=$1 AND event='admission_retirement'"
        )
        .bind(root.id.as_str())
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    assert_eq!(copy_states(&pool, &root.id, b"1111").await, ["deleted"]);
    assert_eq!(copy_states(&pool, &root.id, b"2222").await, ["available"]);
    assert_eq!(collector_state(&pool, &root.id).await.1.len(), 1);
    engine
        .commit_upload(&actor, &root.id, &third)
        .await
        .unwrap();
    assert_eq!(copy_states(&pool, &root.id, b"3333").await, ["available"]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn admission_that_skipped_collection_rechecks_before_reserving() {
    let (writer, actor, pool) = setup().await;
    let root = relaxed_root(&writer, &actor, "/recheck", 4000).await;
    let engine = engine(&writer);
    let upload = plan_bytes(&engine, &writer, &actor, &root.id, "file", b"1111")
        .await
        .unwrap();
    // Stand in for an admission that decided not to collect and stopped there:
    // when it resumes the upload no longer fits.
    sqlx::query("UPDATE operations SET phase='reserving' WHERE id=(SELECT operation_id FROM transfer_sessions WHERE id=$1)")
        .bind(upload.as_str())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE roots SET quota=1 WHERE id=$1")
        .bind(root.id.as_str())
        .execute(&pool)
        .await
        .unwrap();
    // Nothing is reserved; admission starts over instead of failing outright.
    let status = engine
        .admit_upload(&actor, &root.id, &upload)
        .await
        .unwrap();
    assert_eq!(status.admission, AdmissionState::Pending);
    assert_eq!(phase(&pool, &upload).await, "admission");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM reservations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    // Starting over finds nothing to retire and rejects, as any admission.
    assert_eq!(
        engine
            .admit_upload(&actor, &root.id, &upload)
            .await
            .unwrap_err()
            .0,
        ErrorCode::QuotaExhausted
    );
}

/// Makes setting the operation's phase take `seconds`, inside the transaction
/// that holds its row: stands in for accounting a large root.
async fn slow_phase(pool: &PgPool, phase: &str, seconds: u32) {
    sqlx::raw_sql(&format!(
        "CREATE FUNCTION slow_phase() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep({seconds}); RETURN NEW; END $$;
         CREATE TRIGGER slow_phase BEFORE UPDATE OF phase ON operations FOR EACH ROW WHEN (NEW.phase='{phase}') EXECUTE FUNCTION slow_phase()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

/// Accounting a large root holds the operation row for about as long as the
/// worker lease lasts, and the heartbeat waits for that row. The lease then ran
/// out inside admission, whose next step refused its own operation.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn admission_outlasting_the_worker_lease_keeps_its_operation() {
    let (writer, actor, pool) = setup().await;
    let root = root(&writer, &actor, "/slow", 4000).await;
    let engine = engine(&writer);
    let upload = plan_bytes(&engine, &writer, &actor, &root.id, "file", b"1111")
        .await
        .unwrap();
    slow_phase(&pool, "reserving", 4).await;
    // The last heartbeat before admission took the row was a while ago.
    sqlx::query("UPDATE operations SET worker_expires_at=clock_timestamp()+interval '2 seconds' WHERE id=(SELECT operation_id FROM transfer_sessions WHERE id=$1)")
        .bind(upload.as_str())
        .execute(&pool)
        .await
        .unwrap();
    let status = engine
        .admit_upload(&actor, &root.id, &upload)
        .await
        .unwrap();
    assert_eq!(status.admission, AdmissionState::Admitted);
}

/// Reserving accounts the root once more, so it too returns with a fresh lease.
#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn reserving_outlasting_the_worker_lease_keeps_its_operation() {
    let (writer, actor, pool) = setup().await;
    let root = root(&writer, &actor, "/slow", 4000).await;
    let engine = engine(&writer);
    let upload = plan_bytes(&engine, &writer, &actor, &root.id, "file", b"1111")
        .await
        .unwrap();
    slow_phase(&pool, "staging", 5).await;
    engine
        .admit_upload(&actor, &root.id, &upload)
        .await
        .unwrap();
    let left: f64 = sqlx::query_scalar("SELECT extract(epoch FROM worker_expires_at-clock_timestamp())::float8 FROM operations WHERE id=(SELECT operation_id FROM transfer_sessions WHERE id=$1)")
        .bind(upload.as_str())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(left > 27.0, "lease left after reserving: {left}s");
}
