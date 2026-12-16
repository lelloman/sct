//! Incremental tree drafts: a patch loads and rebuilds only the directories
//! on the paths its edits touch, and builds the same tree a full rebuild does.
use super::*;
use super::{
    tree_build_tests::admitted,
    tree_draft_tests::{draft_request, import_base, mutation},
    tree_publication_tests::seal,
};
use sct_core::{
    payload::{MemoryStore, ObjectStore},
    transfer_io::TransferEngine,
};
use std::collections::BTreeMap;

const BYTES: [u8; 100] = [9; 100];

fn chunk_page() -> (ManifestId, Vec<u8>) {
    let page = canonical(&ManifestPage::Chunks {
        format: 1,
        chunks: vec![ChunkReference {
            digest: digest(&BYTES).parse().unwrap(),
            length: (BYTES.len() as u64).try_into().unwrap(),
        }],
    })
    .unwrap();
    (digest(&page).parse().unwrap(), page)
}

fn file_manifest() -> FileManifest {
    FileManifest {
        format: 1,
        profile: CHUNK_PROFILE.into(),
        length: (BYTES.len() as u64).try_into().unwrap(),
        chunks: 1.try_into().unwrap(),
        height: 0,
        tree: Some(chunk_page().0),
    }
}

/// The expected tree: entry id -> (parent id, name, is directory).
type Model = BTreeMap<String, (String, String, bool)>;

struct Fixture {
    w: Writer,
    a: Actor,
    db: PgPool,
    e: TransferEngine,
    r: RootId,
    d: EntryId,
}

async fn fixture(mount: &str) -> Fixture {
    let (w, a, db) = setup().await;
    let r = root(&w, &a, mount, 4000).await;
    sqlx::query("UPDATE pools SET capacity=4000000")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE allocations SET capacity=2000000")
        .execute(&db)
        .await
        .unwrap();
    let parent = w
        .resolve_path(&a, &r.id, &"/".parse().unwrap())
        .await
        .unwrap();
    let d = mkdir(
        &w,
        &a,
        &r.id,
        &parent.id,
        "atomic",
        VersioningMode::AtomicDirectory,
    )
    .await;
    let e = TransferEngine::new(
        w.clone(),
        BTreeMap::from([(
            "one".into(),
            Arc::new(MemoryStore::default()) as Arc<dyn ObjectStore>,
        )]),
        2,
        60,
    )
    .unwrap();
    Fixture {
        w,
        a,
        db,
        e,
        r: r.id,
        d: d.id,
    }
}

