# Proven subtrees

Every upload of a root is a complete new version: a new top-level manifest
whose graph is almost entirely the previous version's. Before this change,
admission expanded and validated the whole graph of every version, and seal
and commit checked every object of that graph for its copies. The cost of a
version grew with the size of the root, not with what changed.

A *proven* object is one whose whole subtree was validated, with every copy
present, at a commit that has not been invalidated since. A plan reuses a
proven object without expanding it.

## State

`content_objects.proven_at timestamptz` (migration 0028), per (root, object).
`NULL` means unproven.

`session_objects.proven boolean` marks a plan object that expansion reused as
proven. Its children are not in the plan.

## Invariant

If `proven_at(X)` is not `NULL`, then:

1. X and every object below it passed plan validation: each non-chunk object
   has a body, every edge carries its child's length, and its chunk count is 1
   for a chunk child or the sum of the child's own edges' counts otherwise.
2. Every object below X had an `available` copy on every backend of the root
   (`root_backends`).
3. Both held at some time no earlier than `proven_at(X)`, and nothing that can
   make any of those objects unavailable or invalid has happened since.

From these:

- **Closure.** An unproven object never has a proven ancestor. Equivalently,
  everything below a proven object is proven.
- **Monotone times.** `proven_at` never decreases from an object to its
  descendants: if Y is below X, `proven_at(Y) >= proven_at(X)`.

Edges and bodies are immutable once an object has a body (the
`immutable_content` trigger, `object()` comparing bodies, edges derived from
the body and inserted `ON CONFLICT DO NOTHING`), so a proof cannot be
invalidated by a change to the graph below X. Only copies, and the root's
backends, can change.

## Where it is set

`publication.rs`, `prove_plan`, in the commit transaction, after the existing
check that every plan object has an available copy on every root backend:

1. **Recheck reused proofs.** If any plan object marked `proven` now has
   `proven_at IS NULL`, the commit fails with `IntegrityFailure` (see
   Concurrency).
2. **Skip flagged plans.** If any plan object has an unrepaired integrity
   finding, the commit proves nothing. An integrity scan records a damaged
   copy in `integrity_findings` but leaves it `available`, so the copy check
   above cannot see the damage.
3. **Prove the expanded objects.** Every plan object that was expanded, not
   reused, gets `proven_at = GREATEST(old, T)` with
   `T = LEAST(now, min(proven_at of the reused objects))`.

Why every expanded object qualifies: an expanded object's edges were all
validated and all its children joined the plan. By induction from the
leaves, each child was either expanded too, or reused while proven and
rechecked at step 1. Every plan object has all its copies.

Why `T` takes the oldest reused proof: the reused subtrees were last verified
no later than their own `proven_at`, so `T` stays a lower bound on the last
verification of everything below each new object. Without this, a 29-day-old
subtree reused under a fresh parent would hide behind that parent's fresh
proof, and the age limit would never reach it. `GREATEST(old, T)` keeps an
object that already had a (stale) proof from moving backwards. The old value
was also a valid lower bound, since the subtree is immutable, and keeping it
preserves monotone times. If the old value was not `NULL`, the closure rule
says its descendants were proven no earlier, and every new value is at most
any reused descendant's value.

## Where it is used

`upload.rs`, `expand_plan`. Each round selects unexpanded plan objects and
partitions them:

- **Effectively proven** (`proven_at > now - PROVEN_MAX_AGE_DAYS`). Marked
  `expanded=true, proven=true`. Its children are neither added nor validated.
- **Others** are expanded as before: body check, validation of every edge
  from the object against its child, children inserted.

What a parent checks about its child (the edge's `logical_length` against the
child's `length`, and `chunk_count` against the child's chunk count or edge
sum) runs when the parent is expanded, whether or not the child is proven.
Only a proven object's own outgoing edges are skipped, and the invariant
covers those. The plan's own top-level manifest can be proven too: an
identical re-upload has a one-object plan.

