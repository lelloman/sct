//! Incremental tree drafts: a draft loads a base directory's children only
//! when an edit needs them. See docs/tree-lifecycle.md, "Incremental drafts".
//!
//! `tree_index` records, for the current version of each atomic directory,
//! every entry's parent. It is only used to find which directories to load
//! for an entry an edit names; what a draft loads always comes from the base
//! version's own pages. A wrong or missing index row can make an edit fail
//! (an entry is not found), never change what a draft builds.
use crate::{
    error::{Error, Result},
    tree_catalog::metadata,
};
use sct_protocol::*;
use sqlx::{PgConnection, Row};

/// Longest chain of parents an index lookup follows: a path of at most 4096
/// characters has at most 2048 components.
const MAX_DEPTH: i32 = 2048;

/// Whether `tree_index` describes `base` completely. If not, starts a rebuild
/// for `base` and returns false: the draft must then walk the whole base, and
/// a `clear_index` work item is queued when old rows must go first.
pub(crate) async fn prepare(
    db: &mut PgConnection,
    root: &str,
    directory: &str,
    draft: &str,
    base: Option<&str>,
) -> Result<bool> {
    let state = sqlx::query(
        "SELECT version_id,complete FROM tree_index_state WHERE root_id=$1 AND directory_id=$2",
    )
    .bind(root)
    .bind(directory)
    .fetch_optional(&mut *db)
    .await?;
    match state {
        Some(state)
            if state.get::<Option<String>, _>("version_id").as_deref() == base
                && state.get::<bool, _>("complete") =>
        {
            Ok(true)
        }
        Some(_) => {
            sqlx::query("UPDATE tree_index_state SET version_id=$3,complete=false,bound=0 WHERE root_id=$1 AND directory_id=$2")
                .bind(root).bind(directory).bind(base).execute(&mut *db).await?;
            sqlx::query("INSERT INTO tree_work(root_id,draft_id,kind) VALUES($1,$2,'clear_index')")
                .bind(root)
                .bind(draft)
                .execute(&mut *db)
                .await?;
            Ok(false)
        }
        None => {
            // Index rows reference their state row, so there are none to clear.
            sqlx::query(
                "INSERT INTO tree_index_state(root_id,directory_id,version_id) VALUES($1,$2,$3)",
            )
            .bind(root)
            .bind(directory)
            .bind(base)
            .execute(&mut *db)
            .await?;
            Ok(false)
        }
    }
}

/// Deletes one batch of a stale index. Returns true when none remain.
pub(crate) async fn clear(db: &mut PgConnection, root: &str, draft: &str) -> Result<bool> {
    let n = sqlx::query("DELETE FROM tree_index WHERE ctid IN (SELECT i.ctid FROM tree_index i JOIN tree_drafts d ON d.root_id=i.root_id AND d.directory_id=i.directory_id WHERE d.root_id=$1 AND d.id=$2 LIMIT 4096)")
        .bind(root).bind(draft).execute(&mut *db).await?.rows_affected();
    Ok(n < 4096)
}

/// Called when a draft leaves initialization: a draft that walked the whole
/// base while the index was being rebuilt for that base has now indexed it.
pub(crate) async fn complete(db: &mut PgConnection, draft: &str) -> Result<()> {
    sqlx::query("UPDATE tree_index_state s SET complete=true FROM tree_drafts d WHERE d.id=$1 AND s.root_id=d.root_id AND s.directory_id=d.directory_id AND s.version_id IS NOT DISTINCT FROM d.base_version_id AND NOT s.complete")
        .bind(draft).execute(db).await?;
    Ok(())
}

/// The draft's bound on base path lengths, if its index is complete.
pub(crate) async fn bound(db: &mut PgConnection, draft: &str) -> Result<Option<usize>> {
    let bound: Option<i32> = sqlx::query_scalar("SELECT s.bound FROM tree_drafts d JOIN tree_index_state s ON s.root_id=d.root_id AND s.directory_id=d.directory_id AND s.version_id IS NOT DISTINCT FROM d.base_version_id AND s.complete WHERE d.id=$1")
        .bind(draft).fetch_optional(db).await?;
    Ok(bound.map(|b| b as usize))
}

