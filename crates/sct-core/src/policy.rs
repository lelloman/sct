use crate::{
    auth::{Actor, admin, authorize},
    error::{Result, id, require},
    lease::Writer,
    roots::{json, lock_root, parse, root_row},
};
use sct_protocol::*;
use sqlx::{PgConnection, Row, postgres::PgRow};
use std::time::Duration;

pub(crate) async fn effective(
    db: &mut PgConnection,
    root: &str,
    entry: Option<&str>,
) -> Result<EffectivePolicy> {
    let root_row = root_row(db, root).await?;
    let mut result = EffectivePolicy {
        id: root_row.get::<String, _>("policy_id").parse()?,
        revision: root_row.get::<String, _>("policy_revision").parse()?,
        source: PolicyScope::Root {
            root_id: root.parse()?,
        },
        inherited: entry.is_some(),
        policy: parse(&root_row, "default_policy")?,
        versioning: VersioningMode::IndependentFiles,
        transitioning: false,
    };
    if let Some(entry) = entry {
        let rows=sqlx::query("WITH RECURSIVE ancestors AS (SELECT e.*,0 depth FROM entries e WHERE id=$1 AND root_id=$2 UNION ALL SELECT p.*,a.depth+1 FROM entries p JOIN ancestors a ON p.id=a.parent_id AND p.root_id=a.root_id WHERE a.depth<4096) SELECT * FROM ancestors ORDER BY depth")
          .bind(entry).bind(root).fetch_all(&mut *db).await?;
        require(!rows.is_empty(), ErrorCode::NotFound)?;
        if let Some(row) = rows
            .iter()
            .find(|r| r.get::<Option<serde_json::Value>, _>("policy").is_some())
        {
            let source: String = row.get("id");
            result.id = row.get::<String, _>("policy_id").parse()?;
            result.revision = row.get::<String, _>("policy_revision").parse()?;
            result.inherited = source != entry;
            result.source = PolicyScope::Entry {
                root_id: root.parse()?,
                entry_id: source.parse()?,
            };
            result.policy = parse(row, "policy")?;
        }
        if rows
            .iter()
            .any(|r| r.get::<String, _>("versioning") == "atomic_directory")
        {
            result.versioning = VersioningMode::AtomicDirectory;
        }
    }
    result.transitioning=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM operations WHERE root_id=$1 AND kind='policy_transition' AND state IN ('active','recovering','cleaning_up'))").bind(root).fetch_one(db).await?;
    Ok(result)
}
pub(crate) fn scope_parts(scope: &PolicyScope) -> (&RootId, Option<&EntryId>) {
    match scope {
        PolicyScope::Root { root_id } => (root_id, None),
        PolicyScope::Entry { root_id, entry_id } => (root_id, Some(entry_id)),
    }
}
/// Administrator constraints bound every stored policy of a root.
pub(crate) fn within_constraints(policy: &RetentionPolicy, root: &PgRow) -> bool {
    let versions = policy.keep_versions.get() as i64;
    versions >= root.get::<i64, _>("min_versions")
        && versions <= root.get::<i64, _>("max_versions")
        && (policy.mode == RetentionMode::Strict || root.get::<bool, _>("allow_relaxed"))
        && policy.min_superseded_days.get() as i64 <= root.get::<i64, _>("max_superseded_days")
}
/// The retention floor is accepted on the wire before its enforcement exists.
pub(crate) fn floor_supported(policy: &RetentionPolicy) -> Result<()> {
    require(
        policy.min_superseded_days.get() == 0,
        ErrorCode::UnsupportedOperation,
    )
}
/// Ordinal is based only on descending server commit sequence, never client time.
/// Hidden content uses the same rule. Tombstones are not content versions.
pub fn count_protected(policy: &RetentionPolicy, ordinal: u64) -> bool {
    ordinal == 0 || (policy.mode == RetentionMode::Strict && ordinal < policy.keep_versions.get())
}
/// `age` is the database-clock time since the version stopped being latest;
/// an unknown supersession time is protected while a floor is configured.
pub fn floor_protected(policy: &RetentionPolicy, ordinal: u64, age: Option<Duration>) -> bool {
    let days = policy.min_superseded_days.get();
    ordinal > 0 && days > 0 && age.is_none_or(|age| age < Duration::from_secs(days * 86_400))
}
/// Not eligible for any retirement other than explicit purge.
pub fn protected(policy: &RetentionPolicy, ordinal: u64, age: Option<Duration>) -> bool {
    count_protected(policy, ordinal) || floor_protected(policy, ordinal, age)
}
/// Beyond the count rule and past the floor: retired by rotation or expiry.
pub fn rotatable(policy: &RetentionPolicy, ordinal: u64, age: Option<Duration>) -> bool {
    ordinal >= policy.keep_versions.get() && !floor_protected(policy, ordinal, age)
}
/// Interprets `extract(epoch FROM clock_timestamp()-superseded_at)`; clock skew
/// never yields a negative age.
pub(crate) fn age(seconds: Option<f64>) -> Option<Duration> {
    seconds.map(|s| Duration::try_from_secs_f64(s.max(0.0)).unwrap_or(Duration::MAX))
}
/// Selects `age` for `policy::age` from a file_versions row aliased `v`.
pub(crate) const AGE: &str = "extract(epoch FROM clock_timestamp()-v.superseded_at)::float8 AS age";
impl Writer {
    pub async fn effective_policy(
        &self,
        actor: &Actor,
        scope: &PolicyScope,
    ) -> Result<EffectivePolicy> {
        let (root, entry) = scope_parts(scope);
        let mut tx = self.transaction().await?;
        authorize(&mut tx, actor, root.as_str(), Capability::ListRead).await?;
        effective(&mut tx, root.as_str(), entry.map(EntryId::as_str)).await
    }
    /// M1 supports metadata-only policy changes; content-bearing scopes require M3 preview/apply.
    pub async fn set_policy(
        &self,
        actor: &Actor,
        request: &SetPolicyRequest,
    ) -> Result<EffectivePolicy> {
        let (root, entry) = scope_parts(&request.scope);
        let mut tx = self.transaction().await?;
        authorize(&mut tx, actor, root.as_str(), Capability::ManagePolicy).await?;
        lock_root(&mut tx, root.as_str()).await?;
        let old = effective(&mut tx, root.as_str(), entry.map(EntryId::as_str)).await?;
        require(
            old.revision == request.expected_revision,
            ErrorCode::RevisionConflict,
        )?;
        let root_data = root_row(&mut tx, root.as_str()).await?;
        require(
            !root_data.get::<bool, _>("populated"),
            ErrorCode::UnsupportedOperation,
        )?;
        floor_supported(&request.policy)?;
        require(
            within_constraints(&request.policy, &root_data),
            ErrorCode::Forbidden,
        )?;
        if let Some(entry) = entry {
            let row = sqlx::query("SELECT * FROM entries WHERE root_id=$1 AND id=$2")
                .bind(root.as_str())
                .bind(entry.as_str())
                .fetch_one(&mut *tx)
                .await?;
            require(
                row.get::<String, _>("revision") == request.expected_scope_revision.as_str(),
                ErrorCode::RevisionConflict,
            )?;
            if let Some(parent) = row.get::<Option<String>, _>("parent_id") {
                require(
                    effective(&mut tx, root.as_str(), Some(&parent))
                        .await?
                        .versioning
                        != VersioningMode::AtomicDirectory,
                    ErrorCode::InvalidRequest,
                )?;
            }
            let atomic = request.versioning == VersioningMode::AtomicDirectory;
            require(
                !atomic || row.get::<String, _>("kind") == "directory",
                ErrorCode::InvalidRequest,
            )?;
            let changing_mode =
                (row.get::<String, _>("versioning") == "atomic_directory") != atomic;
            if changing_mode {
                let populated:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entries WHERE parent_id=$1) OR EXISTS(SELECT 1 FROM entries WHERE id=$1 AND current_version_id IS NOT NULL)").bind(entry.as_str()).fetch_one(&mut *tx).await?;
                require(!populated, ErrorCode::InvalidRequest)?;
            }
            sqlx::query("UPDATE entries SET policy_id=COALESCE(policy_id,$2),policy_revision=$3,policy=$4,versioning=$5,revision=$6 WHERE id=$1")
              .bind(entry.as_str()).bind(id()).bind(id()).bind(json(&request.policy)?).bind(json(&request.versioning)?.as_str().unwrap()).bind(id()).execute(&mut *tx).await?;
        } else {
            require(
                request.versioning == VersioningMode::IndependentFiles,
                ErrorCode::InvalidRequest,
            )?;
            require(
                root_data.get::<String, _>("revision") == request.expected_scope_revision.as_str(),
                ErrorCode::RevisionConflict,
            )?;
            sqlx::query(
                "UPDATE roots SET default_policy=$2,policy_revision=$3,revision=$4 WHERE id=$1",
            )
            .bind(root.as_str())
            .bind(json(&request.policy)?)
            .bind(id())
            .bind(id())
            .execute(&mut *tx)
            .await?;
        }
        let result = effective(&mut tx, root.as_str(), entry.map(EntryId::as_str)).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn set_policy_constraints(
        &self,
        actor: &Actor,
        root: &RootId,
        request: &PolicyConstraintsRequest,
    ) -> Result<()> {
        let (expected, min, max, allow_relaxed, max_days) = (
            &request.expected_revision,
            request.min_versions,
            request.max_versions,
            request.allow_relaxed,
            request.max_superseded_days,
        );
        require(min.get() <= max.get(), ErrorCode::InvalidRequest)?;
        let mut tx = self.transaction().await?;
        admin(&mut tx, actor).await?;
        lock_root(&mut tx, root.as_str()).await?;
        let row = root_row(&mut tx, root.as_str()).await?;
        crate::roots::revision(&row, expected)?;
        let mut policies: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT policy FROM entries WHERE root_id=$1 AND policy IS NOT NULL",
        )
        .bind(root.as_str())
        .fetch_all(&mut *tx)
        .await?;
        policies.push(row.get("default_policy"));
        for value in policies {
            let p: RetentionPolicy = serde_json::from_value(value)?;
            require(
                p.keep_versions.get() >= min.get()
                    && p.keep_versions.get() <= max.get()
                    && (allow_relaxed || p.mode == RetentionMode::Strict)
                    && p.min_superseded_days <= max_days,
                ErrorCode::InvalidRequest,
            )?;
        }
        sqlx::query("UPDATE roots SET min_versions=$2,max_versions=$3,allow_relaxed=$4,max_superseded_days=$5,revision=$6 WHERE id=$1").bind(root.as_str()).bind(min.get() as i64).bind(max.get() as i64).bind(allow_relaxed).bind(max_days.get() as i64).bind(id()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn policy(mode: RetentionMode, keep: u64, days: u64) -> RetentionPolicy {
        RetentionPolicy {
            mode,
            keep_versions: keep.try_into().unwrap(),
            min_superseded_days: days.try_into().unwrap(),
        }
    }
    #[test]
    fn latest_and_commit_order_protection() {
        for keep in [1, 3] {
            let strict = policy(RetentionMode::Strict, keep, 0);
            let relaxed = policy(RetentionMode::Relaxed, keep, 0);
            for ordinal in 0..5 {
                // Without a floor, age (even unknown) never matters.
                for age in [None, Some(Duration::ZERO), Some(Duration::MAX)] {
                    assert_eq!(protected(&strict, ordinal, age), ordinal < keep);
                    assert_eq!(protected(&relaxed, ordinal, age), ordinal == 0);
                    assert_eq!(rotatable(&strict, ordinal, age), ordinal >= keep);
                    assert_eq!(rotatable(&relaxed, ordinal, age), ordinal >= keep);
                    assert!(!floor_protected(&strict, ordinal, age));
                }
            }
        }
    }
    #[test]
    fn floor_boundaries_are_whole_db_clock_days() {
        let day = Duration::from_secs(86_400);
        let just_before = Some(7 * day - Duration::from_secs(1));
        let elapsed = Some(7 * day);
        for mode in [RetentionMode::Strict, RetentionMode::Relaxed] {
            let p = policy(mode.clone(), 1, 7);
            assert!(floor_protected(&p, 1, just_before));
            assert!(protected(&p, 1, just_before));
            assert!(!rotatable(&p, 1, just_before));
            assert!(!floor_protected(&p, 1, elapsed));
            assert!(!protected(&p, 1, elapsed));
            assert!(rotatable(&p, 1, elapsed));
            // Unknown supersession time is protected while a floor exists.
            assert!(floor_protected(&p, 3, None));
            assert!(!rotatable(&p, 3, None));
            // Latest is protected by the count rule, never by the floor.
            assert!(!floor_protected(&p, 0, None));
            assert!(protected(&p, 0, Some(Duration::MAX)));
            assert!(!rotatable(&p, 0, Some(Duration::MAX)));
        }
        let strict = policy(RetentionMode::Strict, 3, 7);
        // Inside keep-N the count rule protects regardless of the floor.
        assert!(protected(&strict, 2, elapsed));
        assert!(!rotatable(&strict, 2, elapsed));
        assert!(rotatable(&strict, 3, elapsed));
        let relaxed = policy(RetentionMode::Relaxed, 3, 7);
        // Relaxed history inside keep-N is admission-eligible once the floor elapses.
        assert!(protected(&relaxed, 2, just_before));
        assert!(!protected(&relaxed, 2, elapsed));
        assert!(!rotatable(&relaxed, 2, elapsed));
        assert_eq!(age(Some(-5.0)), Some(Duration::ZERO));
        assert_eq!(age(None), None);
    }
}
