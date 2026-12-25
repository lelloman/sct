use super::*;
use sct_core::{
    payload::{Fault, MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn checkpoint_capture_fences_publication_and_failed_restart_keeps_pins() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/checkpoint", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let stores = BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]);
    let engine = TransferEngine::new(w.clone(), stores.clone(), 2, 3600).unwrap();
    let first = ready_bytes(&engine, &w, &a, &r.id, "file", b"first")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &first).await.unwrap();
    engine.tick().await.unwrap();
    let second = ready_bytes(&engine, &w, &a, &r.id, "file", b"second")
        .await
        .unwrap();
    let request = CreateCheckpointRequest {
        idempotency_key: "checkpoint".parse().unwrap(),
    };
    let checkpoint = w.create_checkpoint(&a, &request).await.unwrap();
    assert_eq!(w.create_checkpoint(&a, &request).await.unwrap(), checkpoint);
    engine.tick().await.unwrap(); // Drain boundary; subsequent publication is fenced.
    w.renew().await.unwrap();
    engine.heartbeat().await.unwrap();
    assert_eq!(
        engine
            .commit_upload(&a, &r.id, &second)
            .await
            .unwrap_err()
            .0,
        ErrorCode::RootBusy
    );
    for _ in 0..10 {
        engine.tick().await.unwrap();
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exporting {
            break;
        }
    }
    let captured = w.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(captured.state, CheckpointState::Exporting);
    assert!(captured.pinned_bytes.get() > 0);
    let pinned: i64 =
        sqlx::query_scalar("SELECT count(*) FROM checkpoint_objects WHERE checkpoint_id=$1")
            .bind(checkpoint.id.as_str())
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(pinned >= 2);
    assert_eq!(
        w.release_checkpoint(
            &a,
            &checkpoint.id,
            &ReleaseCheckpointRequest {
                expected_revision: captured.revision.clone(),
                acknowledge_release: false
            }
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::InvalidRequest
    );
    w.release().await.unwrap();
    let resumed = w.catalog().acquire_writer().await.unwrap();
    let engine = TransferEngine::new(resumed.clone(), stores, 2, 3600).unwrap();
    let failed = resumed.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(failed.state, CheckpointState::Failed);
    assert_eq!(failed.pinned_bytes, captured.pinned_bytes);
    engine.tick().await.unwrap(); // Recover the upload's old worker epoch.
    engine.commit_upload(&a, &r.id, &second).await.unwrap();
    engine.tick().await.unwrap();
    let deleted:i64=sqlx::query_scalar("SELECT count(*) FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1 AND c.state='deleted'").bind(checkpoint.id.as_str()).fetch_one(&db).await.unwrap();
    assert_eq!(deleted, 0);
    let pins = pinned_generations(&db, &checkpoint.id).await;
    assert_eq!(
        resumed
            .release_checkpoint(
                &a,
                &checkpoint.id,
                &ReleaseCheckpointRequest {
                    expected_revision: captured.revision,
                    acknowledge_release: true
                }
            )
            .await
            .unwrap_err()
            .0,
        ErrorCode::RevisionConflict
    );
    resumed
        .release_checkpoint(
            &a,
            &checkpoint.id,
            &ReleaseCheckpointRequest {
                expected_revision: failed.revision,
                acknowledge_release: true,
            },
        )
        .await
        .unwrap();
    // The pin kept the dropped copy without holding the root; the next
    // operation's sweep reclaims it now that the checkpoint is released.
    let third = ready_bytes(&engine, &resumed, &a, &r.id, "file", b"third")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &third).await.unwrap();
    for _ in 0..5 {
        engine.tick().await.unwrap();
    }
    assert!(copies_in(&db, &pins, "deleted").await > 0);
    assert!(pinned_generations(&db, &checkpoint.id).await.is_empty());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn checkpoint_drains_queued_uncertain_deletes_before_capturing() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/drain", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]),
        2,
        3600,
    )
    .unwrap();
    let first = ready_bytes(&engine, &w, &a, &r.id, "file", b"first")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &first).await.unwrap();
    engine.tick().await.unwrap();
    let second = ready_bytes(&engine, &w, &a, &r.id, "file", b"second")
        .await
        .unwrap();
    memory.fault(Fault::UnknownDelete).await;
    engine.commit_upload(&a, &r.id, &second).await.unwrap();
    engine.tick().await.unwrap();
    let deleting: i64 =
        sqlx::query_scalar("SELECT count(*) FROM object_copies WHERE state='deleting'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(deleting > 0);
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: "drain".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    engine.tick().await.unwrap();
    assert_eq!(
        w.checkpoint(&a, &checkpoint.id).await.unwrap().state,
        CheckpointState::Fencing
    );
    assert_eq!(
        w.checkpoint(&a, &checkpoint.id)
            .await
            .unwrap()
            .pinned_bytes
            .get(),
        0
    );
    memory.fault(Fault::None).await;
    for _ in 0..10 {
        engine.tick().await.unwrap();
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exporting {
            break;
        }
    }
    assert_eq!(
        w.checkpoint(&a, &checkpoint.id).await.unwrap().state,
        CheckpointState::Exporting
    );
    let deleting: i64 =
        sqlx::query_scalar("SELECT count(*) FROM object_copies WHERE state='deleting'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(deleting, 0);
    let invalid:i64=sqlx::query_scalar("SELECT count(*) FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE c.state<>'available'").fetch_one(&db).await.unwrap();
    assert_eq!(invalid, 0);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn checkpoint_exports_consistent_catalog_inventory_and_verified_hashes() {
    use sct_core::checkpoint_export::{CatalogHeader, CatalogRecord};
    use sha2::{Digest, Sha256};
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/export", 4000).await;
    let memory = Arc::new(MemoryStore::default());
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]),
        2,
        3600,
    )
    .unwrap();
    let first = ready_bytes(&engine, &w, &a, &r.id, "file", b"first")
        .await
        .unwrap();
    let receipt = engine.commit_upload(&a, &r.id, &first).await.unwrap();
    engine.tick().await.unwrap();
    let second = ready_bytes(&engine, &w, &a, &r.id, "file", b"second")
        .await
        .unwrap();
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: "export".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    for _ in 0..10 {
        engine.tick().await.unwrap();
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exporting {
            break;
        }
    }
    let directory = std::env::temp_dir().join(format!("sct-checkpoint-{}", uuid::Uuid::new_v4()));
    let exporter = engine.clone().with_checkpoint_directory(directory.clone());
    let task = tokio::spawn(async move { exporter.tick().await });
    for _ in 0..1000 {
        let frozen: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM checkpoint_barrier)")
            .fetch_one(&db)
            .await
            .unwrap();
        if !frozen {
            break;
        }
        tokio::task::yield_now().await;
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), w.renew())
        .await
        .unwrap()
        .unwrap();
    engine.commit_upload(&a, &r.id, &second).await.unwrap();
    task.await.unwrap().unwrap();
    let status = w.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(status.state, CheckpointState::Exported);
    let descriptor = w.checkpoint_descriptor(&a, &checkpoint.id).await.unwrap();
    assert_eq!(descriptor.package_state, RecoveryPackageState::CatalogOnly);
    descriptor.validate().unwrap();
    let artifact = directory.join(checkpoint.id.as_str());
    let catalog = tokio::fs::read(artifact.join("catalog.jsonl"))
        .await
        .unwrap();
    let inventory = tokio::fs::read(artifact.join("inventory.jsonl"))
        .await
        .unwrap();
    assert_eq!(
        descriptor.catalog_digest.as_str(),
        format!("{:x}", Sha256::digest(&catalog))
    );
    assert_eq!(
        descriptor.inventory_digest.as_str(),
        format!("{:x}", Sha256::digest(&inventory))
    );
    let text = String::from_utf8(catalog).unwrap();
    let mut lines = text.lines();
    let header: CatalogHeader = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(header.checkpoint_id, checkpoint.id);
    let mut current = Vec::new();
    for line in lines {
        let record: CatalogRecord = serde_json::from_str(line).unwrap();
        if record.table == "entries" && record.row["name"] == "file" {
            current.push(
                record.row["current_version_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
    }
    assert_eq!(current, vec![receipt.version_id.as_str()]);
    let mut cursor = None;
    let mut objects = Vec::new();
    loop {
        let page = w
            .checkpoint_inventory(
                &a,
                &checkpoint.id,
                &ListRequest {
                    limit: 1.try_into().unwrap(),
                    cursor,
                },
            )
            .await
            .unwrap();
        objects.extend(page.objects);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let from_file: Vec<CheckpointObject> = String::from_utf8(inventory)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(objects, from_file);
    assert_eq!(
        objects.iter().map(|o| o.bytes.get()).sum::<u64>(),
        status.pinned_bytes.get()
    );
    let exported = engine.with_checkpoint_directory(directory.clone());
    assert!(
        exported
            .checkpoint_artifact(&a, &checkpoint.id, "../catalog.jsonl")
            .await
            .is_err()
    );
    tokio::fs::remove_dir_all(directory).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn checkpoint_export_failure_retains_pins_and_releases_service_barrier() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/failed-export", 4000).await;
    let directory =
        std::env::temp_dir().join(format!("sct-checkpoint-failure-{}", uuid::Uuid::new_v4()));
    tokio::fs::write(&directory, b"not a directory")
        .await
        .unwrap();
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap()
    .with_checkpoint_directory(directory.clone());
    let upload = ready_bytes(&engine, &w, &a, &r.id, "file", b"bytes")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &upload).await.unwrap();
    engine.tick().await.unwrap();
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: "failed".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    for _ in 0..10 {
        let _ = engine.tick().await;
        if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Failed {
            break;
        }
    }
    let failed = w.checkpoint(&a, &checkpoint.id).await.unwrap();
    assert_eq!(failed.state, CheckpointState::Failed);
    assert!(failed.pinned_bytes.get() > 0);
    assert_eq!(failed.failure, Some(ErrorCode::DestinationUnavailable));
    let barriers: i64 = sqlx::query_scalar("SELECT count(*) FROM checkpoint_barrier")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(barriers, 0);
    assert!(w.ready().await);
    assert!(w.checkpoint_descriptor(&a, &checkpoint.id).await.is_err());
    tokio::fs::remove_file(directory).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn checkpoint_export_omits_other_checkpoints_pins() {
    use sct_core::checkpoint_export::CatalogRecord;
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/own-pins", 4000).await;
    let directory =
        std::env::temp_dir().join(format!("sct-checkpoint-pins-{}", uuid::Uuid::new_v4()));
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap()
    .with_checkpoint_directory(directory.clone());
    let upload = ready_bytes(&engine, &w, &a, &r.id, "quote\"d", b"bytes")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &upload).await.unwrap();
    engine.tick().await.unwrap();
    // The first checkpoint is released and the second stays exported. With no idle
    // tick between them, the pin rows of both are still in the catalog.
    let mut last = None;
    for key in ["first", "second", "third"] {
        let checkpoint = w
            .create_checkpoint(
                &a,
                &CreateCheckpointRequest {
                    idempotency_key: key.parse().unwrap(),
                },
            )
            .await
            .unwrap();
        for _ in 0..10 {
            engine.tick().await.unwrap();
            if w.checkpoint(&a, &checkpoint.id).await.unwrap().state == CheckpointState::Exported {
                break;
            }
        }
        let exported = w.checkpoint(&a, &checkpoint.id).await.unwrap();
        assert_eq!(exported.state, CheckpointState::Exported);
        if key == "first" {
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
        }
        last = Some(checkpoint.id);
    }
    let last = last.unwrap();
    let stored: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT checkpoint_id) FROM checkpoint_objects")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(stored, 3);
    let artifact = directory.join(last.as_str());
    let catalog = tokio::fs::read_to_string(artifact.join("catalog.jsonl"))
        .await
        .unwrap();
    let records: Vec<CatalogRecord> = catalog
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let pins: Vec<_> = records
        .iter()
        .filter(|record| record.table == "checkpoint_objects")
        .collect();
    let inventory = tokio::fs::read_to_string(artifact.join("inventory.jsonl"))
        .await
        .unwrap();
    assert!(!pins.is_empty());
    assert_eq!(pins.len(), inventory.lines().count());
    assert!(
        pins.iter()
            .all(|record| record.row["checkpoint_id"] == last.as_str())
    );
    // Rows are copied verbatim from PostgreSQL; escaping must survive.
    assert!(
        records
            .iter()
            .any(|record| record.table == "entries" && record.row["name"] == "quote\"d")
    );
    tokio::fs::remove_dir_all(directory).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn overlapping_checkpoints_do_not_keep_dropped_content_forever() {
    let (w, a, db) = setup().await;
    // keep_versions 1: each upload drops the previous version's content.
    let r = root(&w, &a, "/overlap", 4000).await;
    let directory =
        std::env::temp_dir().join(format!("sct-checkpoint-overlap-{}", uuid::Uuid::new_v4()));
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap()
    .with_checkpoint_directory(directory.clone());
    let mut previous: Option<CheckpointInspection> = None;
    let mut stored = Vec::new();
    for round in 0..8 {
        let bytes = format!("round {round}");
        let upload = ready_bytes(&engine, &w, &a, &r.id, "file", bytes.as_bytes())
            .await
            .unwrap();
        engine.commit_upload(&a, &r.id, &upload).await.unwrap();
        for _ in 0..5 {
            engine.tick().await.unwrap();
        }
        let checkpoint = w
            .create_checkpoint(
                &a,
                &CreateCheckpointRequest {
                    idempotency_key: format!("round-{round}").parse().unwrap(),
                },
            )
            .await
            .unwrap();
        for _ in 0..10 {
            engine.tick().await.unwrap();
        }
        let checkpoint = w.checkpoint(&a, &checkpoint.id).await.unwrap();
        assert_eq!(checkpoint.state, CheckpointState::Exported);
        // Everything the retained version needs is pinned: recovery demands it.
        let unpinned: i64 = sqlx::query_scalar("WITH RECURSIVE k(d) AS (SELECT manifest FROM file_versions WHERE NOT retired UNION SELECT e.child FROM content_edges e JOIN k ON e.parent=k.d) SELECT count(*) FROM k WHERE NOT EXISTS(SELECT 1 FROM object_copies c JOIN checkpoint_objects p ON p.generation=c.generation AND p.checkpoint_id=$1 WHERE c.digest=k.d AND c.state='available')")
            .bind(checkpoint.id.as_str())
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(unpinned, 0);
        // The older checkpoint goes only once the newer one exists.
        if let Some(previous) = previous.replace(checkpoint) {
            w.release_checkpoint(
                &a,
                &previous.id,
                &ReleaseCheckpointRequest {
                    expected_revision: previous.revision,
                    acknowledge_release: true,
                },
            )
            .await
            .unwrap();
        }
        stored.push(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM object_copies WHERE state='available'",
            )
            .fetch_one(&db)
            .await
            .unwrap(),
        );
    }
    // The current version's copies and those the last checkpoint still pins.
    assert!(stored.iter().all(|n| *n <= 2 * stored[0]), "{stored:?}");
    tokio::fs::remove_dir_all(directory).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn released_checkpoints_lose_their_pins_and_others_keep_theirs() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/prune", 4000).await;
    let directory =
        std::env::temp_dir().join(format!("sct-checkpoint-prune-{}", uuid::Uuid::new_v4()));
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap()
    .with_checkpoint_directory(directory.clone());
    let upload = ready_bytes(&engine, &w, &a, &r.id, "file", b"bytes")
        .await
        .unwrap();
    engine.commit_upload(&a, &r.id, &upload).await.unwrap();
    engine.tick().await.unwrap();
    let create = async |key: &str| {
        w.create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: key.parse().unwrap(),
            },
        )
        .await
        .unwrap()
    };
    let mut exported = Vec::new();
    for key in ["old", "kept"] {
        let checkpoint = create(key).await;
        for _ in 0..10 {
            engine.tick().await.unwrap();
        }
        let checkpoint = w.checkpoint(&a, &checkpoint.id).await.unwrap();
        assert_eq!(checkpoint.state, CheckpointState::Exported);
        exported.push(checkpoint);
    }
    let (old, kept) = (&exported[0], &exported[1]);
    let pins = pinned_generations(&db, &kept.id).await;
    assert!(!pins.is_empty());
    assert_eq!(pinned_generations(&db, &old.id).await, pins);
    let released = w
        .release_checkpoint(
            &a,
            &old.id,
            &ReleaseCheckpointRequest {
                expected_revision: old.revision.clone(),
                acknowledge_release: true,
            },
        )
        .await
        .unwrap();
    let page = ListRequest {
        limit: 10.try_into().unwrap(),
        cursor: None,
    };
    assert_eq!(
        w.checkpoint_inventory(&a, &old.id, &page)
            .await
            .unwrap_err()
            .0,
        ErrorCode::RevisionConflict
    );
    // Nothing is pruned while another checkpoint is being captured.
    let next = create("next").await;
    engine.tick().await.unwrap();
    assert_eq!(
        w.checkpoint(&a, &next.id).await.unwrap().state,
        CheckpointState::Fencing
    );
    assert_eq!(pinned_generations(&db, &old.id).await, pins);
    for _ in 0..10 {
        engine.tick().await.unwrap();
    }
    assert!(pinned_generations(&db, &old.id).await.is_empty());
    assert_eq!(pinned_generations(&db, &kept.id).await, pins);
    assert_eq!(pinned_generations(&db, &next.id).await, pins);
    // The record stays, and the content is still there for the others.
    assert_eq!(w.checkpoint(&a, &old.id).await.unwrap(), released);
    assert_eq!(copies_in(&db, &pins, "deleted").await, 0);
    tokio::fs::remove_dir_all(directory).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn checkpoint_captures_every_root_in_one_tick() {
    let (w, a, db) = setup().await;
    let engine = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        3600,
    )
    .unwrap();
    for path in ["/one", "/two", "/three"] {
        let r = root(&w, &a, path, 1000).await;
        let upload = ready_bytes(&engine, &w, &a, &r.id, "file", b"bytes")
            .await
            .unwrap();
        engine.commit_upload(&a, &r.id, &upload).await.unwrap();
        engine.tick().await.unwrap();
    }
    let checkpoint = w
        .create_checkpoint(
            &a,
            &CreateCheckpointRequest {
                idempotency_key: "all-roots".parse().unwrap(),
            },
        )
        .await
        .unwrap();
    engine.tick().await.unwrap(); // Drains, then starts the capture.
    assert_eq!(
        w.checkpoint(&a, &checkpoint.id).await.unwrap().state,
        CheckpointState::Fencing
    );
    engine.tick().await.unwrap();
    assert_eq!(
        w.checkpoint(&a, &checkpoint.id).await.unwrap().state,
        CheckpointState::Exporting
    );
    let roots: i64 = sqlx::query_scalar("SELECT count(DISTINCT c.root_id) FROM checkpoint_objects p JOIN object_copies c ON c.generation=p.generation WHERE p.checkpoint_id=$1")
        .bind(checkpoint.id.as_str())
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(roots, 3);
}
