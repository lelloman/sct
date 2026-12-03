use super::*;
use super::{
    policy_preview_tests::complete_preview,
    tree_build_tests::{admitted, stage_files},
    tree_publication_tests::{patch, seal},
};
use sct_core::{
    payload::{MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

fn engine(w: &Writer) -> TransferEngine {
    TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        86400,
    )
    .unwrap()
}
/// Installs a policy directly in the catalog, bypassing API admission checks.
async fn install(db: &PgPool, root: &RootId, policy: serde_json::Value, quota: i64) {
    sqlx::query("UPDATE roots SET default_policy=$2,quota=$3 WHERE id=$1")
        .bind(root.as_str())
        .bind(policy)
        .bind(quota)
        .execute(db)
        .await
        .unwrap();
}
async fn commit(
    e: &TransferEngine,
    w: &Writer,
    a: &Actor,
    r: &RootId,
    name: &str,
    bytes: &[u8],
) -> CommitReceipt {
    let upload = ready_bytes(e, w, a, r, name, bytes).await.unwrap();
    let receipt = e.commit_upload(a, r, &upload).await.unwrap();
    // Release root ownership held for cleanup of outgoing copies.
    e.tick().await.unwrap();
    receipt
}
/// Drives admission until it settles; returns the rejection, if any.
async fn admission(
    e: &TransferEngine,
    w: &Writer,
    a: &Actor,
    r: &RootId,
    name: &str,
    bytes: &[u8],
) -> std::result::Result<UploadId, ErrorCode> {
    let upload = plan_bytes(e, w, a, r, name, bytes).await.unwrap();
    for _ in 0..20 {
        match e.admit_upload(a, r, &upload).await {
            Err(error) => {
                // A rejected upload still owns the root until it is aborted.
                e.abort_upload(a, r, &upload).await.unwrap();
                return Err(error.0);
            }
            Ok(s) if s.admission == AdmissionState::Admitted => return Ok(upload),
            Ok(_) => {}
        }
    }
    panic!("admission did not settle");
}
/// Moves a supersession instant into the past (tests only; it is write-once).
async fn backdate(db: &PgPool, version: &VersionId, days: i64) {
    sqlx::raw_sql("ALTER TABLE file_versions DISABLE TRIGGER superseded_at_write_once")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE file_versions SET superseded_at=superseded_at-make_interval(days=>$2::int) WHERE id=$1 AND superseded_at IS NOT NULL")
        .bind(version.as_str())
        .bind(days)
        .execute(db)
        .await
        .unwrap();
    sqlx::raw_sql("ALTER TABLE file_versions ENABLE TRIGGER superseded_at_write_once")
        .execute(db)
        .await
        .unwrap();
}
async fn live(db: &PgPool, root: &RootId) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT id FROM file_versions WHERE root_id=$1 AND NOT retired ORDER BY sequence",
    )
    .bind(root.as_str())
    .fetch_all(db)
    .await
    .unwrap()
}
async fn due_in_days(db: &PgPool, root: &RootId) -> Option<f64> {
    sqlx::query_scalar("SELECT (extract(epoch FROM retention_due_at-clock_timestamp())/86400)::float8 FROM roots WHERE id=$1")
        .bind(root.as_str())
        .fetch_one(db)
        .await
        .unwrap()
}