impl Fixture {
    async fn draft(&self, mode: DraftMode) -> UploadId {
        // This test outlives one 30-second writer lease.
        self.w.renew().await.unwrap();
        let request = draft_request(&self.w, &self.a, &self.r, &self.d, mode).await;
        // The previous draft's operation may still be finishing its cleanup.
        let mut attempts = 0;
        let draft = loop {
            match self.e.create_tree_draft(&self.a, &self.r, &request).await {
                Err(e) if e.0 == ErrorCode::RootBusy && attempts < 20 => {
                    attempts += 1;
                    self.e.tick().await.unwrap();
                }
                result => break result.unwrap(),
            }
        };
        import_base(&self.e, &self.a, &self.r, &draft.id).await;
        let (id, page) = chunk_page();
        self.e
            .tree_draft_page(&self.a, &self.r, &draft.id, &id, &page)
            .await
            .unwrap();
        draft.id
    }
    async fn ids(&self, draft: &UploadId, count: u64) -> Vec<EntryId> {
        self.e
            .allocate_draft_identities(
                &self.a,
                &self.r,
                draft,
                &AllocateDraftIdentitiesRequest {
                    idempotency_key: uuid::Uuid::new_v4().simple().to_string().parse().unwrap(),
                    count: count.try_into().unwrap(),
                },
            )
            .await
            .unwrap()
            .entry_ids
    }
    async fn edit(&self, draft: &UploadId, edits: Vec<DraftMutation>) -> Result<(), ErrorCode> {
        self.e
            .mutate_tree_draft(&self.a, &self.r, draft, &mutation(edits))
            .await
            .map(|_| ())
            .map_err(|e| e.0)
    }
    /// Freezes and builds the draft, returning its tree's manifest.
    async fn build(&self, draft: &UploadId) -> Result<String, ErrorCode> {
        // This test outlives one 30-second writer lease.
        self.w.renew().await.unwrap();
        let mut status = self
            .e
            .freeze_tree_draft(&self.a, &self.r, draft)
            .await
            .map_err(|e| e.0)?;
        while status.phase == TreeDraftPhase::Building {
            status = self
                .e
                .advance_tree_draft(&self.a, &self.r, draft)
                .await
                .map_err(|e| e.0)?;
        }
        Ok(
            sqlx::query_scalar("SELECT manifest FROM tree_drafts WHERE id=$1")
                .bind(draft.as_str())
                .fetch_one(&self.db)
                .await
                .unwrap(),
        )
    }
    async fn commit(&self, draft: &UploadId) -> CommitReceipt {
        // This test outlives one 30-second writer lease.
        self.w.renew().await.unwrap();
        self.build(draft).await.unwrap();
        assert_eq!(
            admitted(&self.e, &self.a, &self.r, draft).await.admission,
            AdmissionState::Admitted
        );
        // Accepted as a no-op once the chunk has its copies.
        self.e
            .upload_chunk(
                &self.a,
                &self.r,
                draft,
                &digest(&BYTES).parse().unwrap(),
                BYTES.to_vec(),
            )
            .await
            .unwrap();
        seal(&self.e, &self.a, &self.r, draft).await;
        self.e.commit_upload(&self.a, &self.r, draft).await.unwrap()
    }
    async fn lazy(&self, draft: &UploadId) -> bool {
        sqlx::query_scalar("SELECT lazy FROM tree_drafts WHERE id=$1")
            .bind(draft.as_str())
            .fetch_one(&self.db)
            .await
            .unwrap()
    }
    /// Rows the draft materialized, and directories it rebuilt.
    async fn loaded(&self, draft: &UploadId) -> (i64, i64) {
        let rows = sqlx::query_scalar("SELECT count(*) FROM draft_entries WHERE draft_id=$1")
            .bind(draft.as_str())
            .fetch_one(&self.db)
            .await
            .unwrap();
        let rebuilt = sqlx::query_scalar("SELECT count(*) FROM draft_entries WHERE draft_id=$1 AND kind='directory' AND expanded AND NOT removed")
            .bind(draft.as_str()).fetch_one(&self.db).await.unwrap();
        (rows, rebuilt)
    }
    /// Builds `model` from scratch in an eager complete replacement over the
    /// current version, checks the index against that full walk of the
    /// version, and returns the rebuilt tree's manifest.
    async fn rebuild(&self, model: &Model) -> String {
        let draft = self.draft(DraftMode::CompleteReplacement).await;
        assert!(!self.lazy(&draft).await);
        let walked: Vec<(String, String)> = sqlx::query_as("SELECT id,parent_id FROM draft_entries WHERE draft_id=$1 AND parent_id IS NOT NULL ORDER BY id")
            .bind(draft.as_str()).fetch_all(&self.db).await.unwrap();
        let indexed: Vec<(String, String)> = sqlx::query_as(
            "SELECT entry_id,parent_id FROM tree_index WHERE directory_id=$1 ORDER BY entry_id",
        )
        .bind(self.d.as_str())
        .fetch_all(&self.db)
        .await
        .unwrap();
        assert_eq!(walked, indexed, "index matches the committed version");
        let edits: Vec<DraftMutation> = model
            .iter()
            .map(|(id, (parent, name, directory))| DraftMutation::Upsert {
                identity: DraftEntryIdentity::Existing {
                    entry_id: id.parse().unwrap(),
                },
                parent_id: parent.parse().unwrap(),
                name: name.parse().unwrap(),
                entry_kind: if *directory {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                file: (!directory).then(file_manifest),
            })
            .collect();
        for page in edits.chunks(1000) {
            self.edit(&draft, page.to_vec()).await.unwrap();
        }
        let manifest = self.build(&draft).await.unwrap();
        self.e
            .abort_tree_draft(&self.a, &self.r, &draft)
            .await
            .unwrap();
        manifest
    }
}

fn upsert(id: &str, parent: &str, name: &str, directory: bool, new: bool) -> DraftMutation {
    let entry_id: EntryId = id.parse().unwrap();
    DraftMutation::Upsert {
        identity: if new {
            DraftEntryIdentity::New { entry_id }
        } else {
            DraftEntryIdentity::Existing { entry_id }
        },
        parent_id: parent.parse().unwrap(),
        name: name.parse().unwrap(),
        entry_kind: if directory {
            EntryKind::Directory
        } else {
            EntryKind::File
        },
        file: (!directory).then(file_manifest),
    }
}

/// Adds `name` under `parent` with a fresh identity, in the draft and model.
fn add(
    model: &mut Model,
    edits: &mut Vec<DraftMutation>,
    ids: &mut impl Iterator<Item = EntryId>,
    parent: &str,
    name: &str,
    directory: bool,
) -> String {
    let id = ids.next().unwrap().as_str().to_owned();
    edits.push(upsert(&id, parent, name, directory, true));
    model.insert(id.clone(), (parent.into(), name.into(), directory));
    id
}

fn find(model: &Model, parent: &str, name: &str) -> String {
    model
        .iter()
        .find(|(_, (p, n, _))| p == parent && n == name)
        .unwrap()
        .0
        .clone()
}

fn remove(model: &mut Model, id: &str) {
    let children: Vec<String> = model
        .iter()
        .filter(|(_, (p, _, _))| p == id)
        .map(|(c, _)| c.clone())
        .collect();
    for child in children {
        remove(model, &child);
    }
    model.remove(id);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn patches_rebuild_only_the_paths_their_edits_touch() {
    let x = fixture("/tree-reuse").await;
    let d = x.d.as_str().to_owned();
    // 24 top directories of 4 subdirectories with one file each, and a deep
    // chain below d00/s0: 122 directories and 97 files.
    let mut model = Model::new();
    let draft = x.draft(DraftMode::CompleteReplacement).await;
    let mut ids = x.ids(&draft, 300).await.into_iter();
    let mut edits = Vec::new();
    for i in 0..24 {
        let top = add(
            &mut model,
            &mut edits,
            &mut ids,
            &d,
            &format!("d{i:02}"),
            true,
        );
        for j in 0..4 {
            let sub = add(
                &mut model,
                &mut edits,
                &mut ids,
                &top,
                &format!("s{j}"),
                true,
            );
            add(&mut model, &mut edits, &mut ids, &sub, "f", false);
        }
    }
    let s0 = find(&model, &find(&model, &d, "d00"), "s0");
    let deep = add(&mut model, &mut edits, &mut ids, &s0, "deep", true);
    let deeper = add(&mut model, &mut edits, &mut ids, &deep, "deeper", true);
    add(&mut model, &mut edits, &mut ids, &deeper, "f", false);
    x.edit(&draft, edits).await.unwrap();
    x.commit(&draft).await;
    let total = model.len() as i64 + 1;

    // A patch over an indexed base starts editing at once and loads nothing.
    let draft = x.draft(DraftMode::Patch).await;
    assert!(x.lazy(&draft).await);
    assert_eq!(x.loaded(&draft).await, (1, 0));
    let mut ids = x.ids(&draft, 10).await.into_iter();
    let top = |model: &Model, name: &str| find(model, &d, name);
    // Unknown entries are still rejected as before.
    let stranger: EntryId = "not-in-the-base".parse().unwrap();
    assert_eq!(
        x.edit(
            &draft,
            vec![DraftMutation::Remove {
                entry_id: stranger.clone()
            }]
        )
        .await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        x.edit(
            &draft,
            vec![upsert(stranger.as_str(), &d, "x", true, false)]
        )
        .await,
        Err(ErrorCode::InvalidRequest)
    );
    // Name conflicts with unloaded base entries are still detected: at the
    // root and deep inside a directory no edit had loaded yet.
    let conflict = ids.next().unwrap();
    assert_eq!(
        x.edit(
            &draft,
            vec![upsert(conflict.as_str(), &d, "d15", true, true)]
        )
        .await,
        Err(ErrorCode::RevisionConflict)
    );
    let d03s1 = find(&model, &top(&model, "d03"), "s1");
    assert_eq!(
        x.edit(
            &draft,
            vec![upsert(conflict.as_str(), &d03s1, "f", false, true)]
        )
        .await,
        Err(ErrorCode::RevisionConflict)
    );
    let mut edits = Vec::new();
    // Add a file into a deep directory no edit touched.
    let d07s2 = find(&model, &top(&model, "d07"), "s2");
    add(&mut model, &mut edits, &mut ids, &d07s2, "new", false);
    // Rename a whole untouched subtree.
    let d11 = top(&model, "d11");
    edits.push(upsert(&d11, &d, "renamed", true, false));
    model.get_mut(&d11).unwrap().1 = "renamed".into();
    // Move a subtree into another directory.
    let d12s3 = find(&model, &top(&model, "d12"), "s3");
    let d13 = top(&model, "d13");
    edits.push(upsert(&d12s3, &d13, "moved", true, false));
    *model.get_mut(&d12s3).unwrap() = (d13.clone(), "moved".into(), true);
    // Delete a whole untouched subtree.
    let d20 = top(&model, "d20");
    edits.push(DraftMutation::Remove {
        entry_id: d20.parse().unwrap(),
    });
    remove(&mut model, &d20);
    x.edit(&draft, edits).await.unwrap();
    let built = x.build(&draft).await.unwrap();
    // Root (24 children), d07 (4), d07/s2 (1 + new), d12 (4) and d13 (4):
    // 39 rows of 220, and five rebuilt directories of 123.
    assert_eq!(x.loaded(&draft).await, (39, 5));
    assert_eq!(total, 220);
    let two = x.commit(&draft).await;
    assert_eq!(two.manifest_id.as_str(), built);
    assert_eq!(
        x.rebuild(&model).await,
        built,
        "same tree as a full rebuild"
    );

    // The next patch finds entries through the index the commit updated.
    let draft = x.draft(DraftMode::Patch).await;
    assert!(x.lazy(&draft).await);
    let mut ids = x.ids(&draft, 10).await.into_iter();
    let mut edits = Vec::new();
    add(&mut model, &mut edits, &mut ids, &d12s3, "g", false);
    let renamed_s1 = find(&model, &d11, "s1");
    edits.push(DraftMutation::Remove {
        entry_id: renamed_s1.parse().unwrap(),
    });
    remove(&mut model, &renamed_s1);
    let deeper_file = find(&model, &deeper, "f");
    edits.push(upsert(&deeper_file, &d, "lifted", false, false));
    model.get_mut(&deeper_file).unwrap().0 = d.clone();
    model.get_mut(&deeper_file).unwrap().1 = "lifted".into();
    x.edit(&draft, edits).await.unwrap();
    let three = x.commit(&draft).await;
    assert_eq!(x.rebuild(&model).await, three.manifest_id.as_str());

    // A move that closes a cycle through unloaded directories is rejected.
    let draft = x.draft(DraftMode::Patch).await;
    let d14 = top(&model, "d14");
    let d14s1 = find(&model, &d14, "s1");
    x.edit(&draft, vec![upsert(&d14, &d14s1, "loop", true, false)])
        .await
        .unwrap();
    assert_eq!(x.build(&draft).await, Err(ErrorCode::InvalidManifest));
    x.e.abort_tree_draft(&x.a, &x.r, &draft).await.unwrap();

    // A patch with no edits keeps the base tree as it is.
    let draft = x.draft(DraftMode::Patch).await;
    assert_eq!(x.build(&draft).await.unwrap(), three.manifest_id.as_str());
    assert_eq!(x.loaded(&draft).await, (1, 0));
    x.e.abort_tree_draft(&x.a, &x.r, &draft).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn moving_an_unloaded_subtree_still_checks_every_path_length() {
    let x = fixture("/tree-paths").await;
    let d = x.d.as_str().to_owned();
    // 16 nested 250-character directories and a file: 4018 characters below
    // the boundary, 4025 with "atomic/".
    let mut model = Model::new();
    let draft = x.draft(DraftMode::CompleteReplacement).await;
    let mut ids = x.ids(&draft, 20).await.into_iter();
    let mut edits = Vec::new();
    let long = "x".repeat(250);
    let mut parent = d.clone();
    let mut top = None;
    for _ in 0..16 {
        parent = add(&mut model, &mut edits, &mut ids, &parent, &long, true);
        top.get_or_insert(parent.clone());
    }
    add(&mut model, &mut edits, &mut ids, &parent, "f", false);
    add(&mut model, &mut edits, &mut ids, &d, "short", true);
    x.edit(&draft, edits).await.unwrap();
    x.commit(&draft).await;
    let top = top.unwrap();

    // Lengthening the top by 5 characters keeps every path within 4096, which
    // the index's bound proves without loading the chain.
    let draft = x.draft(DraftMode::Patch).await;
    assert!(x.lazy(&draft).await);
    x.edit(
        &draft,
        vec![upsert(&top, &d, &"y".repeat(255), true, false)],
    )
    .await
    .unwrap();
    x.build(&draft).await.unwrap();
    assert_eq!(x.loaded(&draft).await, (3, 1));
    x.e.abort_tree_draft(&x.a, &x.r, &draft).await.unwrap();

    // Moving it under a 255-character directory makes the file's path 4281
    // characters long. Only the file shows it, so the chain is loaded.
    let draft = x.draft(DraftMode::Patch).await;
    let mut ids = x.ids(&draft, 1).await.into_iter();
    let mut edits = Vec::new();
    let host = add(&mut model, &mut edits, &mut ids, &d, &"z".repeat(255), true);
    edits.push(upsert(&top, &host, &long, true, false));
    x.edit(&draft, edits).await.unwrap();
    assert_eq!(x.build(&draft).await, Err(ErrorCode::InvalidPath));
    x.e.abort_tree_draft(&x.a, &x.r, &draft).await.unwrap();
}
