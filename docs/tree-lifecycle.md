# Atomic trees and lifecycle contract v1 (SCT-28)

This freezes the approved M3 behavior. M2 file/chunk objects retain their exact
encoding. M3 routes are advertised only as their implementation lands. The HTTP
and standalone SDK implement content mutations; M4 adds browser management/downloads
and checkpoint export/recovery. Populated directories never change versioning mode in v1.

## Immutable directory representation

A DirectoryManifest has format 1 and kind `directory`, immediate child count,
recursive logical byte/chunk totals, a page height and optional page digest.
Empty directories have no page and all summaries/height zero. An empty directory
is a real node, not an omitted path. Canonical JSON, SHA-256, 256 KiB object limits,
1024-reference fanout and maximum page height 8 use the M2 canonical rules.

DirectoryPage has a disjoint kind (`directory_entries` or `directory_branch`).
Leaf entries are strictly ordered by UTF-8 name bytes and contain stable entry ID,
name, file/directory kind, child manifest digest and logical byte/chunk totals.
A file child references an unchanged M2 FileManifest. A directory child references
another DirectoryManifest. Branches contain ordered, nonoverlapping first/last
name ranges, immediate entry counts, recursive totals and child page digests.
Each branch height is one greater than its children's height. Summaries and ranges
are verified against actual children, never trusted as authority for accounting.

A directory's stable entry identity belongs to its parent's entry record, not its
reusable content manifest. Two versions can share file manifests, directory nodes
and chunks. Duplicate entry IDs anywhere in a resulting snapshot are invalid,
even if names differ. Validate cycles, root/identity continuity and the existing
4096-character path bound. Atomic scopes cannot nest or span roots. A commit
switches one directory version pointer; immutable namespace indexes reference
shared pages, without copying a million descendant rows into each version.

## Draft protocol and ownership

CreateTreeDraftRequest binds root/directory, exact base version and entry/policy
revisions, draft mode and principal-scoped idempotency key. The draft owns the
root through build/admission/payload/publication or abort/expiry cleanup. Child
file metadata/chunks use this owner, never nested independent upload sessions.
Inactivity defaults to the existing configured 24 hours. Worker lease loss means
recovery of the same operation, not expiry or release of its root.

Modes are explicit: `complete_replacement` begins an empty resulting tree; omitted
base entries are removals. `patch` begins from the base and removes only explicit
Remove mutations. Both produce complete independently readable immutable trees,
not delta chains. Base inspection/materialization and building are bounded,
resumable work; shared unchanged nodes remain reusable.

AllocateDraftIdentitiesRequest mints up to 1000 server-owned draft identities with
an idempotency key. Upsert names an Existing identity from the base or a New
identity allocated by that draft, its parent ID, name, kind and (for files) a
FileManifest. Existing IDs express explicit renames; path/digest equality never
creates continuity. A recreated path uses a fresh ID. Removes address identities,
not a digest. A directory removal removes its descendants from the resulting tree.
Mutation pages are bounded to 1000 operations and 256 KiB, replay identically by
key, and reject changed reuse of a key. Final validation rejects missing parents,
cycles, duplicate names, dangling references and kind changes of existing entries.

Initialization -> editing -> building -> planning -> staging -> ready -> committed
are durable draft phases. Build freezes mutation pages; source changes require a
new draft. Metadata pages may be supplied before payload admission. Admit validates
the full graph, pins reuse and atomically reserves every destination pool for the
whole draft. Existing M2 strict/relaxed/staging rules apply; snapshot pruning is
irreversible after an aborted upload. Seal requires all physical copies, including
tree metadata. Commit rechecks base/policy/auth and atomically switches the snapshot,
rotates keep-N, transfers accounting and records a permanent replayable receipt.

Write authorizes creation/replacement; removal also requires Delete, including
omissions in complete replacement. Recheck removal permission at admission and
commit. Child policies/history are never independently configurable. Whole/root
namespace reads use a pinned version and bounded cursors, so publication cannot
mix two snapshots in one traversal. Whole/range child file reads verify M2 chunks
and hold the containing directory version pin.