/// Inserts one base page's entries as children of `parent`. Directories come
/// in unexpanded, keeping their base manifest. Returns the directories.
pub(crate) async fn import_entries(
    db: &mut PgConnection,
    root: &str,
    draft: &str,
    parent: &str,
    removed: bool,
    entries: &[DirectoryEntry],
) -> Result<Vec<(String, String)>> {
    // Rows of a draft that predates migration 29 have no base length; such a
    // draft walks its whole base and never relies on it.
    let base: Option<i32> = sqlx::query_scalar(
        "SELECT base_length FROM draft_entries WHERE root_id=$1 AND draft_id=$2 AND id=$3",
    )
    .bind(root)
    .bind(draft)
    .bind(parent)
    .fetch_one(&mut *db)
    .await?;
    let base = base.unwrap_or(0);
    let mut ids = Vec::new();
    let mut names = Vec::new();
    let mut kinds = Vec::new();
    let mut manifests = Vec::new();
    let mut lengths = Vec::new();
    let mut directories = Vec::new();
    for entry in entries {
        let directory = entry.kind == EntryKind::Directory;
        ids.push(entry.id.as_str().to_owned());
        names.push(entry.name.as_str().to_owned());
        kinds.push(if directory { "directory" } else { "file" });
        manifests.push(entry.manifest.as_str().to_owned());
        lengths.push(base + entry.name.as_str().chars().count() as i32 + 1);
        if directory {
            directories.push((
                entry.id.as_str().to_owned(),
                entry.manifest.as_str().to_owned(),
            ));
        }
    }
    sqlx::query("INSERT INTO draft_entries(root_id,draft_id,id,parent_id,name,kind,manifest,origin,removed,expanded,built,base_length) SELECT $1,$2,u.id,$3,u.name,u.kind,u.manifest,'base',$4,u.kind='file',u.kind='directory',u.length FROM unnest($5::text[],$6::text[],$7::text[],$8::text[],$9::int[]) u(id,name,kind,manifest,length)")
        .bind(root).bind(draft).bind(parent).bind(removed).bind(&ids).bind(&names).bind(&kinds).bind(&manifests).bind(&lengths)
        .execute(&mut *db).await?;
    // While a full walk rebuilds the index for this base, it records each entry.
    let rebuilding = "d.id=$2 AND d.root_id=$1 AND s.root_id=d.root_id AND s.directory_id=d.directory_id AND s.version_id IS NOT DISTINCT FROM d.base_version_id AND NOT s.complete";
    sqlx::query(&format!("INSERT INTO tree_index(root_id,directory_id,entry_id,parent_id) SELECT d.root_id,d.directory_id,u.id,$3 FROM tree_drafts d CROSS JOIN tree_index_state s CROSS JOIN unnest($4::text[]) u(id) WHERE {rebuilding}"))
        .bind(root).bind(draft).bind(parent).bind(&ids).execute(&mut *db).await?;
    sqlx::query(&format!("UPDATE tree_index_state s SET bound=GREATEST(s.bound,$3) FROM tree_drafts d WHERE {rebuilding}"))
        .bind(root).bind(draft).bind(lengths.iter().copied().max().unwrap_or(0)).execute(&mut *db).await?;
    sqlx::query("UPDATE tree_drafts SET processed=processed+$2 WHERE id=$1")
        .bind(draft)
        .bind(entries.len() as i64)
        .execute(&mut *db)
        .await?;
    Ok(directories)
}

/// Loads an unexpanded base directory's children from its base pages, so the
/// directory is rebuilt. Does nothing for anything else.
pub(crate) async fn expand(db: &mut PgConnection, root: &str, draft: &str, id: &str) -> Result<()> {
    let row = sqlx::query(
        "SELECT manifest FROM draft_entries WHERE root_id=$1 AND draft_id=$2 AND id=$3 AND kind='directory' AND NOT expanded",
    )
    .bind(root)
    .bind(draft)
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let manifest: String = row
        .get::<Option<String>, _>("manifest")
        .ok_or(Error(ErrorCode::InvalidManifest))?;
    let manifest: DirectoryManifest = metadata(db, root, &manifest, "directory").await?;
    manifest.validate()?;
    sqlx::query("UPDATE draft_entries SET expanded=true,built=false WHERE root_id=$1 AND draft_id=$2 AND id=$3")
        .bind(root).bind(draft).bind(id).execute(&mut *db).await?;
    let mut pages: Vec<String> = manifest.tree.iter().map(|t| t.as_str().into()).collect();
    while let Some(page) = pages.pop() {
        let page: DirectoryPage = metadata(db, root, &page, "directory_page").await?;
        page.validate()?;
        match page {
            DirectoryPage::DirectoryBranch {
                pages: children, ..
            } => {
                pages.extend(children.iter().map(|p| p.digest.as_str().to_owned()));
            }
            DirectoryPage::DirectoryEntries { entries, .. } => {
                // Only patch drafts are lazy, so base entries start present.
                import_entries(db, root, draft, id, false, &entries).await?;
            }
        }
    }
    Ok(())
}

async fn present(db: &mut PgConnection, root: &str, draft: &str, id: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM draft_entries WHERE root_id=$1 AND draft_id=$2 AND id=$3)",
    )
    .bind(root)
    .bind(draft)
    .bind(id)
    .fetch_one(db)
    .await?)
}