### Every reader of the plan, and why a reduced plan is correct

| Reader | What it does with `session_objects` | Reduced plan |
|---|---|---|
| `admission.rs` `inventory` (incoming bytes) | Sums plan objects lacking a copy per pool | Reused subtrees have every copy, so they add 0 either way |
| `admission.rs` / `publication.rs` quota (`graphs()` / `projected`) | Walks `content_edges` from every retained manifest; does not use the plan | Unchanged, so quota and `retained_unique_bytes` stay exact. It is still a whole-root recursive walk (see Remaining costs) |
| `ingest.rs` `chunk_permission` | Accepted a chunk only if it was in the plan | Now also accepts a chunk of the root that already has every copy: a client that re-sends a chunk below a reused subtree gets the old no-op (`write_copy` finds the available copy and writes nothing) instead of `invalid_request`. The bundled clients send only what `missing_chunks` lists |
| `ingest.rs` `missing_chunks` | Plan chunks lacking a copy | As above |
| `ingest.rs` `seal_upload` | Plan chunks must have every copy; writes missing manifest copies | Reused objects are in the plan and checked; their descendants have their copies by the invariant |
| `publication.rs` `commit_upload` | Every plan object has every copy | As above, plus the reused-proof recheck |
| `upload.rs` `upload_status` | Per-backend acknowledged bytes and completeness over the plan | Progress counts only plan objects. Completeness stays exact. A committed upload always reports its copies acknowledged; its plan is deleted once its operation has finished, after which `acknowledged_bytes` is 0 |
| GC (`graph_work.rs`) | Seeds from `transfer_sessions.manifest` and walks `content_edges`, not the plan | A reused subtree stays reachable from the open session's manifest and is never swept under it |

## Invalidation

Clearing uses `content_catalog::invalidate_proofs(db, root, digests)`, a
recursive CTE up `content_edges` through the `content_incoming` index
(root_id, child). It sets `proven_at = NULL` on each digest and every
ancestor. It climbs only through parents that are still proven: by closure,
everything above an unproven object is already unproven, so the walk stops
there. Clearing an object whose ancestors were already cleared costs one
index probe per parent. Every caller holds the root lock (`roots` row
`FOR UPDATE`), the same lock commit holds.

Every path that can make a stored object unavailable or invalid:

| Path | Where | Handling |
|---|---|---|
| Any copy leaving `available`/`writing` for `deleting` | `transfer_io.rs` `mark_copy_deleting` | Clears the copy's object and its ancestors in the same transaction. Every such transition in the codebase goes through this function (`grep "state='deleting'"`) |
| GC sweep | `transfer_io.rs` `collect_unreferenced` → `mark_copy_deleting` | Covered above. Swept objects are unreachable, so their ancestors are unreachable too (anything reachable has reachable children), and the walk touches only garbage. Climbing per swept copy keeps the clear at the single choke point; with the stop at unproven parents, the cost after the first copy of a subtree is one probe per parent. A set-based "every object unmarked this cycle" clear would be just as correct, but would be a second mechanism to keep aligned with the sweep |
| Retention rotation, admission retirements, deletion, purge, retention expiry, lifecycle (policy) transitions | Retire versions or entries; copies go through the GC sweep | Covered by the sweep. Retirement alone deletes nothing, and the design does not rely on it |
| Mirror repair replacing a bad copy | `mirror_repair.rs` → `mark_copy_deleting` | Covered. The repaired object stays unproven until the next commit re-verifies it |
| Failed or unverifiable writes found during reconciliation | `transfer_io.rs` `reconcile_writes` → `mark_deleting` | Covered (a `writing` copy is never what a proof relied on, but clearing is harmless) |
| Integrity scan finding (missing, corrupt, inaccessible, catalog inconsistent) | `integrity.rs` `finding` | Clears the object and its ancestors when the finding is recorded, whatever its kind. The copy stays `available`, so commit also refuses to prove a plan containing an object with an unrepaired finding (above) |
| `deleting` → `deleted` | `transfer_io.rs` `cleanup_copies`, `checkpoint.rs` | Already cleared when the copy became `deleting` |
| Checkpoint recovery: copies absent from the inventory become `deleted`; all runtime state is reset | `recovery.rs` `reset_runtime` | Clears every proof in every root (the exported catalog carries them; checkpoint schema version moves to 28). Recovery is rare, and the next upload of each root expands in full |
| Root placement change (backends added or removed) | `roots.rs` `update_root` | A proof means "a copy on every backend". Placement can change only while the root is unpopulated, which in practice means before any commit and so before any proof. Defensively, a membership change clears every proof in the root |
| Publication moving outgoing copies to staging; `unstage_pinned` | `publication.rs`, `transfer_io.rs` | Copies stay `available` and their bytes stay stored. They are cleared when they are actually marked `deleting` |
| Pool or allocation capacity changes, backend settings, namespace moves | `storage_management.rs`, `namespace_moves.rs` | Change no copy and no content object |