## Hiding and purge

Ordinary Delete hides an independent entry/subtree or whole atomic directory.
Ancestor visibility makes hiding atomic without descendant-wide synchronous
updates. Explicit deleted-entry browsing and retained downloads remain available;
latest hidden independent-file/directory content remains protected and charged.
A namespace tombstone does not consume a content-version slot. In an atomic tree,
removing a descendant instead publishes a new tree; older snapshots retain that
entry only for the lifetime of those snapshots, with no separate permanent pin.

Purge requires Purge capability, an exact revision and an idempotent explicit target:
HistoricalVersion (never a current version) or HiddenEntry (all retained histories
in that hidden subtree). No live/current shortcut and no individual atomic child
purge. At the logical retirement boundary reject new pins; already acquired live
pins may finish and remain charged. Shared objects survive while any reference
or pin protects them. Actual cleanup is bounded, generation-fenced and restartable;
unknown backend outcomes never release occupied bytes. Audit intent, logical
retirement, cleanup progress and completion. Root mount/allocation destruction and
undelete/consumer restoration are not added by these endpoints.

## Preview and apply

PolicyChange supports Set, Inherit (remove an independent override) and Move
(with explicit source and destination revisions/name). Preserve administrator
bounds and atomic policy boundaries. A root policy cannot inherit. A move must be
within independent namespace scopes in one root; crossing into/out of an atomic
scope remains invalid. Moving through a different inherited policy requires this
preview/apply flow even if the values happen to be equal.

Previews run in bounded batches over a captured root mutation generation. Readers
need not block writers: if relevant scope/content/policy/constraint mutations
invalidate that generation, the preview/apply is rejected and must be recreated.
Store the evaluated policy, exact affected versions, expiring preview identity,
requester and relevant revisions. Recheck grants and administrator constraints at
apply. One-hour preview lifetime matches existing listing-token operational bounds.
Expose a paginated effect list: retirement and loss of strict protection are
separate flags. Byte totals are estimates, not promises of physically free space.

Apply requires explicit acknowledgment, a fresh preview and an idempotency key.
Acquire durable root ownership and freeze the work set. The approved new policy
becomes effective at apply; stricter settings protect currently available history
immediately. Bounded retirement follows; reads remain available and other root
mutations return root_busy. Never fabricate pruned versions. Job states distinguish
planning, ready, applying, cleaning_up, blocked and completed. Report processed
counts, failure code and phase. There is no destructive-job cancel/rollback API.

Revalidate actor authority before each destructive batch. Revocation blocks further
logical effects; an appropriately authorized explicit resume can continue forward.
Already-issued physical I/O and safety cleanup must still be reconciled. Blocked
jobs retain root ownership/charges, distinguish backend failure from authorization,
and never automatically broaden authority. Recovery renews/claims the same fence.
Cross-policy moves validate both namespace endpoints again at apply and publish the
move atomically before bounded policy reconciliation, without partial subtree moves.
Move previews first walk persisted pages of at most 128 children, validating
projected path lengths and rejecting nested atomic boundaries. Both `write` and
`manage_policy` are required, including on job resume and each retirement batch.
Explicit policy overrides within the moved subtree retain their own policy;
inherited histories are evaluated against the destination policy. Even moves
between distinct policy boundaries with equal values use explicit preview/apply.

## Qualification boundaries