/// Makes sure the draft has a row for `id` if the base has that entry,
/// expanding the base directories on its path from the boundary. Returns
/// whether the row exists. Eager drafts already hold every base entry.
pub(crate) async fn materialize(
    db: &mut PgConnection,
    root: &str,
    draft: &str,
    id: &str,
) -> Result<bool> {
    if present(db, root, draft, id).await? {
        return Ok(true);
    }
    let d = sqlx::query("SELECT directory_id,lazy FROM tree_drafts WHERE id=$1")
        .bind(draft)
        .fetch_one(&mut *db)
        .await?;
    if !d.get::<bool, _>("lazy") {
        return Ok(false);
    }
    let boundary: String = d.get("directory_id");
    // Nearest parent first.
    let parents: Vec<String> = sqlx::query_scalar("WITH RECURSIVE up(entry_id,parent_id,depth) AS (SELECT entry_id,parent_id,0 FROM tree_index WHERE root_id=$1 AND directory_id=$2 AND entry_id=$3 UNION ALL SELECT i.entry_id,i.parent_id,u.depth+1 FROM up u JOIN tree_index i ON i.root_id=$1 AND i.directory_id=$2 AND i.entry_id=u.parent_id WHERE u.depth<$4) SELECT parent_id FROM up ORDER BY depth")
        .bind(root).bind(&boundary).bind(id).bind(MAX_DEPTH).fetch_all(&mut *db).await?;
    if parents.last() != Some(&boundary) {
        return Ok(false);
    }
    for parent in parents.iter().rev() {
        if !present(db, root, draft, parent).await? {
            return Ok(false);
        }
        expand(db, root, draft, parent).await?;
    }
    present(db, root, draft, id).await
}

/// Makes `parent` ready to take a new child: if it is a base directory, its
/// base children are loaded. A parent the draft does not know yet may be a
/// new directory a later edit adds; freeze rejects it if it never arrives.
pub(crate) async fn open_parent(
    db: &mut PgConnection,
    root: &str,
    draft: &str,
    parent: &str,
) -> Result<()> {
    if materialize(db, root, draft, parent).await? {
        expand(db, root, draft, parent).await?;
    }
    Ok(())
}

/// Moves the index from a committed draft's base to its new version, in the
/// commit transaction. Only rows the draft touched or removed change; every
/// other entry kept its base parent. If the index did not describe the base,
/// it is left for the next draft to rebuild.
pub(crate) async fn publish(
    db: &mut PgConnection,
    root: &str,
    draft: &str,
    version: &str,
) -> Result<()> {
    let n = sqlx::query("UPDATE tree_index_state s SET version_id=$3,bound=(SELECT COALESCE(max(e.reach),0) FROM draft_entries e WHERE e.root_id=$1 AND e.draft_id=$2 AND NOT e.removed) FROM tree_drafts d WHERE d.root_id=$1 AND d.id=$2 AND s.root_id=d.root_id AND s.directory_id=d.directory_id AND s.version_id IS NOT DISTINCT FROM d.base_version_id AND s.complete AND NOT EXISTS(SELECT 1 FROM draft_entries e WHERE e.root_id=$1 AND e.draft_id=$2 AND NOT e.removed AND e.reach IS NULL)")
        .bind(root).bind(draft).bind(version).execute(&mut *db).await?.rows_affected();
    if n == 0 {
        return Ok(());
    }
    let directory: String = sqlx::query_scalar("SELECT directory_id FROM tree_drafts WHERE id=$1")
        .bind(draft)
        .fetch_one(&mut *db)
        .await?;
    // New parents first, so a child moved out of a removed directory is no
    // longer reached from it below.
    sqlx::query("INSERT INTO tree_index(root_id,directory_id,entry_id,parent_id) SELECT $1,$3,id,parent_id FROM draft_entries WHERE root_id=$1 AND draft_id=$2 AND touched AND NOT removed AND parent_id IS NOT NULL ON CONFLICT(root_id,directory_id,entry_id) DO UPDATE SET parent_id=EXCLUDED.parent_id")
        .bind(root).bind(draft).bind(&directory).execute(&mut *db).await?;
    // A removed directory takes its whole indexed subtree with it, including
    // entries the draft never loaded.
    sqlx::query("WITH RECURSIVE gone(id) AS (SELECT id FROM draft_entries WHERE root_id=$1 AND draft_id=$2 AND removed UNION SELECT i.entry_id FROM gone g JOIN tree_index i ON i.root_id=$1 AND i.directory_id=$3 AND i.parent_id=g.id) DELETE FROM tree_index WHERE root_id=$1 AND directory_id=$3 AND entry_id IN (SELECT id FROM gone)")
        .bind(root).bind(draft).bind(&directory).execute(&mut *db).await?;
    Ok(())
}
