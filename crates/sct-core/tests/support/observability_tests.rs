use super::*;
use sct_core::{
    payload::{MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn overdue_tracks_only_successful_publication_and_replay_does_not_refresh_it() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/freshness", 4000).await;
    let initial = w.root_management(&a, &r.id).await.unwrap();
    assert_eq!(initial.backup_freshness, BackupFreshness::NotConfigured);
    let managed = w
        .update_root_management(
            &a,
            &r.id,
            &UpdateRootManagementRequest {
                expected_revision: initial.revision,
                display_name: r.display_name.clone(),
                quota_bytes: r.quota_bytes,
                expected_upload_interval_seconds: Some(60.try_into().unwrap()),
            },
        )
        .await
        .unwrap();
    assert_eq!(managed.backup_freshness, BackupFreshness::NeverCommitted);
    assert!(managed.next_expected_at_ms.is_none());
    let e = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap();
    let upload = ready_bytes(&e, &w, &a, &r.id, "first", b"saved")
        .await
        .unwrap();
    assert_eq!(
        w.root_management(&a, &r.id).await.unwrap().backup_freshness,
        BackupFreshness::NeverCommitted
    );
    e.commit_upload(&a, &r.id, &upload).await.unwrap();
    e.tick().await.unwrap();
    let committed = w.root_management(&a, &r.id).await.unwrap();
    assert_eq!(committed.backup_freshness, BackupFreshness::OnTime);
    assert_eq!(
        committed.next_expected_at_ms.unwrap().get() - committed.last_commit_at_ms.unwrap().get(),
        60000
    );
    sqlx::query(
        "UPDATE roots SET last_commit_at=clock_timestamp()-interval '2 minutes' WHERE id=$1",
    )
    .bind(r.id.as_str())
    .execute(&db)
    .await
    .unwrap();
    let stale = w.root_management(&a, &r.id).await.unwrap();
    assert_eq!(stale.backup_freshness, BackupFreshness::Overdue);
    e.commit_upload(&a, &r.id, &upload).await.unwrap();
    assert_eq!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .last_commit_at_ms,
        stale.last_commit_at_ms
    );
    let attempt = ready_bytes(&e, &w, &a, &r.id, "second", b"not committed")
        .await
        .unwrap();
    e.abort_upload(&a, &r.id, &attempt).await.unwrap();
    assert_eq!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .last_commit_at_ms,
        stale.last_commit_at_ms
    );
    let metrics = w.service_metrics(&a).await.unwrap();
    assert!(metrics.freshness.contains(&("overdue".into(), 1)));
    let text = serde_json::to_string(&metrics.capacity).unwrap();
    assert!(!text.contains(r.id.as_str()));
    // Migration backfill uses committed publication audit, never admission time.
    sqlx::query("UPDATE roots SET last_commit_at=NULL WHERE id=$1")
        .bind(r.id.as_str())
        .execute(&db)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../migrations/0018_commit_freshness.sql"))
        .execute(&db)
        .await
        .unwrap();
    assert!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .last_commit_at_ms
            .is_some()
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn quota_and_allocation_utilization_are_aggregate_only() {
    let (w, a, db) = setup().await;
    let e = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap();
    let roomy = root(&w, &a, "/quota-roomy", 3000).await.id;
    let full = root(&w, &a, "/quota-full", 3000).await.id;
    let idle = root(&w, &a, "/quota-idle", 3000).await.id;
    sqlx::query("UPDATE roots SET quota=CASE WHEN id=$1 THEN 10 ELSE 5 END WHERE id IN ($1,$2)")
        .bind(roomy.as_str())
        .bind(full.as_str())
        .execute(&db)
        .await
        .unwrap();
    for (r, bytes) in [(&roomy, &b"1234"[..]), (&full, &b"12345"[..])] {
        let upload = ready_bytes(&e, &w, &a, r, "f", bytes).await.unwrap();
        e.commit_upload(&a, r, &upload).await.unwrap();
        e.tick().await.unwrap();
        // Publication caches exactly what GET usage reports.
        let usage = w.root_usage(&a, r).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT retained_unique_bytes FROM roots WHERE id=$1"
            )
            .bind(r.as_str())
            .fetch_one(&db)
            .await
            .unwrap(),
            Some(usage.unique_retained_bytes.get() as i64)
        );
        assert_eq!(usage.quota_bytes.get(), if r == &full { 5 } else { 10 });
    }
    sqlx::query("UPDATE allocations SET capacity=occupied WHERE root_id=$1")
        .bind(full.as_str())
        .execute(&db)
        .await
        .unwrap();
    let metrics = w.service_metrics(&a).await.unwrap();
    assert_eq!(metrics.quota_stale_roots, 1);
    assert_eq!(metrics.quota_utilization.max_ratio, 1.0);
    let mut quota = metrics.quota_utilization.bands.clone();
    quota.sort();
    assert_eq!(quota, [("at_least_95".into(), 1), ("below_80".into(), 1)]);
    assert_eq!(metrics.allocation_utilization.max_ratio, 1.0);
    let allocation: i64 = metrics
        .allocation_utilization
        .bands
        .iter()
        .map(|(_, n)| n)
        .sum();
    assert_eq!(allocation, 3);
    assert!(
        metrics
            .allocation_utilization
            .bands
            .contains(&("at_least_95".into(), 1))
    );
    let text = format!(
        "{:?}{:?}",
        metrics.quota_utilization.bands, metrics.allocation_utilization.bands
    );
    for r in [&roomy, &full, &idle] {
        assert!(!text.contains(r.as_str()));
    }
}
