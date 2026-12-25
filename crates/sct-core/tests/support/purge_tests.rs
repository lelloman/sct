use super::*;
use sct_core::{
    payload::{MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn purge_is_explicit_idempotent_shared_and_pin_safe() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/purge", 4000).await;
    sqlx::query(
        "UPDATE roots SET default_policy=jsonb_set(default_policy,'{keep_versions}','200')",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE pools SET capacity=220000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE allocations SET capacity=100000")
        .execute(&db)
        .await
        .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]);
    let e = TransferEngine::new(w.clone(), stores, 2, 60).unwrap();
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"shared")
        .await
        .unwrap();
    let old = e.commit_upload(&a, &r.id, &u).await.unwrap();
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"shared")
        .await
        .unwrap();
    let current = e.commit_upload(&a, &r.id, &u).await.unwrap();
    let historical = |revision, version| PurgeRequest {
        idempotency_key: key(),
        expected_revision: revision,
        target: PurgeTarget::HistoricalVersion {
            version_id: version,
        },
    };
    let revision = w.inspect_root(&a, &r.id).await.unwrap().revision;
    assert_eq!(
        e.purge(
            &a,
            &r.id,
            &historical(revision.clone(), current.version_id.clone())
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::InvalidRequest
    );
    let pin = w.pin_version(&a, &r.id, &old.version_id).await.unwrap();
    let request = historical(revision, old.version_id.clone());
    let job = e.purge(&a, &r.id, &request).await.unwrap();
    assert_eq!(e.purge(&a, &r.id, &request).await.unwrap().id, job.id);
    assert_eq!(
        w.pin_version(&a, &r.id, &old.version_id)
            .await
            .unwrap_err()
            .0,
        ErrorCode::NotFound
    );
    for _ in 0..30 {
        e.tick().await.unwrap();
    }
    assert_ne!(
        e.lifecycle_job(&a, &r.id, &job.id).await.unwrap().state,
        LifecycleState::Completed
    );
    w.renew_read_pin(&a, &r.id, &pin).await.unwrap();
    w.release_read_pin(&a, &pin).await.unwrap();
    finish(&e, &a, &r.id, &job.id).await;
    let mut read = e
        .download(&a, &r.id, &current.version_id, None)
        .await
        .unwrap();
    assert_eq!(read.next().await.unwrap().unwrap(), b"shared".as_slice());
    assert!(read.next().await.unwrap().is_none());
    drop(read);
    let file = w
        .resolve_path(&a, &r.id, &"/file".parse().unwrap())
        .await
        .unwrap();
    let hidden_request = |revision| PurgeRequest {
        idempotency_key: key(),
        expected_revision: revision,
        target: PurgeTarget::HiddenEntry {
            entry_id: file.id.clone(),
        },
    };
    assert_eq!(
        e.purge(&a, &r.id, &hidden_request(file.revision.clone()))
            .await
            .unwrap_err()
            .0,
        ErrorCode::InvalidRequest
    );
    let hidden = w
        .hide_entry(
            &a,
            &r.id,
            &file.id,
            &HideEntryRequest {
                idempotency_key: key(),
                expected_revision: file.revision,
            },
        )
        .await
        .unwrap();
    w.create_principal(&a, &"operator".parse().unwrap())
        .await
        .unwrap();
    let token = w
        .issue_token(&a, &"operator".parse().unwrap())
        .await
        .unwrap();
    let operator = w.authenticate(&token.secret, false, None).await.unwrap();
    w.create_grant(
        &a,
        &CreateGrantRequest {
            root_id: r.id.clone(),
            principal_id: "operator".parse().unwrap(),
            capabilities: vec![
                Capability::Write,
                Capability::Delete,
                Capability::ManagePolicy,
                Capability::ListRead,
            ],
        },
    )
    .await
    .unwrap();
    let request = hidden_request(hidden.revision);
    assert_eq!(
        e.purge(&operator, &r.id, &request).await.unwrap_err().0,
        ErrorCode::Forbidden
    );
    let pin = w.pin_version(&a, &r.id, &current.version_id).await.unwrap();
    let job = e.purge(&a, &r.id, &request).await.unwrap();
    assert_eq!(
        w.inspect_entry(&a, &file.id).await.unwrap_err().0,
        ErrorCode::NotFound
    );
    assert_eq!(
        w.pin_version(&a, &r.id, &current.version_id)
            .await
            .unwrap_err()
            .0,
        ErrorCode::NotFound
    );
    assert_eq!(
        e.file_manifest(&a, &r.id, &current.version_id)
            .await
            .unwrap_err()
            .0,
        ErrorCode::NotFound
    );
    w.release_read_pin(&a, &pin).await.unwrap();
    finish(&e, &a, &r.id, &job.id).await;
    assert_eq!(
        e.purge(&a, &r.id, &request).await.unwrap().state,
        LifecycleState::Completed
    );
    let available: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM object_copies WHERE root_id=$1 AND state<>'deleted'",
    )
    .bind(r.id.as_str())
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(available, 0);
}
async fn finish(e: &TransferEngine, a: &Actor, r: &RootId, j: &OperationId) {
    for _ in 0..150 {
        e.tick().await.unwrap();
        if e.lifecycle_job(a, r, j).await.unwrap().state == LifecycleState::Completed {
            return;
        }
    }
    panic!(
        "purge did not finish: {:?}",
        e.lifecycle_job(a, r, j).await.unwrap()
    )
}
fn key() -> IdempotencyKey {
    uuid::Uuid::new_v4().to_string().parse().unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn purge_subtree_resumes_with_atomic_snapshots_and_rechecks_authority() {
    use super::tree_build_tests::{admitted, stage_files};
    use super::tree_publication_tests::seal;
    use sct_core::payload::Fault;
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/purge-tree", 4000).await;
    sqlx::query("UPDATE pools SET capacity=220000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE allocations SET capacity=100000")
        .execute(&db)
        .await
        .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]);
    let e = TransferEngine::new(w.clone(), stores.clone(), 2, 60).unwrap();
    let root_entry = w
        .resolve_path(&a, &r.id, &"/".parse().unwrap())
        .await
        .unwrap();
    let folder = mkdir(
        &w,
        &a,
        &r.id,
        &root_entry.id,
        "folder",
        VersioningMode::IndependentFiles,
    )
    .await;
    let atomic = mkdir(
        &w,
        &a,
        &r.id,
        &folder.id,
        "atomic",
        VersioningMode::AtomicDirectory,
    )
    .await;
    let draft = stage_files(&e, &w, &a, &r.id, &atomic.id, &[b"tree".to_vec()], 0).await;
    admitted(&e, &a, &r.id, &draft).await;
    e.upload_chunk(
        &a,
        &r.id,
        &draft,
        &digest(b"tree").parse().unwrap(),
        b"tree".to_vec(),
    )
    .await
    .unwrap();
    seal(&e, &a, &r.id, &draft).await;
    let snap = e.commit_upload(&a, &r.id, &draft).await.unwrap();
    let child = w
        .snapshot_entry(&a, &r.id, &snap.version_id, &["file-0".parse().unwrap()])
        .await
        .unwrap();
    assert_eq!(
        e.purge(
            &a,
            &r.id,
            &PurgeRequest {
                idempotency_key: key(),
                expected_revision: atomic.revision.clone(),
                target: PurgeTarget::HiddenEntry { entry_id: child.id }
            }
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::NotFound
    );
    sqlx::query("INSERT INTO file_versions(id,root_id,entry_id,manifest,length,kind) SELECT 'purge-copy-'||n,v.root_id,v.entry_id,v.manifest,v.length,v.kind FROM file_versions v CROSS JOIN generate_series(1,130) n WHERE v.id=$1").bind(snap.version_id.as_str()).execute(&db).await.unwrap();
    let folder = w.inspect_entry(&a, &folder.id).await.unwrap();
    let hidden = w
        .hide_entry(
            &a,
            &r.id,
            &folder.id,
            &HideEntryRequest {
                idempotency_key: key(),
                expected_revision: folder.revision,
            },
        )
        .await
        .unwrap();
    w.create_principal(&a, &"purger".parse().unwrap())
        .await
        .unwrap();
    let token = w.issue_token(&a, &"purger".parse().unwrap()).await.unwrap();
    let operator = w.authenticate(&token.secret, false, None).await.unwrap();
    let grant = w
        .create_grant(
            &a,
            &CreateGrantRequest {
                root_id: r.id.clone(),
                principal_id: "purger".parse().unwrap(),
                capabilities: vec![Capability::Purge],
            },
        )
        .await
        .unwrap();
    let mut reader = e
        .download_snapshot_file(
            &a,
            &r.id,
            &snap.version_id,
            &"/file-0".parse().unwrap(),
            None,
        )
        .await
        .unwrap();
    let job = e
        .purge(
            &operator,
            &r.id,
            &PurgeRequest {
                idempotency_key: key(),
                expected_revision: hidden.revision,
                target: PurgeTarget::HiddenEntry {
                    entry_id: folder.id.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        w.snapshot_entry(&a, &r.id, &snap.version_id, &["file-0".parse().unwrap()])
            .await
            .unwrap_err()
            .0,
        ErrorCode::NotFound
    );
    e.tick().await.unwrap(); // enqueue atomic child
    e.tick().await.unwrap(); // first 64 snapshots
    assert_eq!(
        e.lifecycle_job(&a, &r.id, &job.id)
            .await
            .unwrap()
            .processed
            .get(),
        64
    );
    w.update_grant(
        &a,
        &grant.id,
        &UpdateGrantRequest {
            expected_revision: grant.revision,
            capabilities: vec![Capability::ListRead],
        },
    )
    .await
    .unwrap();
    e.tick().await.unwrap();
    assert_eq!(
        e.lifecycle_job(&a, &r.id, &job.id).await.unwrap().state,
        LifecycleState::Blocked
    );
    assert_eq!(reader.next().await.unwrap().unwrap(), b"tree".as_slice());
    drop(reader);
    w.release().await.unwrap();
    let w = w.catalog().acquire_writer().await.unwrap();
    let e = TransferEngine::new(w.clone(), stores, 2, 60).unwrap();
    e.tick().await.unwrap();
    assert_eq!(
        e.lifecycle_job(&a, &r.id, &job.id)
            .await
            .unwrap()
            .processed
            .get(),
        64
    );
    assert!(
        e.resume_lifecycle_job(&operator, &r.id, &job.id)
            .await
            .is_err()
    );
    e.resume_lifecycle_job(&a, &r.id, &job.id).await.unwrap();
    sqlx::query("UPDATE read_pins SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(&db)
        .await
        .unwrap();
    memory.fault(Fault::UnknownDelete).await;
    for _ in 0..15 {
        e.tick().await.unwrap();
    }
    assert_ne!(
        e.lifecycle_job(&a, &r.id, &job.id).await.unwrap().state,
        LifecycleState::Completed
    );
    let charged: i64 = sqlx::query_scalar("SELECT sum(occupied)::bigint FROM allocations")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(charged > 0);
    memory.fault(Fault::None).await;
    finish(&e, &a, &r.id, &job.id).await;
    assert_eq!(
        e.lifecycle_job(&a, &r.id, &job.id)
            .await
            .unwrap()
            .processed
            .get(),
        131
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn purge_completes_while_a_checkpoint_pins_the_content() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/pinned-purge", 4000).await;
    sqlx::query(
        "UPDATE roots SET default_policy=jsonb_set(default_policy,'{keep_versions}','200')",
    )
    .execute(&db)
    .await
    .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]);
    let e = TransferEngine::new(w.clone(), stores, 2, 3600).unwrap();
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"old content")
        .await
        .unwrap();
    let old = e.commit_upload(&a, &r.id, &u).await.unwrap();
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"new content")
        .await
        .unwrap();
    e.commit_upload(&a, &r.id, &u).await.unwrap();
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: key(),
            },
        )
        .await
        .unwrap();
    let directory = std::env::temp_dir().join(format!("sct-checkpoint-{}", uuid::Uuid::new_v4()));
    let exporter = e.clone().with_checkpoint_directory(directory.clone());
    for _ in 0..50 {
        exporter.tick().await.unwrap();
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exported {
            break;
        }
    }
    let exported = w.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(exported.state, CheckpointState::Exported);
    let revision = w.inspect_root(&a, &r.id).await.unwrap().revision;
    let job = e
        .purge(
            &a,
            &r.id,
            &PurgeRequest {
                idempotency_key: key(),
                expected_revision: revision,
                target: PurgeTarget::HistoricalVersion {
                    version_id: old.version_id,
                },
            },
        )
        .await
        .unwrap();
    // The checkpoint's pin keeps the old copy; it does not block the job or the root.
    finish(&e, &a, &r.id, &job.id).await;
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"newer content")
        .await
        .unwrap();
    e.commit_upload(&a, &r.id, &u).await.unwrap();
    let pinned_deleted = |db: PgPool, id: String| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1 AND c.state='deleted'")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    assert_eq!(
        pinned_deleted(db.clone(), checkpoint.id.as_str().into()).await,
        0
    );
    let pins = pinned_generations(&db, &checkpoint.id).await;
    w.release_checkpoint(
        &a,
        &checkpoint.id,
        &ReleaseCheckpointRequest {
            expected_revision: exported.revision,
            acknowledge_release: true,
        },
    )
    .await
    .unwrap();
    // A later sweep reclaims it once released, and the root accepts uploads.
    let mut upload = None;
    for _ in 0..20 {
        e.tick().await.unwrap();
        match ready_bytes(&e, &w, &a, &r.id, "file", b"newest content").await {
            Ok(ready) => {
                upload = Some(ready);
                break;
            }
            Err(error) => assert_eq!(error.0, ErrorCode::RootBusy),
        }
    }
    e.commit_upload(&a, &r.id, &upload.expect("root stayed busy"))
        .await
        .unwrap();
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    assert!(copies_in(&db, &pins, "deleted").await > 0);
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn retention_does_not_hold_the_root_while_a_checkpoint_pins_the_dropped_copy() {
    let (w, a, db) = setup().await;
    // keep_versions 1: each upload drops the previous version's content.
    let r = root(&w, &a, "/pinned-retention", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]);
    let directory = std::env::temp_dir().join(format!("sct-checkpoint-{}", uuid::Uuid::new_v4()));
    let e = TransferEngine::new(w.clone(), stores, 2, 3600)
        .unwrap()
        .with_checkpoint_directory(directory.clone());
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"old content")
        .await
        .unwrap();
    e.commit_upload(&a, &r.id, &u).await.unwrap();
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: key(),
            },
        )
        .await
        .unwrap();
    for _ in 0..50 {
        e.tick().await.unwrap();
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exported {
            break;
        }
    }
    let exported = w.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(exported.state, CheckpointState::Exported);
    // Publishing this retires the old version, whose copy the checkpoint pins.
    let u = ready_bytes(&e, &w, &a, &r.id, "file", b"new content")
        .await
        .unwrap();
    e.commit_upload(&a, &r.id, &u).await.unwrap();
    // The upload's operation still completes, so the root takes the next upload.
    let mut upload = None;
    for _ in 0..20 {
        e.tick().await.unwrap();
        match ready_bytes(&e, &w, &a, &r.id, "file", b"newer content").await {
            Ok(ready) => {
                upload = Some(ready);
                break;
            }
            Err(error) => assert_eq!(error.0, ErrorCode::RootBusy),
        }
    }
    e.commit_upload(&a, &r.id, &upload.expect("root stayed busy"))
        .await
        .unwrap();
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    let pinned = |db: PgPool, id: String, state: &'static str| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1 AND c.state=$2")
            .bind(id)
            .bind(state)
            .fetch_one(&db)
            .await
            .unwrap()
    };
    let id: String = checkpoint.id.as_str().into();
    assert_eq!(pinned(db.clone(), id.clone(), "deleted").await, 0);
    let pins = pinned_generations(&db, &checkpoint.id).await;
    w.release_checkpoint(
        &a,
        &checkpoint.id,
        &ReleaseCheckpointRequest {
            expected_revision: exported.revision,
            acknowledge_release: true,
        },
    )
    .await
    .unwrap();
    // Once released, a later operation's sweep reclaims the copy.
    let mut upload = None;
    for _ in 0..20 {
        e.tick().await.unwrap();
        match ready_bytes(&e, &w, &a, &r.id, "file", b"newest content").await {
            Ok(ready) => {
                upload = Some(ready);
                break;
            }
            Err(error) => assert_eq!(error.0, ErrorCode::RootBusy),
        }
    }
    e.commit_upload(&a, &r.id, &upload.expect("root stayed busy"))
        .await
        .unwrap();
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    assert_eq!(copies_in(&db, &pins, "available").await, 0);
    // Every charge was released exactly once: staging is empty and the root's
    // allocation holds just its live copies.
    let staging: (i64, i64, i64) = sqlx::query_as(
        "SELECT occupied,pending_cleanup,reserved FROM allocations WHERE root_id IS NULL",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(staging, (0, 0, 0));
    let (occupied, live): (i64, i64) = sqlx::query_as("SELECT a.occupied,(SELECT COALESCE(sum(c.bytes),0)::bigint FROM object_copies c WHERE c.allocation_id=a.id AND c.state<>'deleted') FROM allocations a WHERE a.root_id=$1")
        .bind(r.id.as_str())
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(occupied, live);
    let _ = tokio::fs::remove_dir_all(directory).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn an_aborted_upload_does_not_hold_the_root_while_a_checkpoint_pins_its_copies() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/pinned-abort", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]);
    let directory = std::env::temp_dir().join(format!("sct-checkpoint-{}", uuid::Uuid::new_v4()));
    let e = TransferEngine::new(w.clone(), stores, 2, 3600)
        .unwrap()
        .with_checkpoint_directory(directory.clone());
    // Uploaded, never published: its copies are still charged to staging.
    let aborted = ready_bytes(&e, &w, &a, &r.id, "file", b"unpublished")
        .await
        .unwrap();
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: key(),
            },
        )
        .await
        .unwrap();
    for _ in 0..50 {
        e.tick().await.unwrap();
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exported {
            break;
        }
    }
    let exported = w.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(exported.state, CheckpointState::Exported);
    let pinned_copies: Vec<String> = sqlx::query_scalar("SELECT c.generation FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1 AND c.state='available' ORDER BY 1")
        .bind(checkpoint.id.as_str())
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(!pinned_copies.is_empty());
    e.abort_upload(&a, &r.id, &aborted).await.unwrap();
    for _ in 0..20 {
        e.tick().await.unwrap();
    }
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM operations WHERE root_id=$1 AND state IN ('active','recovering','cleaning_up')")
        .bind(r.id.as_str())
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(active, 0, "the aborted upload still holds the root");
    // The pinned copies survive, charged to the root, and staging is empty.
    let available = |db: PgPool, copies: Vec<String>| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM object_copies WHERE generation=ANY($1) AND state='available'",
        )
        .bind(copies)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    assert_eq!(
        available(db.clone(), pinned_copies.clone()).await,
        pinned_copies.len() as i64
    );
    let charges = |db: PgPool, root: String| async move {
        let staging: (i64, i64, i64) = sqlx::query_as(
            "SELECT occupied,pending_cleanup,reserved FROM allocations WHERE root_id IS NULL",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(staging, (0, 0, 0));
        let (occupied, stored): (i64, i64) = sqlx::query_as("SELECT a.occupied,(SELECT COALESCE(sum(c.bytes),0)::bigint FROM object_copies c WHERE c.allocation_id=a.id AND c.state<>'deleted') FROM allocations a WHERE a.root_id=$1")
            .bind(root)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(occupied, stored);
    };
    charges(db.clone(), r.id.as_str().into()).await;
    // Sending the same content again reuses the stored chunk.
    let again = ready_bytes_reusing(&e, &w, &a, &r.id, "file", b"unpublished").await;
    e.commit_upload(&a, &r.id, &again).await.unwrap();
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    let copies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM object_copies WHERE root_id=$1 AND digest=$2 AND state<>'deleted'",
    )
    .bind(r.id.as_str())
    .bind(digest(b"unpublished"))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(copies, 1);
    charges(db.clone(), r.id.as_str().into()).await;
    w.release_checkpoint(
        &a,
        &checkpoint.id,
        &ReleaseCheckpointRequest {
            expected_revision: exported.revision,
            acknowledge_release: true,
        },
    )
    .await
    .unwrap();
    // Replacing the content, with nothing pinned, reclaims every old copy.
    let last = ready_bytes(&e, &w, &a, &r.id, "file", b"replacement")
        .await
        .unwrap();
    e.commit_upload(&a, &r.id, &last).await.unwrap();
    for _ in 0..10 {
        e.tick().await.unwrap();
    }
    assert_eq!(available(db.clone(), pinned_copies).await, 0);
    charges(db.clone(), r.id.as_str().into()).await;
    let _ = tokio::fs::remove_dir_all(directory).await;
}

/// Like `ready_bytes`, but sends no chunk: sealing proves it was already stored.
async fn ready_bytes_reusing(
    e: &TransferEngine,
    w: &Writer,
    a: &Actor,
    root: &RootId,
    name: &str,
    bytes: &[u8],
) -> UploadId {
    let upload = plan_bytes(e, w, a, root, name, bytes).await.unwrap();
    for _ in 0..20 {
        if e.admit_upload(a, root, &upload).await.unwrap().admission == AdmissionState::Admitted {
            break;
        }
    }
    for _ in 0..20 {
        if e.seal_upload(a, root, &upload).await.unwrap().upload.state == SessionState::Ready {
            return upload;
        }
    }
    panic!("the stored chunk was not reused");
}