Policy preview API: `POST /roots/{root}/policy-previews` captures the change and
current root/policy revisions. `POST /.../{preview}/advance` scans at most 64
retained versions per request using a persisted commit-order cursor. Inspect with
`GET /.../{preview}` and page the ready effect set with `GET /.../{preview}/versions`.
Hidden histories participate; explicit overrides beneath the selected scope do
not. Atomic history is evaluated only at its directory boundary. Set and inherit
preserve versioning mode. Root defaults cannot inherit.
Retirement, deferral and protection-loss counts are disjoint. Deferred versions
(`versions_deferred`, per-version `deferred`) leave the count rule's protection
but are kept until the proposed retention floor (`min_superseded_days`) has
elapsed since they were superseded; the automatic retention expiry job retires
them later, so they are not part of this job. Protection loss counts versions
that remain retained but become eligible for relaxed pruning. The byte estimate
is an upper bound on unique logical payload represented by retiring versions,
capped at the protocol's root quota maximum. Shared content, mirrors and readers
mean it is not a promise of physical free space. Preview performs no retirement
and owns no root lease. Root mutation generation, root/policy revisions, current
credential/grant authority, administrator bounds and one-hour expiry are rechecked
on every continuation/read and again at apply. Stale/expired previews must be
recreated. `POST /roots/{root}/policy-jobs` requires the preview ID, expected root
revision, idempotency key and explicit retention-effect acknowledgment. Applying
installs the new policy and durable root owner in one transaction. The worker
retires at most 64 versions per batch; stronger protection is effective immediately.
`GET /roots/{root}/jobs/{job}` reports progress; `/advance` can drive a bounded
worker pass. The service also resumes jobs in its normal recovery loop.
Revoked authority blocks further logical retirement. `POST /.../{job}/resume`
requires fresh authority and explicitly adopts the remaining work. No cancel or
rollback endpoint exists. Physical cleanup can retry automatically; uncertain
deletes remain charged. Jobs retain ownership through pinned retired readers and
confirm cleanup before atomically completing the job and releasing the root.
Reads continue throughout. Completed retirements are never restored by raising
retention later. Applying a change that involves a retention floor (old or new)
makes the root due for retention expiry. Expiry retirements change the root's
mutation generation, so a preview created before them becomes stale
(`revision_conflict`) and must be recreated.

`POST /roots/{root}/entries/{entry}/hide` requires `delete` and a matching entry
revision. It changes one visibility flag and its parent's revision atomically;
descendant visibility is inherited, so even very large directories disappear
without a partial walk. History, copies and charges are unchanged. Root mount
directories and atomic descendants are not hide targets. Use directory drafts to
remove atomic children. Existing listing with `include_hidden=true` explicitly
reveals hidden entries and descendants, with their effective hidden state. Normal
listing/path resolution and writes by ID reject hidden ancestors. Recreating the
same name produces a new identity; deletion has no undelete or permanent-purge
side effect.

Snapshot reads are rooted in an explicit directory version. Get the current ID
from `GET /roots/{root}/entries/{entry}/snapshot`; the existing entry-version
history route lists retained file or directory versions. Under
`/roots/{root}/snapshots/{version}`, `GET /entries?path=/&limit=...` pages directory
children, `/entry?path=/relative/name` resolves an entry, `/manifest?path=...`
returns a descendant file manifest, and `/content?path=...` streams verified bytes
with the same single-range and mirror-fallback behavior as file downloads. Paths
are relative to the snapshot boundary. Cursors bind the root, version, path and
page size; unrelated current-tree changes do not invalidate them. Newly retired
snapshots reject new reads, while an already pinned download can finish.
Normal root path resolution crosses atomic boundaries without materializing
descendants. Such results have the snapshot ID as their revision and no independent
`current_version_id`; use snapshot reads for their contents and nested listing.

Reclamation uses one reusable root/object mark table and a persisted scan cursor.
Each pass seeds at most 64 roots from each reference class, expands at most 64
objects with bounded adjacency, and examines at most 64 physical copies. Catalog
changes invalidate the scan generation; writer epoch changes preserve its progress.
The worker rechecks the operation fence and persists deletion intent under the same
root lock as the reachability proof. Only confirmed backend deletion releases
occupied/pending bytes. File and tree versions, readers, active transfers/drafts
and internal graph pins participate; `checkpoint` graph pins reserve the M4
extension point without exposing checkpoint creation. A completed sweep starts
fresh on the next pass so expired readers do not protect content indefinitely.