Nothing else updates `object_copies.state`. The only writers are
`transfer_io.rs` (`writing`→`available`, →`deleting`, `deleting`→`deleted`),
`checkpoint.rs` (`deleting`→`deleted`) and `recovery.rs`.

## Backstop: maximum age

`content_catalog::PROVEN_MAX_AGE_DAYS = 30`. A proof older than that is
treated as absent by `expand_plan`: the object is expanded and validated
again, and the commit gives it a fresh proof. A newly proven object inherits
the oldest proof it reused, so a long chain of versions cannot keep an old
subtree out of reach. Every object reachable from a version that is uploaded
at least every 30 days is therefore re-verified within about 30 days by an
ordinary upload. This guards against invalidation paths missed now or added
later, and against copies that rot without any recorded event between
integrity scans.

## Concurrency

An upload's plan is built over several transactions (`expand_plan` calls),
then sealed and committed in later ones. Could a reused proof be invalidated
in between?

- **Other operations cannot run on the root.** An upload or tree draft holds
  an `operations` row from creation to commit. The unique index
  `operation_root_owner ON operations(root_id) WHERE state IN
  ('active','recovering','cleaning_up')` admits one such operation per root.
  Integrity scans, mirror repair and retention expiry (maintenance), purge
  and policy transitions all need their own operation, so they wait. Lease
  expiry recovers the same operation (`recover_operation`), it does not start
  a second one.
- **The upload's own GC cannot sweep the plan.** Admission, when it collects
  (see capacity-recovery.md, "Collection"), and `tick` for this operation run
  `collect_unreferenced` under the upload's own operation. The GC seeds
  include every `open`/`ready`, non-rejected `transfer_sessions.manifest`,
  so everything reachable from the plan's root, reused subtrees included, is
  marked live.
- **Recovery** expires every open session (`reset_runtime`), so none of them
  can commit.

Every invalidation and the commit take the root lock, so they are
serialized. As a backstop against a future path that breaks the argument
above, the commit transaction rechecks under the root lock that every reused
object still has a proof, and fails with `IntegrityFailure` otherwise. That
is the same failure the existing missing-copy check gives.

## Remaining whole-root costs

This change removes the whole-version walk from plan expansion and from the
seal and commit copy checks. Two whole-root costs remain:

- Quota accounting (`admission.rs` `graphs()` in `inventory`, and the commit's
  `projected` sum) is a recursive SQL walk over every retained version's
  graph. It has to stay exact, so this change leaves it alone. Per-object
  subtree totals would not give unique bytes, because subtrees share chunks.
- Tree drafts rebuild every directory of the root on each version (see
  `tree_draft.rs` base import and `tree_build.rs`). Unchanged directories come
  out with the same digests, so they are proven and their subtrees are
  reused at admission. The rebuild itself is still proportional to the number
  of directories and entries.