fn floor(days: u64) -> RetentionPolicy {
    RetentionPolicy {
        mode: RetentionMode::Strict,
        keep_versions: 1.try_into().unwrap(),
        min_superseded_days: days.try_into().unwrap(),
    }
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn floor_policies_are_accepted_within_the_administrator_bound() {
    let (w, a, _) = setup().await;
    let mut req = request(a.principal_id(), "/floor-bound-api", 4000);
    req.default_policy = floor(7);
    let created = w.create_root(&a, &req).await.unwrap();
    assert_eq!(created.default_policy, floor(7));
    let r = root(&w, &a, "/floor-api", 4000).await;
    let scope = PolicyScope::Root {
        root_id: r.id.clone(),
    };
    let current = w.effective_policy(&a, &scope).await.unwrap();
    assert_eq!(current.policy, floor(0));
    assert_eq!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .max_superseded_days,
        RetentionDays::MAX
    );
    w.set_policy_constraints(
        &a,
        &r.id,
        &PolicyConstraintsRequest {
            expected_revision: r.revision.clone(),
            min_versions: 1.try_into().unwrap(),
            max_versions: 5.try_into().unwrap(),
            allow_relaxed: true,
            max_superseded_days: 30.try_into().unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .max_superseded_days
            .get(),
        30
    );
    let r = w.inspect_root(&a, &r.id).await.unwrap();
    let set = |days: u64| SetPolicyRequest {
        scope: scope.clone(),
        expected_revision: current.revision.clone(),
        expected_scope_revision: r.revision.clone(),
        policy: floor(days),
        versioning: VersioningMode::IndependentFiles,
    };
    assert_eq!(
        w.set_policy(&a, &set(31)).await.unwrap_err().0,
        ErrorCode::Forbidden
    );
    let change = |days: u64| PreviewChangeRequest {
        expected_root_revision: r.revision.clone(),
        change: PolicyChange::Set {
            scope: scope.clone(),
            expected_policy_revision: current.revision.clone(),
            policy: floor(days),
        },
    };
    assert_eq!(
        w.preview_change(&a, &r.id, &change(31))
            .await
            .unwrap_err()
            .0,
        ErrorCode::Forbidden
    );
    w.preview_change(&a, &r.id, &change(30)).await.unwrap();
    assert_eq!(w.set_policy(&a, &set(30)).await.unwrap().policy, floor(30));
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn sql_floor_helper_agrees_with_policy_at_day_boundaries() {
    let (_, _, db) = setup().await;
    for days in [0u64, 1, 7] {
        let p = floor(days);
        for offset in [None, Some(0), Some(1), Some(days * 86_400)]
            .into_iter()
            .chain((days > 0).then(|| Some(days * 86_400 - 1)))
        {
            let (elapsed, age): (bool, Option<f64>) = sqlx::query_as("SELECT retention_floor_elapsed(t,$1),extract(epoch FROM clock_timestamp()-t)::float8 FROM (SELECT clock_timestamp()-make_interval(secs=>$2::float8) t) x WHERE $2 IS NOT NULL UNION ALL SELECT retention_floor_elapsed(NULL,$1),NULL WHERE $2 IS NULL")
                .bind(days as i64)
                .bind(offset.map(|o| o as f64))
                .fetch_one(&db)
                .await
                .unwrap();
            let age = age.map(|s| std::time::Duration::from_secs_f64(s.max(0.0)));
            assert_eq!(
                elapsed,
                !sct_core::policy::floor_protected(&p, 1, age),
                "days {days} offset {offset:?}"
            );
        }
    }
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn strict_floor_keeps_superseded_history_until_elapsed_then_rotates_it() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-strict", 4000).await.id;
    let e = engine(&w);
    install(
        &db,
        &r,
        json!({"mode":"strict","keep_versions":1,"min_superseded_days":7}),
        10,
    )
    .await;
    let v1 = commit(&e, &w, &a, &r, "f", b"1111").await;
    let v2 = commit(&e, &w, &a, &r, "f", b"2222").await;
    // Keep-1 would retire v1, but it has been superseded for less than 7 days.
    assert_eq!(
        live(&db, &r).await,
        [v1.version_id.as_str(), v2.version_id.as_str()]
    );
    let due = due_in_days(&db, &r).await.unwrap();
    assert!((6.99..=7.0).contains(&due), "{due}");
    let before: Vec<(String, bool, Option<f64>)> = sqlx::query_as("SELECT id,retired,extract(epoch FROM superseded_at)::float8 FROM file_versions ORDER BY sequence").fetch_all(&db).await.unwrap();
    // Floor-protected history makes the quota full; nothing stored is touched.
    assert_eq!(
        admission(&e, &w, &a, &r, "f", b"3333").await.unwrap_err(),
        ErrorCode::QuotaExhausted
    );
    let after: Vec<(String, bool, Option<f64>)> = sqlx::query_as("SELECT id,retired,extract(epoch FROM superseded_at)::float8 FROM file_versions ORDER BY sequence").fetch_all(&db).await.unwrap();
    assert_eq!(before, after);
    backdate(&db, &v1.version_id, 7).await;
    let upload = admission(&e, &w, &a, &r, "f", b"3333").await.unwrap();
    e.upload_chunk(
        &a,
        &r,
        &upload,
        &digest(b"3333").parse().unwrap(),
        b"3333".to_vec(),
    )
    .await
    .unwrap();
    for _ in 0..20 {
        if e.seal_upload(&a, &r, &upload).await.unwrap().upload.state == SessionState::Ready {
            break;
        }
    }
    let v3 = e.commit_upload(&a, &r, &upload).await.unwrap();
    assert_eq!(
        live(&db, &r).await,
        [v2.version_id.as_str(), v3.version_id.as_str()]
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn publication_also_rotates_older_elapsed_history_of_the_same_entry() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-sweep", 4000).await.id;
    let e = engine(&w);
    install(
        &db,
        &r,
        json!({"mode":"strict","keep_versions":1,"min_superseded_days":7}),
        4000,
    )
    .await;
    let v: Vec<CommitReceipt> =
        futures_sequence(&e, &w, &a, &r, &[b"aaaa", b"bbbb", b"cccc"]).await;
    let other = commit(&e, &w, &a, &r, "g", b"gggg").await;
    let other2 = commit(&e, &w, &a, &r, "g", b"hhhh").await;
    assert_eq!(live(&db, &r).await.len(), 5);
    for version in [&v[0], &v[1], &other] {
        backdate(&db, &version.version_id, 30).await;
    }
    let v4 = commit(&e, &w, &a, &r, "f", b"dddd").await;
    // Both elapsed versions of "f" retire; the outgoing one and "g" are untouched.
    assert_eq!(
        live(&db, &r).await,
        [
            v[2].version_id.as_str(),
            other.version_id.as_str(),
            other2.version_id.as_str(),
            v4.version_id.as_str()
        ]
    );
    // With no floor the rotation is exactly keep-N.
    install(&db, &r, json!({"mode":"strict","keep_versions":1}), 4000).await;
    let v5 = commit(&e, &w, &a, &r, "f", b"eeee").await;
    assert_eq!(
        live(&db, &r).await,
        [
            other.version_id.as_str(),
            other2.version_id.as_str(),
            v5.version_id.as_str()
        ]
    );
}
async fn futures_sequence(
    e: &TransferEngine,
    w: &Writer,
    a: &Actor,
    r: &RootId,
    payloads: &[&[u8]],
) -> Vec<CommitReceipt> {
    let mut receipts = vec![];
    for bytes in payloads {
        receipts.push(commit(e, w, a, r, "f", bytes).await);
    }
    receipts
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn relaxed_admission_skips_floor_protected_candidates_until_elapsed() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-relaxed", 4000).await.id;
    let e = engine(&w);
    install(
        &db,
        &r,
        json!({"mode":"relaxed","keep_versions":3,"min_superseded_days":7}),
        10,
    )
    .await;
    let v1 = commit(&e, &w, &a, &r, "f", b"1111").await;
    let v2 = commit(&e, &w, &a, &r, "f", b"2222").await;
    assert_eq!(
        admission(&e, &w, &a, &r, "f", b"3333").await.unwrap_err(),
        ErrorCode::QuotaExhausted
    );
    assert_eq!(live(&db, &r).await.len(), 2);
    // A read pin still protects an elapsed candidate.
    backdate(&db, &v1.version_id, 8).await;
    let pin = w.pin_version(&a, &r, &v1.version_id).await.unwrap();
    assert_eq!(
        admission(&e, &w, &a, &r, "f", b"3333").await.unwrap_err(),
        ErrorCode::QuotaExhausted
    );
    w.release_read_pin(&a, &pin).await.unwrap();
    let upload = admission(&e, &w, &a, &r, "f", b"3333").await.unwrap();
    assert_eq!(live(&db, &r).await, [v2.version_id.as_str()]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM transfer_audit WHERE event='admission_retirement'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        1
    );
    e.abort_upload(&a, &r, &upload).await.unwrap();
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn atomic_snapshots_honour_the_floor() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-tree", 4000).await.id;
    sqlx::query("UPDATE pools SET capacity=220000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE allocations SET capacity=100000")
        .execute(&db)
        .await
        .unwrap();
    let e = engine(&w);
    let parent = w.resolve_path(&a, &r, &"/".parse().unwrap()).await.unwrap();
    let dir = mkdir(
        &w,
        &a,
        &r,
        &parent.id,
        "snap",
        VersioningMode::AtomicDirectory,
    )
    .await;
    sqlx::query("UPDATE entries SET policy=$2,policy_id='snap-policy',policy_revision='r',versioning='atomic_directory' WHERE id=$1")
        .bind(dir.id.as_str())
        .bind(json!({"mode":"strict","keep_versions":1,"min_superseded_days":3}))
        .execute(&db)
        .await
        .unwrap();
    let draft = stage_files(&e, &w, &a, &r, &dir.id, &[b"tree".to_vec()], 0).await;
    admitted(&e, &a, &r, &draft).await;
    e.upload_chunk(
        &a,
        &r,
        &draft,
        &digest(b"tree").parse().unwrap(),
        b"tree".to_vec(),
    )
    .await
    .unwrap();
    seal(&e, &a, &r, &draft).await;
    let first = e.commit_upload(&a, &r, &draft).await.unwrap();
    let second = patch(&e, &w, &a, &r, &dir.id, None).await;
    seal(&e, &a, &r, &second).await;
    let second = e.commit_upload(&a, &r, &second).await.unwrap();
    let snapshots = |db: PgPool| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT id FROM file_versions WHERE kind='directory' AND NOT retired ORDER BY sequence",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    assert_eq!(
        snapshots(db.clone()).await,
        [first.version_id.as_str(), second.version_id.as_str()]
    );
    backdate(&db, &first.version_id, 3).await;
    let third = patch(&e, &w, &a, &r, &dir.id, None).await;
    seal(&e, &a, &r, &third).await;
    let third = e.commit_upload(&a, &r, &third).await.unwrap();
    assert_eq!(
        snapshots(db.clone()).await,
        [second.version_id.as_str(), third.version_id.as_str()]
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn previews_split_retire_now_and_loss_when_the_floor_is_lowered() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-preview", 4000).await.id;
    let e = engine(&w);
    install(
        &db,
        &r,
        json!({"mode":"strict","keep_versions":3,"min_superseded_days":7}),
        4000,
    )
    .await;
    let v = futures_sequence(
        &e,
        &w,
        &a,
        &r,
        &[b"aaaa", b"bbbb", b"cccc", b"dddd", b"eeee"],
    )
    .await;
    // Two versions beyond keep-3 are held by the floor.
    assert_eq!(live(&db, &r).await.len(), 5);
    backdate(&db, &v[0].version_id, 10).await;
    let scope = PolicyScope::Root { root_id: r.clone() };
    let current = w.effective_policy(&a, &scope).await.unwrap();
    let change = |policy: serde_json::Value| PolicyChange::Set {
        scope: scope.clone(),
        expected_policy_revision: current.revision.clone(),
        policy: serde_json::from_value(policy).unwrap(),
    };
    let lowered = complete_preview(
        &w,
        &a,
        &r,
        change(json!({"mode":"strict","keep_versions":3})),
    )
    .await;
    // Dropping the floor retires both beyond-count versions now.
    assert_eq!(
        (
            lowered.versions_to_retire.get(),
            lowered.versions_deferred.get(),
            lowered.versions_losing_protection.get()
        ),
        (2, 0, 0)
    );
    let relaxed = complete_preview(
        &w,
        &a,
        &r,
        change(json!({"mode":"relaxed","keep_versions":3})),
    )
    .await;
    assert_eq!(
        (
            relaxed.versions_to_retire.get(),
            relaxed.versions_deferred.get(),
            relaxed.versions_losing_protection.get()
        ),
        (2, 0, 2)
    );
    let applied = e
        .apply_change(
            &a,
            &r,
            &ApplyChangeRequest {
                idempotency_key: "floor-lowered".parse().unwrap(),
                preview_id: lowered.id,
                expected_root_revision: lowered.root_revision,
                acknowledge_retention_effect: true,
            },
        )
        .await
        .unwrap();
    // A floor was involved, so the root is immediately due for expiry.
    assert!(due_in_days(&db, &r).await.unwrap() <= 0.0);
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    assert_eq!(
        e.lifecycle_job(&a, &r, &applied.id).await.unwrap().state,
        LifecycleState::Completed
    );
    assert_eq!(live(&db, &r).await.len(), 3);
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn policy_changes_require_manage_policy() {
    let (w, a, _) = setup().await;
    let r = root(&w, &a, "/floor-authority", 4000).await;
    w.create_principal(&a, &"writer".parse().unwrap())
        .await
        .unwrap();
    let token = w.issue_token(&a, &"writer".parse().unwrap()).await.unwrap();
    let writer = w.authenticate(&token.secret, false, None).await.unwrap();
    w.create_grant(
        &a,
        &CreateGrantRequest {
            root_id: r.id.clone(),
            principal_id: "writer".parse().unwrap(),
            capabilities: vec![Capability::ListRead, Capability::Write],
        },
    )
    .await
    .unwrap();
    let scope = PolicyScope::Root {
        root_id: r.id.clone(),
    };
    let current = w.effective_policy(&writer, &scope).await.unwrap();
    assert_eq!(
        w.set_policy(
            &writer,
            &SetPolicyRequest {
                scope: scope.clone(),
                expected_revision: current.revision.clone(),
                expected_scope_revision: r.revision.clone(),
                policy: floor(0),
                versioning: VersioningMode::IndependentFiles,
            },
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::Forbidden
    );
    assert_eq!(
        w.preview_change(
            &writer,
            &r.id,
            &PreviewChangeRequest {
                expected_root_revision: r.revision.clone(),
                change: PolicyChange::Set {
                    scope,
                    expected_policy_revision: current.revision,
                    policy: floor(0),
                },
            },
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::Forbidden
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn constraints_cannot_undercut_an_existing_floor() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-bound", 4000).await;
    install(
        &db,
        &r.id,
        json!({"mode":"strict","keep_versions":1,"min_superseded_days":30}),
        4000,
    )
    .await;
    let constraints = |days: u64, revision: Revision| PolicyConstraintsRequest {
        expected_revision: revision,
        min_versions: 1.try_into().unwrap(),
        max_versions: 10.try_into().unwrap(),
        allow_relaxed: true,
        max_superseded_days: days.try_into().unwrap(),
    };
    let revision = w.inspect_root(&a, &r.id).await.unwrap().revision;
    assert_eq!(
        w.set_policy_constraints(&a, &r.id, &constraints(29, revision.clone()))
            .await
            .unwrap_err()
            .0,
        ErrorCode::InvalidRequest
    );
    w.set_policy_constraints(&a, &r.id, &constraints(30, revision))
        .await
        .unwrap();
}
async fn drive_expiry(e: &TransferEngine, w: &Writer, a: &Actor, r: &RootId) -> MaintenanceJob {
    let list = ListRequest {
        limit: 100.try_into().unwrap(),
        cursor: None,
    };
    for _ in 0..20 {
        e.tick().await.unwrap();
        let jobs = w.list_maintenance(a, Some(r), &list).await.unwrap().jobs;
        if let Some(job) = jobs
            .iter()
            .rev()
            .find(|j| j.kind == MaintenanceKind::RetentionExpiry)
            && job.state == MaintenanceState::Completed
        {
            return job.clone();
        }
    }
    panic!("retention expiry did not complete");
}
async fn make_due(db: &PgPool, r: &RootId) {
    sqlx::query("UPDATE roots SET retention_due_at=clock_timestamp() WHERE id=$1")
        .bind(r.as_str())
        .execute(db)
        .await
        .unwrap();
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn deferred_expiry_unblocks_a_full_quota_once_the_floor_elapses() {
    let (w, a, db) = setup().await;
    let mut req = request(a.principal_id(), "/floor-expiry", 4000);
    req.quota_bytes = 10.try_into().unwrap();
    req.default_policy = floor(7);
    let r = w.create_root(&a, &req).await.unwrap();
    let r = w
        .update_root(
            &a,
            &r.id,
            &UpdateRootRequest {
                expected_revision: r.revision,
                display_name: r.display_name,
                state: RootState::Enabled,
                placement: r.placement,
                quota_bytes: r.quota_bytes,
            },
        )
        .await
        .unwrap()
        .id;
    let e = engine(&w);
    let v1 = commit(&e, &w, &a, &r, "f", b"1111").await;
    let v2 = commit(&e, &w, &a, &r, "f", b"2222").await;
    assert_eq!(
        admission(&e, &w, &a, &r, "f", b"3333").await.unwrap_err(),
        ErrorCode::QuotaExhausted
    );
    // Not yet due: ticking queues nothing and nothing is retired.
    e.tick().await.unwrap();
    assert_eq!(live(&db, &r).await.len(), 2);
    backdate(&db, &v1.version_id, 7).await;
    make_due(&db, &r).await;
    let job = drive_expiry(&e, &w, &a, &r).await;
    assert!(job.processed.get() >= 2);
    assert_eq!(live(&db, &r).await, [v2.version_id.as_str()]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM transfer_audit WHERE event='retention_expiry_retirement' AND details->>'version_id'=$1")
            .bind(v1.version_id.as_str())
            .fetch_one(&db)
            .await
            .unwrap(),
        1
    );
    // Payload of the retired version is reclaimed and nothing more is due.
    assert_eq!(
        w.root_usage(&a, &r)
            .await
            .unwrap()
            .unique_retained_bytes
            .get(),
        4
    );
    assert_eq!(due_in_days(&db, &r).await, None);
    // Expiry completion refreshes the cached quota usage for metrics.
    assert_eq!(
        sqlx::query_scalar::<_, Option<i64>>("SELECT retained_unique_bytes FROM roots WHERE id=$1")
            .bind(r.as_str())
            .fetch_one(&db)
            .await
            .unwrap(),
        Some(4)
    );
    let v3 = commit(&e, &w, &a, &r, "f", b"3333").await;
    assert_eq!(
        live(&db, &r).await,
        [v2.version_id.as_str(), v3.version_id.as_str()]
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn expiry_reschedules_for_history_still_inside_the_floor() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-next", 4000).await.id;
    let e = engine(&w);
    install(
        &db,
        &r,
        json!({"mode":"strict","keep_versions":1,"min_superseded_days":7}),
        4000,
    )
    .await;
    let v = futures_sequence(&e, &w, &a, &r, &[b"aaaa", b"bbbb", b"cccc"]).await;
    backdate(&db, &v[0].version_id, 8).await;
    backdate(&db, &v[1].version_id, 2).await;
    make_due(&db, &r).await;
    drive_expiry(&e, &w, &a, &r).await;
    assert_eq!(
        live(&db, &r).await,
        [v[1].version_id.as_str(), v[2].version_id.as_str()]
    );
    // v[1] was superseded two days ago: due again in five days.
    let due = due_in_days(&db, &r).await.unwrap();
    assert!((4.99..=5.0).contains(&due), "{due}");
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn previews_defer_retirement_when_a_floor_is_introduced() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-defer", 4000).await.id;
    let e = engine(&w);
    install(&db, &r, json!({"mode":"strict","keep_versions":3}), 4000).await;
    let v = futures_sequence(&e, &w, &a, &r, &[b"aaaa", b"bbbb", b"cccc"]).await;
    backdate(&db, &v[0].version_id, 30).await;
    let scope = PolicyScope::Root { root_id: r.clone() };
    let current = w.effective_policy(&a, &scope).await.unwrap();
    let preview = complete_preview(
        &w,
        &a,
        &r,
        PolicyChange::Set {
            scope,
            expected_policy_revision: current.revision,
            policy: floor(7),
        },
    )
    .await;
    // v[0] has been superseded for 30 days and retires now; v[1] waits.
    assert_eq!(
        (
            preview.versions_to_retire.get(),
            preview.versions_deferred.get(),
            preview.versions_losing_protection.get()
        ),
        (1, 1, 0)
    );
    let versions = w
        .preview_versions(
            &a,
            &r,
            &preview.id,
            &ListRequest {
                limit: 10.try_into().unwrap(),
                cursor: None,
            },
        )
        .await
        .unwrap()
        .versions;
    let effects: BTreeMap<String, (bool, bool, bool)> = versions
        .iter()
        .map(|p| {
            (
                p.version_id.as_str().into(),
                (p.retire, p.deferred, p.loses_protection),
            )
        })
        .collect();
    assert_eq!(
        effects,
        BTreeMap::from([
            (v[0].version_id.as_str().into(), (true, false, false)),
            (v[1].version_id.as_str().into(), (false, true, false)),
        ])
    );
    let job = e
        .apply_change(
            &a,
            &r,
            &ApplyChangeRequest {
                idempotency_key: "floor-introduced".parse().unwrap(),
                preview_id: preview.id,
                expected_root_revision: preview.root_revision,
                acknowledge_retention_effect: true,
            },
        )
        .await
        .unwrap();
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    assert_eq!(
        e.lifecycle_job(&a, &r, &job.id).await.unwrap().state,
        LifecycleState::Completed
    );
    drive_expiry(&e, &w, &a, &r).await;
    assert_eq!(
        live(&db, &r).await,
        [v[1].version_id.as_str(), v[2].version_id.as_str()]
    );
    let due = due_in_days(&db, &r).await.unwrap();
    assert!((6.99..=7.0).contains(&due), "{due}");
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn moving_into_a_floor_scope_schedules_expiry() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/floor-move", 4000).await.id;
    let e = engine(&w);
    let top = w.resolve_path(&a, &r, &"/".parse().unwrap()).await.unwrap();
    let held = mkdir(
        &w,
        &a,
        &r,
        &top.id,
        "held",
        VersioningMode::IndependentFiles,
    )
    .await;
    let scope = PolicyScope::Entry {
        root_id: r.clone(),
        entry_id: held.id.clone(),
    };
    let inherited = w.effective_policy(&a, &scope).await.unwrap();
    w.set_policy(
        &a,
        &SetPolicyRequest {
            scope,
            expected_revision: inherited.revision,
            expected_scope_revision: held.revision.clone(),
            policy: floor(7),
            versioning: VersioningMode::IndependentFiles,
        },
    )
    .await
    .unwrap();
    commit(&e, &w, &a, &r, "f", b"ffff").await;
    let file = w
        .resolve_path(&a, &r, &"/f".parse().unwrap())
        .await
        .unwrap();
    let held = w.inspect_entry(&a, &held.id).await.unwrap();
    assert_eq!(due_in_days(&db, &r).await, None);
    let preview = complete_preview(
        &w,
        &a,
        &r,
        PolicyChange::Move {
            entry_id: file.id.clone(),
            expected_revision: file.revision.clone(),
            parent_id: held.id.clone(),
            expected_parent_revision: held.revision.clone(),
            name: "f".parse().unwrap(),
        },
    )
    .await;
    e.apply_change(
        &a,
        &r,
        &ApplyChangeRequest {
            idempotency_key: "floor-move".parse().unwrap(),
            preview_id: preview.id,
            expected_root_revision: preview.root_revision,
            acknowledge_retention_effect: true,
        },
    )
    .await
    .unwrap();
    assert!(due_in_days(&db, &r).await.unwrap() <= 0.0);
    for _ in 0..5 {
        e.tick().await.unwrap();
    }
    drive_expiry(&e, &w, &a, &r).await;
    assert_eq!(live(&db, &r).await.len(), 1);
}
