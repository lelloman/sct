//! Proven subtrees (docs/proven-subtrees.md): a committed subtree is reused by
//! later plans without being expanded again, until something invalidates it.
use super::*;
use sct_core::{
    payload::{MemoryStore, ObjectKey, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::{BTreeMap, BTreeSet};

/// One file of leaf pages, one per group of chunks; several leaves sit under
/// one branch page.
struct File {
    manifest: FileManifest,
    pages: Vec<(String, Vec<u8>)>,
    chunks: BTreeMap<String, Vec<u8>>,
    bytes: Vec<u8>,
}
fn leaf(group: &[&[u8]]) -> (String, Vec<u8>) {
    let body = canonical(&ManifestPage::Chunks {
        format: 1,
        chunks: group
            .iter()
            .map(|c| ChunkReference {
                digest: digest(c).parse().unwrap(),
                length: (c.len() as u64).try_into().unwrap(),
            })
            .collect(),
    })
    .unwrap();
    (digest(&body), body)
}
fn file(groups: &[&[&[u8]]]) -> File {
    let mut pages: Vec<(String, Vec<u8>)> = groups.iter().map(|g| leaf(g)).collect();
    let length: u64 = groups
        .iter()
        .flat_map(|g| g.iter())
        .map(|c| c.len() as u64)
        .sum();
    let count: u64 = groups.iter().map(|g| g.len() as u64).sum();
    let (tree, height) = if groups.len() == 1 {
        (pages[0].0.clone(), 0)
    } else {
        let body = canonical(&ManifestPage::Branch {
            format: 1,
            height: 1,
            pages: groups
                .iter()
                .zip(&pages)
                .map(|(g, (page, _))| PageReference {
                    digest: page.parse().unwrap(),
                    length: (g.iter().map(|c| c.len() as u64).sum::<u64>())
                        .try_into()
                        .unwrap(),
                    chunks: (g.len() as u64).try_into().unwrap(),
                })
                .collect(),
        })
        .unwrap();
        let branch = digest(&body);
        pages.push((branch.clone(), body));
        (branch, 1)
    };
    File {
        manifest: FileManifest {
            format: 1,
            profile: CHUNK_PROFILE.into(),
            length: length.try_into().unwrap(),
            chunks: count.try_into().unwrap(),
            height,
            tree: Some(tree.parse().unwrap()),
        },
        pages,
        chunks: groups
            .iter()
            .flat_map(|g| g.iter())
            .map(|c| (digest(c), c.to_vec()))
            .collect(),
        bytes: groups
            .iter()
            .flat_map(|g| g.iter())
            .flat_map(|c| c.to_vec())
            .collect(),
    }
}
fn manifest_digest(f: &File) -> String {
    digest(&canonical(&f.manifest).unwrap())
}

struct Fixture {
    w: Writer,
    a: Actor,
    db: PgPool,
    e: TransferEngine,
    memory: Arc<MemoryStore>,
    r: RootId,
}
async fn fixture(mount: &str) -> Fixture {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, mount, 4000).await.id;
    // Manifest bodies count against staging; the default 1000 bytes is tight.
    sqlx::query("UPDATE allocations SET capacity=5000 WHERE root_id IS NULL")
        .execute(&db)
        .await
        .unwrap();
    let memory = Arc::new(MemoryStore::default());
    let e = TransferEngine::new(
        w.clone(),
        BTreeMap::from([("one".into(), memory.clone() as Arc<dyn ObjectStore>)]),
        2,
        86400,
    )
    .unwrap();
    Fixture {
        w,
        a,
        db,
        e,
        memory,
        r,
    }
}

/// Plan, admit, upload the missing chunks and seal; the caller commits.
/// Returns the upload and the chunks the server asked for.
async fn sealed(x: &Fixture, name: &str, f: &File) -> (UploadId, BTreeSet<String>) {
    let parent =
        x.w.resolve_path(&x.a, &x.r, &"/".parse().unwrap())
            .await
            .unwrap();
    let (target, scope) = match x
        .w
        .resolve_path(&x.a, &x.r, &format!("/{name}").parse().unwrap())
        .await
    {
        Ok(e) => (
            FileTarget::Replace {
                entry_id: e.id.clone(),
                expected_revision: e.revision,
            },
            e.id,
        ),
        Err(_) => (
            FileTarget::Create {
                parent_id: parent.id.clone(),
                expected_parent_revision: parent.revision,
                name: name.parse().unwrap(),
            },
            parent.id,
        ),
    };
    let policy =
        x.w.effective_policy(
            &x.a,
            &PolicyScope::Entry {
                root_id: x.r.clone(),
                entry_id: scope,
            },
        )
        .await
        .unwrap();
    let request = CreateUploadRequest {
        idempotency_key: uuid::Uuid::new_v4().simple().to_string().parse().unwrap(),
        target,
        expected_policy_revision: policy.revision,
        manifest: f.manifest.clone(),
    };
    let upload =
        x.e.create_upload(&x.a, &x.r, &request)
            .await
            .unwrap()
            .upload
            .id;
    for (page, body) in &f.pages {
        x.e.upload_page(&x.a, &x.r, &upload, &page.parse().unwrap(), body)
            .await
            .unwrap();
    }
    let mut admitted = false;
    for _ in 0..50 {
        if x.e
            .admit_upload(&x.a, &x.r, &upload)
            .await
            .unwrap()
            .admission
            == AdmissionState::Admitted
        {
            admitted = true;
            break;
        }
    }
    assert!(admitted);
    let missing: BTreeSet<String> =
        x.e.missing_chunks(&x.a, &x.r, &upload, None)
            .await
            .unwrap()
            .chunks
            .into_iter()
            .map(|c| c.digest.as_str().to_owned())
            .collect();
    for chunk in &missing {
        x.e.upload_chunk(
            &x.a,
            &x.r,
            &upload,
            &chunk.parse().unwrap(),
            f.chunks[chunk].clone(),
        )
        .await
        .unwrap();
    }
    for _ in 0..30 {
        if x.e
            .seal_upload(&x.a, &x.r, &upload)
            .await
            .unwrap()
            .upload
            .state
            == SessionState::Ready
        {
            return (upload, missing);
        }
    }
    panic!("seal did not finish");
}

/// Commit, let the operation's cleanup (and so its sweep) finish, and check
/// the version reads back and every object below it has its copy.
async fn commit(x: &Fixture, upload: &UploadId, f: &File) -> VersionId {
    let receipt = x.e.commit_upload(&x.a, &x.r, upload).await.unwrap();
    for _ in 0..50 {
        x.e.tick().await.unwrap();
        let busy: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM operations WHERE root_id=$1 AND state IN ('active','recovering','cleaning_up'))")
            .bind(x.r.as_str()).fetch_one(&x.db).await.unwrap();
        if !busy {
            break;
        }
    }
    let uncopied: i64 = sqlx::query_scalar("WITH RECURSIVE g(digest) AS (SELECT $2::text UNION SELECT e.child FROM g JOIN content_edges e ON e.root_id=$1 AND e.parent=g.digest) SELECT count(*) FROM g WHERE NOT EXISTS(SELECT 1 FROM object_copies c WHERE c.root_id=$1 AND c.digest=g.digest AND c.state='available')")
        .bind(x.r.as_str()).bind(manifest_digest(f)).fetch_one(&x.db).await.unwrap();
    assert_eq!(uncopied, 0, "every object of the version has its copy");
    let mut read =
        x.e.download(&x.a, &x.r, &receipt.version_id, None)
            .await
            .unwrap();
    let mut bytes = Vec::new();
    while let Some(part) = read.next().await.unwrap() {
        bytes.extend(part);
    }
    assert_eq!(bytes, f.bytes);
    receipt.version_id
}

