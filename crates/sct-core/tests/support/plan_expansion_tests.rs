use super::*;
use sct_core::{
    payload::{MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq)]
enum Flaw {
    None,
    EdgeLength,
    MissingBody,
}

/// Stores a 1105-object plan, more than one admission call expands:
/// file -> tree -> {low: 1000 chunks, high: 99 chunks + deep page}, deep page -> 1 chunk.
/// The deep page's digest sorts after the chunks it sits among, so it is
/// expanded in a later call than the one that adds it to the plan.
async fn store_plan(db: &PgPool, root: &str, salt: &str, flaw: Flaw) -> String {
    let id = |name: String| digest(format!("{salt}-{name}").as_bytes());
    let tree = id("tree".into());
    let low = id("low".into());
    let high = id("high".into());
    let deep = format!("ff{}", &id("deep".into())[2..]);
    let deep_chunk = id("deep-chunk".into());
    let mut objects = vec![
        (tree.clone(), "page", 1100i64, 1i32, Some(b"tree".to_vec())),
        (low.clone(), "page", 1000, 0, Some(b"low".to_vec())),
        (high.clone(), "page", 100, 0, Some(b"high".to_vec())),
        (
            deep.clone(),
            "page",
            1,
            0,
            (flaw != Flaw::MissingBody).then(|| b"deep".to_vec()),
        ),
        (deep_chunk.clone(), "chunk", 1, 0, None),
    ];
    let mut edges: Vec<(String, i32, String, i64, i64)> = vec![
        (tree.clone(), 0, low.clone(), 1000, 1000),
        (tree.clone(), 1, high.clone(), 100, 100),
        (high.clone(), 99, deep.clone(), 1, 1),
        (
            deep.clone(),
            0,
            deep_chunk,
            if flaw == Flaw::EdgeLength { 2 } else { 1 },
            1,
        ),
    ];
    for i in 0..1099i32 {
        let chunk = id(format!("chunk-{i}"));
        objects.push((chunk.clone(), "chunk", 1, 0, None));
        let (parent, ordinal) = if i < 1000 {
            (&low, i)
        } else {
            (&high, i - 1000)
        };
        edges.push((parent.clone(), ordinal, chunk, 1, 1));
    }
    let mut tx = db.begin().await.unwrap();
    for (digest, kind, length, height, body) in objects {
        let height = (kind != "chunk").then_some(height);
        sqlx::query("INSERT INTO content_objects(root_id,digest,kind,length,height,body) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(root).bind(digest).bind(kind).bind(length).bind(height).bind(body)
            .execute(&mut *tx).await.unwrap();
    }
    for (parent, ordinal, child, length, count) in edges {
        sqlx::query("INSERT INTO content_edges(root_id,parent,ordinal,child,logical_length,chunk_count) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(root).bind(parent).bind(ordinal).bind(child).bind(length).bind(count)
            .execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    tree
}

async fn create(
    engine: &TransferEngine,
    writer: &Writer,
    actor: &Actor,
    root: &RootId,
    name: &str,
    tree: &str,
) -> UploadId {
    let parent = writer
        .resolve_path(actor, root, &"/".parse().unwrap())
        .await
        .unwrap();
    let policy = writer
        .effective_policy(
            actor,
            &PolicyScope::Root {
                root_id: root.clone(),
            },
        )
        .await
        .unwrap();
    let request = CreateUploadRequest {
        idempotency_key: name.parse().unwrap(),
        target: FileTarget::Create {
            parent_id: parent.id,
            expected_parent_revision: parent.revision,
            name: name.parse().unwrap(),
        },
        expected_policy_revision: policy.revision,
        manifest: FileManifest {
            format: 1,
            profile: CHUNK_PROFILE.into(),
            length: 1100.try_into().unwrap(),
            chunks: 1100.try_into().unwrap(),
            height: 1,
            tree: Some(tree.parse().unwrap()),
        },
    };
    engine
        .create_upload(actor, root, &request)
        .await
        .unwrap()
        .upload
        .id
}

async fn expanded(db: &PgPool, upload: &UploadId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(*) FILTER(WHERE expanded),count(*) FROM session_objects WHERE session_id=$1",
    )
    .bind(upload.as_str())
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn plan_expansion_resumes_across_calls_and_rejects_deep_flaws() {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, "/plan-expansion", 4000).await;
    // The plan's 1100 chunk bytes and manifest bodies exceed the default
    // 1000-byte staging allocation.
    sqlx::query("UPDATE allocations SET capacity=5000 WHERE root_id IS NULL")
        .execute(&db)
        .await
        .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let e = TransferEngine::new(
        w.clone(),
        BTreeMap::from([("one".into(), memory as Arc<dyn ObjectStore>)]),
        1,
        86400,
    )
    .unwrap();
    let mut trees = vec![];
    for (salt, flaw) in [
        ("edge", Flaw::EdgeLength),
        ("body", Flaw::MissingBody),
        ("valid", Flaw::None),
    ] {
        trees.push((salt, flaw, store_plan(&db, r.id.as_str(), salt, flaw).await));
    }
    // Each upload begins after the slow graph setup, so its lease cannot lapse
    // while the graph is being inserted.
    for (salt, flaw, tree) in trees {
        let upload = create(&e, &w, &a, &r.id, salt, &tree).await;
        // The first call expands a bounded part of the 1105-object plan and
        // commits it; the flaws lie beyond it.
        let first = e.admit_upload(&a, &r.id, &upload).await.unwrap();
        assert_eq!(first.admission, AdmissionState::Pending, "{salt}");
        let (done, total) = expanded(&db, &upload).await;
        assert!(
            done > 0 && done <= 1024 && done < total,
            "{salt}: {done} of {total}"
        );
        let mut calls = 1;
        let outcome = loop {
            calls += 1;
            assert!(calls <= 10, "{salt}");
            match e.admit_upload(&a, &r.id, &upload).await {
                Ok(s) if s.admission == AdmissionState::Admitted => break Ok(()),
                Ok(_) => {}
                Err(error) => break Err(error.0),
            }
        };
        if flaw == Flaw::None {
            assert_eq!(outcome, Ok(()));
            assert_eq!(expanded(&db, &upload).await, (1105, 1105));
        } else {
            assert_eq!(outcome, Err(ErrorCode::InvalidManifest), "{salt}");
            assert_eq!(
                e.upload_status(&a, &r.id, &upload).await.unwrap().admission,
                AdmissionState::Rejected
            );
            // Release the root for the next upload.
            e.abort_upload(&a, &r.id, &upload).await.unwrap();
        }
    }
}
