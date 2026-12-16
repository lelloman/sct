-- Tree drafts load a base directory's children only when an edit needs them.
-- See docs/tree-lifecycle.md, "Incremental drafts".
ALTER TABLE tree_drafts ADD COLUMN lazy boolean NOT NULL DEFAULT false;
-- expanded: the row's base children are in the draft (always true for files,
-- new directories and every row of an eager draft). An unexpanded base
-- directory keeps its base manifest and is built.
ALTER TABLE draft_entries ADD COLUMN expanded boolean NOT NULL DEFAULT true;
-- touched: an Upsert or Remove named this row.
ALTER TABLE draft_entries ADD COLUMN touched boolean NOT NULL DEFAULT false;
-- Path length below the boundary (sum of name characters plus separators):
-- base_length where the base version had the row, reach an upper bound on
-- the resulting length of the row and everything below it.
ALTER TABLE draft_entries ADD COLUMN base_length integer CHECK(base_length>=0);
ALTER TABLE draft_entries ADD COLUMN reach integer CHECK(reach>=0);
-- Where each entry of an atomic directory's version_id sits: entry -> parent.
-- Only a hint for finding an entry; drafts read the real pages.
-- complete=false while a draft is still rebuilding it from a full walk.
-- bound is at least every entry's path length below the boundary.
CREATE TABLE tree_index_state (
 root_id text NOT NULL, directory_id text NOT NULL, version_id text,
 complete boolean NOT NULL DEFAULT false, bound integer NOT NULL DEFAULT 0 CHECK(bound>=0),
 PRIMARY KEY(root_id,directory_id),
 FOREIGN KEY(root_id,directory_id) REFERENCES entries(root_id,id)
);
CREATE TABLE tree_index (
 root_id text NOT NULL, directory_id text NOT NULL, entry_id text NOT NULL, parent_id text NOT NULL,
 PRIMARY KEY(root_id,directory_id,entry_id),
 FOREIGN KEY(root_id,directory_id) REFERENCES tree_index_state(root_id,directory_id)
);
CREATE INDEX tree_index_children ON tree_index(root_id,directory_id,parent_id);