/// (plan objects, of which reused as proven)
async fn plan(x: &Fixture, upload: &UploadId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(*),count(*) FILTER(WHERE proven) FROM session_objects WHERE session_id=$1",
    )
    .bind(upload.as_str())
    .fetch_one(&x.db)
    .await
    .unwrap()
}
async fn proven(x: &Fixture, digest: &str) -> bool {
    sqlx::query_scalar(
        "SELECT proven_at IS NOT NULL FROM content_objects WHERE root_id=$1 AND digest=$2",
    )
    .bind(x.r.as_str())
    .bind(digest)
    .fetch_one(&x.db)
    .await
    .unwrap()
}

const A: &[&[u8]] = &[b"a1", b"a2", b"a3"];
const B: &[&[u8]] = &[b"b1", b"b2", b"b3"];
const C: &[&[u8]] = &[b"c1", b"c2"];
const D: &[&[u8]] = &[b"d1"];

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn later_versions_reuse_proven_subtrees_instead_of_expanding_them() {
    let x = fixture("/proven-reuse").await;
    let v1 = file(&[A, B]);
    let (upload, missing) = sealed(&x, "file", &v1).await;
    // file, branch, two leaves, six chunks: nothing is proven yet.
    assert_eq!(plan(&x, &upload).await, (10, 0));
    assert_eq!(missing.len(), 6);
    commit(&x, &upload, &v1).await;
    let all: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM content_objects WHERE root_id=$1 AND proven_at IS NOT NULL",
    )
    .bind(x.r.as_str())
    .fetch_one(&x.db)
    .await
    .unwrap();
    assert_eq!(all, 10);
    // Fully expanded, the next version would be 13 objects. Its two unchanged
    // leaves are reused: their six chunks never join the plan.
    let v2 = file(&[A, B, C]);
    let (upload, missing) = sealed(&x, "file", &v2).await;
    assert_eq!(plan(&x, &upload).await, (7, 2));
    assert_eq!(missing, [b"c1", b"c2"].iter().map(|c| digest(*c)).collect());
    commit(&x, &upload, &v2).await;
    // An identical version reuses its whole graph.
    let (upload, missing) = sealed(&x, "file", &v2).await;
    assert_eq!(plan(&x, &upload).await, (1, 1));
    assert!(missing.is_empty());
    commit(&x, &upload, &v2).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn swept_copies_unprove_their_subtrees_before_they_are_referenced_again() {
    let x = fixture("/proven-sweep").await;
    let v1 = file(&[A, B]);
    let (upload, _) = sealed(&x, "file", &v1).await;
    commit(&x, &upload, &v1).await;
    let (leaf_a, leaf_b) = (leaf(A).0, leaf(B).0);
    // Keep one version: committing a file of leaf B alone retires the first
    // version, and the sweep deletes its file, branch, leaf A and A's chunks.
    let v2 = file(&[B]);
    let (upload, _) = sealed(&x, "file", &v2).await;
    commit(&x, &upload, &v2).await;
    let deleted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM object_copies WHERE root_id=$1 AND digest=$2 AND state='available'",
    )
    .bind(x.r.as_str())
    .bind(digest(b"a1"))
    .fetch_one(&x.db)
    .await
    .unwrap();
    assert_eq!(deleted, 0);
    assert!(!proven(&x, &manifest_digest(&v1)).await);
    assert!(!proven(&x, &leaf_a).await);
    assert!(!proven(&x, &digest(b"a1")).await);
    assert!(proven(&x, &leaf_b).await);
    // The first version's manifest comes back. Had it stayed proven, the plan
    // would hold it alone and A's chunks would never be asked for.
    let (upload, missing) = sealed(&x, "file", &v1).await;
    assert_eq!(missing, A.iter().map(|c| digest(c)).collect());
    assert_eq!(plan(&x, &upload).await, (7, 1));
    commit(&x, &upload, &v1).await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn integrity_findings_unprove_subtrees_and_flagged_plans_prove_nothing() {
    let x = fixture("/proven-scrub").await;
    let v1 = file(&[A, B]);
    let (upload, _) = sealed(&x, "file", &v1).await;
    commit(&x, &upload, &v1).await;
    let generation: String = sqlx::query_scalar(
        "SELECT generation FROM object_copies WHERE root_id=$1 AND digest=$2 AND state='available'",
    )
    .bind(x.r.as_str())
    .bind(digest(b"a1"))
    .fetch_one(&x.db)
    .await
    .unwrap();
    x.memory
        .delete(&ObjectKey {
            root: x.r.clone(),
            digest: digest(b"a1").parse().unwrap(),
            generation: generation.parse().unwrap(),
        })
        .await
        .unwrap();
    let job =
        x.w.start_maintenance(
            &x.a,
            &StartMaintenanceRequest {
                idempotency_key: "scan".parse().unwrap(),
                kind: MaintenanceKind::IntegrityScan,
                root_id: x.r.clone(),
                percent: None,
            },
        )
        .await
        .unwrap();
    for _ in 0..100 {
        x.e.tick().await.unwrap();
        if x.w.maintenance_job(&x.a, &job.id).await.unwrap().state == MaintenanceState::Completed {
            break;
        }
    }
    // The damaged chunk and everything above it lose their proof; the
    // untouched leaf keeps its own.
    let branch = v1.manifest.tree.as_ref().unwrap().as_str().to_owned();
    for unproven in [digest(b"a1"), leaf(A).0, branch, manifest_digest(&v1)] {
        assert!(!proven(&x, &unproven).await, "{unproven}");
    }
    assert!(proven(&x, &leaf(B).0).await);
    assert!(proven(&x, &digest(b"b1")).await);
    // The next version expands the damaged leaf again instead of reusing it;
    // only leaf B and A's two healthy chunks are reused.
    let v2 = file(&[A, B, C]);
    let (upload, _) = sealed(&x, "file", &v2).await;
    assert_eq!(plan(&x, &upload).await, (10, 3));
    let reused: bool =
        sqlx::query_scalar("SELECT proven FROM session_objects WHERE session_id=$1 AND digest=$2")
            .bind(upload.as_str())
            .bind(digest(b"a1"))
            .fetch_one(&x.db)
            .await
            .unwrap();
    assert!(!reused);
    // The flagged copy still reads as available, so this commit proves
    // nothing new: the next version checks it again.
    x.e.commit_upload(&x.a, &x.r, &upload).await.unwrap();
    assert!(!proven(&x, &manifest_digest(&v2)).await);
    assert!(!proven(&x, &leaf(C).0).await);
    assert!(!proven(&x, &leaf(A).0).await);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn proofs_expire_and_new_proofs_inherit_the_oldest_reused_one() {
    let x = fixture("/proven-age").await;
    let v1 = file(&[A, B]);
    let (upload, _) = sealed(&x, "file", &v1).await;
    commit(&x, &upload, &v1).await;
    // Past the age limit nothing is reused: the next version expands fully.
    sqlx::query(
        "UPDATE content_objects SET proven_at=proven_at-interval '31 days' WHERE root_id=$1",
    )
    .bind(x.r.as_str())
    .execute(&x.db)
    .await
    .unwrap();
    let v2 = file(&[A, B, C]);
    let (upload, _) = sealed(&x, "file", &v2).await;
    assert_eq!(plan(&x, &upload).await, (13, 0));
    commit(&x, &upload, &v2).await;
    let fresh: i64 = sqlx::query_scalar("SELECT count(*) FROM content_objects WHERE root_id=$1 AND proven_at>clock_timestamp()-interval '1 hour'")
        .bind(x.r.as_str()).fetch_one(&x.db).await.unwrap();
    assert_eq!(fresh, 13);
    // Leaf A was last verified 20 days ago (its ancestors no later). A
    // version that reuses it is proven as of then, not now, so A's subtree is
    // checked again within the limit even while later versions reuse it.
    let aged = [
        manifest_digest(&v2),
        v2.manifest.tree.as_ref().unwrap().as_str().to_owned(),
        leaf(A).0,
        digest(b"a1"),
        digest(b"a2"),
        digest(b"a3"),
    ];
    sqlx::query("UPDATE content_objects SET proven_at=proven_at-interval '20 days' WHERE root_id=$1 AND digest=ANY($2)")
        .bind(x.r.as_str())
        .bind(&aged[..])
        .execute(&x.db)
        .await
        .unwrap();
    let v3 = file(&[A, B, D]);
    let (upload, _) = sealed(&x, "file", &v3).await;
    assert_eq!(plan(&x, &upload).await, (6, 2));
    commit(&x, &upload, &v3).await;
    let old: bool = sqlx::query_scalar("SELECT proven_at<clock_timestamp()-interval '19 days' FROM content_objects WHERE root_id=$1 AND digest=$2")
        .bind(x.r.as_str()).bind(manifest_digest(&v3)).fetch_one(&x.db).await.unwrap();
    assert!(old);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL"]
async fn commit_refuses_a_plan_whose_reused_proof_was_lost() {
    let x = fixture("/proven-lost").await;
    let v1 = file(&[A, B]);
    let (upload, _) = sealed(&x, "file", &v1).await;
    commit(&x, &upload, &v1).await;
    let v2 = file(&[A, B, C]);
    let (upload, _) = sealed(&x, "file", &v2).await;
    assert_eq!(plan(&x, &upload).await, (7, 2));
    // Nothing can do this while the upload owns the root; the commit must
    // still not publish a subtree whose proof is gone.
    sqlx::query("UPDATE content_objects SET proven_at=NULL WHERE root_id=$1 AND digest=$2")
        .bind(x.r.as_str())
        .bind(leaf(A).0)
        .execute(&x.db)
        .await
        .unwrap();
    assert_eq!(
        x.e.commit_upload(&x.a, &x.r, &upload).await.unwrap_err().0,
        ErrorCode::IntegrityFailure
    );
}
