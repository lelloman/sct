-- A checkpoint adds one pin per stored object. Keep that a plain append to the
-- primary key: readers probe it once per unreleased checkpoint, and an index led
-- by the random generation was rewritten almost entirely by every capture.
DROP INDEX checkpoint_generation;
-- Checked and locked the parent once per pin. Capture selects the pins from
-- object_copies in the same statement, nothing deletes object_copies or
-- checkpoints rows, and recovery checks every pin of the checkpoint it restores.
ALTER TABLE checkpoint_objects DROP CONSTRAINT checkpoint_objects_generation_fkey;
ALTER TABLE checkpoint_objects DROP CONSTRAINT checkpoint_objects_checkpoint_id_fkey;
