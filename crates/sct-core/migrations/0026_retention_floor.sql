-- Retention time floor: a non-latest version is removable by count rotation only
-- after it has stopped being latest for the policy's minimum number of days.
-- NULL means latest (or never superseded); once set the instant never changes.
ALTER TABLE file_versions ADD COLUMN superseded_at timestamptz;
-- Backfill from the successor's publication audit; versions whose successor has
-- no surviving audit row are treated as superseded at migration time.
ALTER TABLE file_versions DISABLE TRIGGER version_generation;
ALTER TABLE file_versions DISABLE TRIGGER version_kind;
WITH published AS (
 SELECT details->>'version_id' version_id,min(created_at) at FROM transfer_audit
 WHERE event='publication' AND details ? 'version_id' GROUP BY 1
), successors AS (
 SELECT id,root_id,entry_id,LEAD(id) OVER (PARTITION BY root_id,entry_id ORDER BY sequence) successor
 FROM file_versions
)
UPDATE file_versions v SET superseded_at=COALESCE(p.at,clock_timestamp())
FROM successors s LEFT JOIN published p ON p.version_id=s.successor
WHERE v.id=s.id AND v.superseded_at IS NULL
 AND (s.successor IS NOT NULL OR NOT EXISTS(SELECT 1 FROM entries e WHERE e.root_id=s.root_id AND e.id=s.entry_id AND e.current_version_id=s.id));
ALTER TABLE file_versions ENABLE TRIGGER version_generation;
ALTER TABLE file_versions ENABLE TRIGGER version_kind;
-- Previews captured before the backfill observed a different retention basis.
UPDATE roots SET mutation_serial=mutation_serial+1
WHERE id IN (SELECT DISTINCT root_id FROM file_versions WHERE superseded_at IS NOT NULL);
CREATE FUNCTION protect_superseded_at() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.superseded_at IS NOT NULL AND NEW.superseded_at IS DISTINCT FROM OLD.superseded_at THEN
 RAISE EXCEPTION 'supersession time is write-once' USING ERRCODE='23514'; END IF;
 RETURN NEW;
END $$;
CREATE TRIGGER superseded_at_write_once BEFORE UPDATE ON file_versions FOR EACH ROW EXECUTE FUNCTION protect_superseded_at();
CREATE INDEX version_expiry ON file_versions(root_id,superseded_at) WHERE NOT retired AND superseded_at IS NOT NULL;
-- One DB-clock definition of "elapsed": a day is exactly 86 400 seconds.
CREATE FUNCTION retention_floor_elapsed(superseded_at timestamptz, days bigint) RETURNS boolean
LANGUAGE sql STABLE AS $$
 SELECT days=0 OR (superseded_at IS NOT NULL AND superseded_at<=clock_timestamp()-make_interval(secs=>days*86400))
$$;

-- Previews distinguish versions whose removal is postponed by the floor.
ALTER TABLE preview_versions ADD COLUMN deferred boolean NOT NULL DEFAULT false;
ALTER TABLE change_previews ADD COLUMN deferred_count bigint NOT NULL DEFAULT 0 CHECK(deferred_count>=0);

-- Deferred expiry runs as a system maintenance job without a principal.
ALTER TABLE roots ADD COLUMN retention_due_at timestamptz;
CREATE INDEX retention_due ON roots(retention_due_at) WHERE retention_due_at IS NOT NULL;
ALTER TABLE maintenance_jobs DROP CONSTRAINT maintenance_jobs_kind_check;
ALTER TABLE maintenance_jobs ADD CONSTRAINT maintenance_jobs_kind_check
 CHECK(kind IN ('integrity_scan','mirror_repair','retention_expiry'));
ALTER TABLE maintenance_jobs ALTER COLUMN principal_id DROP NOT NULL;
ALTER TABLE maintenance_jobs ALTER COLUMN run_principal_id DROP NOT NULL;
ALTER TABLE maintenance_jobs ADD CONSTRAINT maintenance_job_principal
 CHECK(kind='retention_expiry' OR (principal_id IS NOT NULL AND run_principal_id IS NOT NULL));
CREATE UNIQUE INDEX retention_expiry_active ON maintenance_jobs(root_id)
 WHERE kind='retention_expiry' AND state IN ('queued','running','retry_wait');

-- Cached projected unique bytes for aggregate quota metrics; NULL is unknown.
ALTER TABLE roots ADD COLUMN retained_unique_bytes bigint CHECK(retained_unique_bytes BETWEEN 0 AND 9007199254740991);
ALTER TABLE roots ADD COLUMN retained_unique_at timestamptz;

-- Administrator bound on the floor, alongside the keep-count and relaxed constraints.
ALTER TABLE roots ADD COLUMN max_superseded_days bigint NOT NULL DEFAULT 36500 CHECK(max_superseded_days BETWEEN 0 AND 36500);