Draft metadata API (all under `/api/v1/roots/{root}/tree-drafts`): `POST /`
creates or replays a draft; `GET /{draft}` inspects it; `POST /{draft}/advance`
imports one base page or validates 64 entries; `POST /{draft}/identities` mints
an idempotent batch of IDs; `POST /{draft}/mutations` accepts a bounded mutation
page; `PUT /{draft}/pages/{digest}` stages canonical file chunk-index pages.
`POST /{draft}/freeze` stops editing and starts validation. Invalid frozen trees
can be aborted; they cannot publish. `POST /{draft}/abort` releases a metadata-only
owner, or defers payload cleanup to the transfer worker when one exists.
Draft status is durable across writer epochs; inactivity expiry releases abandoned
metadata-only owners through the recovery worker. `POST /{draft}/admit` advances
the frozen tree builder (128 entries per leaf, 64 references per branch), then
uses the existing root operation to admit the complete content graph. Poll until
admitted before using the ordinary upload chunk/seal routes with the same ID.
Whole-tree unique payload quota and every destination's metadata/payload staging
obligation are checked before bytes; deduplication spans all files. Terminal draft
working rows are removed in bounded recovery batches, preserving the small draft
receipt/status record. `POST /{draft}/commit` (also the ordinary upload commit
route) atomically installs one directory-version pointer, rotates its snapshot
history and moves copy accounting. No descendant entry/version rows are written.
Unchanged subtrees retain their canonical manifests; a no-op patch can create a
new version of the same root manifest. Commit retries return the original receipt.
An unsealed or failed publication leaves the old tree current. Snapshot readers
pin the containing directory version, including when rotation retires it.

Migration 5 extends the existing version/pin identities with a content kind; old
file rows default to `file`. Directory versions point at immutable manifests and
do not create descendant rows in `entries`. Draft working rows, traversal frontiers,
preview effects and lifecycle job cursors are root-scoped with foreign keys.
Namespace/version mutations advance a separate generation for preview invalidation;
this does not change M1 revision tokens returned during root creation. Snapshot
lookup checks authorization, retained-version membership, canonical hashes and
bounded page height at every path component. Runtime workers and HTTP lifecycle
routes resume these persisted frontiers after writer recovery.

Each implementation task carries focused tests and its ticket-linked commit.
M3 qualification includes real local/S3/mirrored operations, late generation deletion,
both pin/retirement orderings, crash/replay, protected hidden history, policy-inherit
boundaries, stale previews, revocation, and million-entry bounded/resumable work.
Generalized graph roots reserve a checkpoint pin kind; M4 supplies actual checkpoint
creation/export/restore. M1–M4 checks are executable; the M5 gate stays pending.

## Purge API and recovery

`POST /roots/{root}/purge-jobs` requires the separate `purge` capability.
For `historical_version`, `expected_revision` is the root revision; for
`hidden_entry`, it is the entry revision. Current versions, live entries,
mount roots and immutable snapshot descendants are rejected. Hide the containing
entry before purging all of its history. Historical snapshots can be selected
directly without affecting other snapshots that share their content.

Acceptance atomically retires a selected historical version, or marks an
already-hidden subtree unavailable to new reads. A persisted frontier retires
at most 64 versions and visits at most 64 entries per worker pass, expanding at
most one page of 128 children. Catalog tombstones remain for foreign-key and
audit continuity; purged entries disappear from inspection and deleted listings.
The shared graph collector preserves retained snapshots and active read pins.
Existing readers can finish; unknown deletes stay charged until confirmed.

Purge uses the same job status/advance/resume routes and forward-only recovery
as policy apply. Every logical batch rechecks the stored purge authority.
Revocation blocks the job and retains root ownership until explicitly resumed
by an authorized actor. Exact request-key retries return the original job.

