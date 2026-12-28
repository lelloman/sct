use super::*;
use sct_core::{
    maintenance::MaintenanceExecutor,
    payload::{Fault, MemoryStore, ObjectKey, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;
async fn finish(w: &Writer, e: &TransferEngine, a: &Actor, job: &OperationId) -> MaintenanceJob {
    for _ in 0..100 {
        e.tick().await.unwrap();
        let status = w.maintenance_job(a, job).await.unwrap();
        if status.state == MaintenanceState::Completed {
            return status;
        }
    }
    panic!("scan did not finish");
}
async fn start(w: &Writer, a: &Actor, root: &RootId, key: &str) -> MaintenanceJob {
    w.start_maintenance(
        a,
        &StartMaintenanceRequest {
            idempotency_key: key.parse().unwrap(),
            kind: MaintenanceKind::IntegrityScan,
            root_id: root.clone(),
            percent: None,
        },
    )
    .await
    .unwrap()
}
async fn kinds(w: &Writer, a: &Actor, r: &RootId, job: &OperationId) -> Vec<IntegrityFindingKind> {
    w.list_integrity_findings(
        a,
        r,
        &ListRequest {
            limit: 100.try_into().unwrap(),
            cursor: None,
        },
    )
    .await
    .unwrap()
    .findings
    .into_iter()
    .filter(|f| &f.job_id == job)
    .map(|f| f.kind)
    .collect()
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn integrity_scan_classifies_missing_corrupt_inaccessible_and_catalog_findings() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/integrity", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]),
        2,
        3600,
    )
    .unwrap();
    let upload = ready_bytes(&engine, &w, &a, &r.id, "file", b"abc")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &upload).await.unwrap();
    engine.tick().await.unwrap();
    let healthy = start(&w, &a, &r.id, "healthy").await;
    finish(&w, &engine, &a, &healthy.id).await;
    assert!(kinds(&w, &a, &r.id, &healthy.id).await.is_empty());
    let generation: String = sqlx::query_scalar(
        "SELECT generation FROM object_copies WHERE root_id=$1 AND digest=$2 AND state='available'",
    )
    .bind(r.id.as_str())
    .bind(digest(b"abc"))
    .fetch_one(&db)
    .await
    .unwrap();
    memory
        .delete(&ObjectKey {
            root: r.id.clone(),
            digest: digest(b"abc").parse().unwrap(),
            generation: generation.parse().unwrap(),
        })
        .await
        .unwrap();
    let missing = start(&w, &a, &r.id, "missing").await;
    finish(&w, &engine, &a, &missing.id).await;
    assert!(
        kinds(&w, &a, &r.id, &missing.id)
            .await
            .contains(&IntegrityFindingKind::Missing)
    );
    memory.fault(Fault::CorruptRead).await;
    let corrupt = start(&w, &a, &r.id, "corrupt").await;
    finish(&w, &engine, &a, &corrupt.id).await;
    assert!(
        kinds(&w, &a, &r.id, &corrupt.id)
            .await
            .contains(&IntegrityFindingKind::Corrupt)
    );
    memory.fault(Fault::Offline).await;
    let offline = start(&w, &a, &r.id, "offline").await;
    let claim = w.claim_maintenance(&offline.id).await.unwrap().unwrap();
    let result = engine.advance(&claim).await.unwrap();
    let count = kinds(&w, &a, &r.id, &offline.id).await.len();
    assert!(count > 0);
    let _ = engine.advance(&claim).await.unwrap(); // Lost progress response rechecks safely.
    assert_eq!(kinds(&w, &a, &r.id, &offline.id).await.len(), count);
    w.finish_maintenance_batch(&claim, Ok(result))
        .await
        .unwrap();
    finish(&w, &engine, &a, &offline.id).await;
    assert!(
        kinds(&w, &a, &r.id, &offline.id)
            .await
            .iter()
            .all(|k| *k == IntegrityFindingKind::Inaccessible)
    );
    memory.fault(Fault::None).await;
    sqlx::query("DELETE FROM content_edges WHERE root_id=$1")
        .bind(r.id.as_str())
        .execute(&db)
        .await
        .unwrap();
    let catalog = start(&w, &a, &r.id, "catalog").await;
    finish(&w, &engine, &a, &catalog.id).await;
    assert!(
        kinds(&w, &a, &r.id, &catalog.id)
            .await
            .contains(&IntegrityFindingKind::CatalogInconsistent)
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn integrity_cursor_survives_writer_replacement_and_bounds_pages() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/scan-progress", 4000).await;
    sqlx::query("UPDATE pools SET capacity=200000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE allocations SET capacity=90000")
        .execute(&db)
        .await
        .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]);
    let engine = TransferEngine::new(w.clone(), stores.clone(), 2, 3600).unwrap();
    for n in 0..20 {
        w.renew().await.unwrap();
        let upload = ready_bytes(
            &engine,
            &w,
            &a,
            &r.id,
            &format!("file-{n}"),
            format!("value-{n}").as_bytes(),
        )
        .await
        .unwrap();
        engine.commit_upload(&a, &r.id, &upload).await.unwrap();
        engine.tick().await.unwrap();
    }
    let job = start(&w, &a, &r.id, "restart").await;
    w.run_maintenance(&engine).await.unwrap();
    let progress = w.maintenance_job(&a, &job.id).await.unwrap();
    assert_eq!(progress.processed.get(), 16);
    assert_eq!(progress.state, MaintenanceState::Running);
    w.release().await.unwrap();
    let replacement = w.catalog().acquire_writer().await.unwrap();
    let resumed = TransferEngine::new(replacement.clone(), stores, 2, 3600).unwrap();
    let complete = finish(&replacement, &resumed, &a, &job.id).await;
    let objects: i64 = sqlx::query_scalar("SELECT count(*) FROM content_objects WHERE root_id=$1")
        .bind(r.id.as_str())
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(complete.processed.get(), objects as u64);
    assert!(kinds(&replacement, &a, &r.id, &job.id).await.is_empty());
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn integrity_percent_continues_where_the_last_scan_stopped() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/scan-sample", 4000).await;
    sqlx::query("UPDATE pools SET capacity=200000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE allocations SET capacity=90000")
        .execute(&db)
        .await
        .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]);
    let engine = TransferEngine::new(w.clone(), stores, 2, 3600).unwrap();
    for n in 0..20 {
        w.renew().await.unwrap();
        let name = format!("file-{n}");
        let upload = ready_bytes(&engine, &w, &a, &r.id, &name, name.as_bytes())
            .await
            .unwrap();
        engine.commit_upload(&a, &r.id, &upload).await.unwrap();
        engine.tick().await.unwrap();
    }
    let objects: i64 = sqlx::query_scalar("SELECT count(*) FROM content_objects WHERE root_id=$1")
        .bind(r.id.as_str())
        .fetch_one(&db)
        .await
        .unwrap();
    // Offline storage leaves one finding per object checked.
    memory.fault(Fault::Offline).await;
    let share = (objects as u64 * 30).div_ceil(100);
    let mut seen = std::collections::BTreeSet::new();
    let mut previous = Vec::new();
    for (key, percent) in [("1", 30), ("2", 30), ("3", 30), ("4", 30), ("all", 100)] {
        w.renew().await.unwrap();
        let request = StartMaintenanceRequest {
            idempotency_key: key.parse().unwrap(),
            kind: MaintenanceKind::IntegrityScan,
            root_id: r.id.clone(),
            percent: Some(percent.try_into().unwrap()),
        };
        let job = w.start_maintenance(&a, &request).await.unwrap();
        assert_eq!(job.percent, request.percent);
        // A batch whose progress is lost checks the same objects again.
        let claim = w.claim_maintenance(&job.id).await.unwrap().unwrap();
        engine.advance(&claim).await.unwrap();
        let progress = engine.advance(&claim).await.unwrap();
        w.finish_maintenance_batch(&claim, Ok(progress))
            .await
            .unwrap();
        let done = finish(&w, &engine, &a, &job.id).await;
        let checked: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT digest FROM integrity_findings WHERE job_id=$1 ORDER BY digest",
        )
        .bind(job.id.as_str())
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(done.processed.get(), checked.len() as u64);
        let walked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM graph_scans g JOIN maintenance_jobs m USING(root_id,operation_id) WHERE m.id=$1)")
            .bind(job.id.as_str())
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(walked, percent == 100);
        if percent == 100 {
            assert_eq!(checked.len() as i64, objects);
            continue;
        }
        assert_eq!(checked.len() as u64, share);
        assert!(checked.iter().all(|digest| !previous.contains(digest)));
        seen.extend(checked.iter().cloned());
        // Nothing repeats before every object had its turn.
        let turns: u64 = key.parse().unwrap();
        assert_eq!(seen.len() as u64, (share * turns).min(objects as u64));
        previous = checked;
    }

    // An object without a stored copy: only the full scan's walk misses it.
    memory.fault(Fault::None).await;
    sqlx::query("UPDATE object_copies SET state='deleted' WHERE generation=(SELECT min(generation) FROM object_copies WHERE root_id=$1 AND state='available')")
        .bind(r.id.as_str())
        .execute(&db)
        .await
        .unwrap();
    for (key, percent, checked, found) in [
        ("partial", 99, objects - 1, vec![]),
        ("full", 100, objects, vec![IntegrityFindingKind::Missing]),
    ] {
        w.renew().await.unwrap();
        let request = StartMaintenanceRequest {
            idempotency_key: key.parse().unwrap(),
            kind: MaintenanceKind::IntegrityScan,
            root_id: r.id.clone(),
            percent: Some(percent.try_into().unwrap()),
        };
        let job = w.start_maintenance(&a, &request).await.unwrap();
        let done = finish(&w, &engine, &a, &job.id).await;
        assert_eq!(done.processed.get() as i64, checked);
        assert_eq!(kinds(&w, &a, &r.id, &job.id).await, found);
    }
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn integrity_scan_retries_slow_reads_before_reporting_them() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/scan-slow", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]);
    let engine = TransferEngine::new(w.clone(), stores, 2, 3600)
        .unwrap()
        .with_scan_read_timeout(std::time::Duration::from_millis(500));
    let upload = ready_bytes(&engine, &w, &a, &r.id, "file", b"abc")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &upload).await.unwrap();
    engine.tick().await.unwrap();
    let slow = Fault::Delay(std::time::Duration::from_secs(60));
    let retry_now = "UPDATE maintenance_jobs SET next_attempt_at=NULL WHERE id=$1";

    memory.fault(slow.clone()).await;
    let waking = start(&w, &a, &r.id, "waking").await;
    for attempt in 1..5 {
        w.run_maintenance(&engine).await.unwrap();
        let status = w.maintenance_job(&a, &waking.id).await.unwrap();
        assert_eq!(status.state, MaintenanceState::RetryWait);
        assert_eq!((status.attempts, status.processed.get()), (attempt, 0));
        sqlx::query(retry_now)
            .bind(waking.id.as_str())
            .execute(&db)
            .await
            .unwrap();
    }
    memory.fault(Fault::None).await;
    let done = finish(&w, &engine, &a, &waking.id).await;
    assert!(done.processed.get() > 0);
    assert!(kinds(&w, &a, &r.id, &waking.id).await.is_empty());

    // Still slow on the last attempt: reported, and the scan moves on.
    memory.fault(slow).await;
    let stuck = start(&w, &a, &r.id, "stuck").await;
    for _ in 0..5 {
        w.run_maintenance(&engine).await.unwrap();
        sqlx::query(retry_now)
            .bind(stuck.id.as_str())
            .execute(&db)
            .await
            .unwrap();
    }
    let status = w.maintenance_job(&a, &stuck.id).await.unwrap();
    assert_eq!((status.attempts, status.processed.get()), (0, 1));
    assert_eq!(
        kinds(&w, &a, &r.id, &stuck.id).await,
        [IntegrityFindingKind::Inaccessible]
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn integrity_percent_is_for_scans_and_defaults_to_everything() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/scan-percent", 4000).await;
    let mut request = StartMaintenanceRequest {
        idempotency_key: "old".parse().unwrap(),
        kind: MaintenanceKind::IntegrityScan,
        root_id: r.id.clone(),
        percent: None,
    };
    let job = w.start_maintenance(&a, &request).await.unwrap();
    assert_eq!(job.percent, Some(100.try_into().unwrap()));
    // Jobs queued before `percent` existed replay and scan everything.
    sqlx::query("UPDATE maintenance_jobs SET request=request-'percent' WHERE id=$1")
        .bind(job.id.as_str())
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(w.start_maintenance(&a, &request).await.unwrap(), job);
    request.percent = Some(1.try_into().unwrap());
    assert_eq!(
        w.start_maintenance(&a, &request).await.unwrap_err().0,
        ErrorCode::IdempotencyConflict
    );
    request.idempotency_key = "repair".parse().unwrap();
    request.kind = MaintenanceKind::MirrorRepair;
    assert_eq!(
        w.start_maintenance(&a, &request).await.unwrap_err().0,
        ErrorCode::InvalidRequest
    );
    for invalid in [0, 101] {
        assert!(ScanPercent::try_from(invalid).is_err());
    }
}
