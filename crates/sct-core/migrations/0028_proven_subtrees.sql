-- Proven subtrees: proven_at on (root, X) is a lower bound on when X and every
-- object below it were last fully validated with all required copies
-- available. NULL means unproven. Set only by a commit; any change that can make
-- an object unavailable clears it on that object and all of its ancestors, so
-- an unproven object never has a proven ancestor. See docs/proven-subtrees.md.
ALTER TABLE content_objects ADD COLUMN proven_at timestamptz;
-- A plan object reused because it was proven when expansion reached it. Its
-- children are not in the plan; commit rechecks that it is still proven.
ALTER TABLE session_objects ADD COLUMN proven boolean NOT NULL DEFAULT false;