## Incremental drafts

A patch over a large tree used to load every base entry into `draft_entries`,
rebuild every directory and validate every entry, so a nightly batch of a few
thousand files cost as much as the whole root. A patch draft now loads and
rebuilds only the directories on the paths its edits touch; every other
directory keeps its base manifest, unread (migration 29).

**What is loaded.** The boundary starts as one row carrying the base manifest,
*unexpanded* and built. Expanding a base directory reads its base pages and
inserts its children; child directories arrive unexpanded, with their base
manifest, still built. An edit expands:

- for `Remove` or an `Existing` upsert, every directory from the boundary down
  to the entry's base parent, so the entry has its row;
- for any upsert, the new parent and the directories above it.

An expanded directory is rebuilt from its children. An unexpanded one, moved or
renamed or not, is an opaque child: its parent's page takes its manifest,
length and chunk count from the base manifest, as for any child. A draft with
no edits rebuilds nothing; its tree is the base manifest. A complete
replacement still walks its whole base, since it removes every entry it does
not name.

**Finding an entry.** Edits name entries by identity, and no catalog row says
where a snapshot entry lives. `tree_index` records, for the current version of
each atomic directory, every entry's parent (`tree_index_state` names the
version). A draft follows it up from the entry to the boundary, then expands
that path top down from the base pages. The index is a hint only: what a draft
loads always comes from the base version's pages, and an index that is wrong
can only make an entry not found (the edit fails as for an unknown entry) or,
when validation meets a live entry below an unexpanded directory, cause that
subtree to be loaded in full. The commit that publishes a draft moves the
index to the new version in the same transaction: rows the draft touched get
their new parent, removed rows and everything indexed below them are deleted.
Other entries kept their base parent. A draft over a base the index does not
describe (the first one after the upgrade, or after a commit that could not
update it) walks its whole base, as before, and rebuilds the index
in the same bounded steps; it is then complete for that version, even if the
draft is aborted. Only one draft can own a root, so nothing else writes the
index meanwhile.

**Why untouched subtrees are safe to carry.** The base is the current committed
version: creation, every build step and commit recheck that. Its manifests and
pages were canonical, size- and fanout-bounded, totals-checked, free of
duplicate identities and cycles when built, and admission validated its whole
graph (reused afterwards only while proven, see `proven-subtrees.md`). Bodies
are immutable. Each check that validation and the build made per entry still
holds for an unloaded subtree, or is still made:

- *Names, case and conflicts*: unchanged inside it; any new or moved name lands
  in an expanded directory, where the unique name index sees all siblings.
- *Identities*: an `Existing` identity must have a row, and rows of base
  entries come only from expanding their base parent, so an entry cannot be
  present twice. New identities are minted fresh.
- *Cycles and connectivity*: an edit that moves a directory loads the path to
  its new parent, so every entry on a cycle has a row and validation walks it.
  Validation also requires every ancestor of a live row to be expanded.
- *Removal*: a removed directory takes its unloaded subtree with it; Delete is
  required as before, since removal needs a `Remove` edit.
- *Path length*: a rename or move lengthens every path below. The index keeps
  `bound`, at least the longest path below the boundary in its version.
  Validation gives an unexpanded directory with base length `b` and new length
  `n` a reach of `n + bound - b`, which bounds every path below it. If boundary
  length plus reach exceeds 4096, the subtree is loaded in full and every entry
  is checked exactly. The commit stores the largest reach as the new `bound`.
  A boundary moved deeper since the base is covered the same way, as reach is
  checked against the current boundary length.

Expansion during an edit is synchronous: an edit page's cost is the pages of
the directories it opens. `processed_entries` counts the base entries loaded.
The initial walk of an eager draft and any full subtree load during validation
are bounded work items as before; validation runs after any expansion it
queued, then makes one more pass for rows inserted before its cursor.
Checkpoint recovery restores the index with the catalog it
belongs to (since checkpoint schema version 29).
