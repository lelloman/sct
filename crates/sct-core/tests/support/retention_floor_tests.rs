use super::*;

fn floor(days: u64) -> RetentionPolicy {
    RetentionPolicy {
        mode: RetentionMode::Strict,
        keep_versions: 1.try_into().unwrap(),
        min_superseded_days: days.try_into().unwrap(),
    }
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn retention_floor_is_refused_until_enforced_and_bound_is_stored() {
    let (w, a, _) = setup().await;
    let mut req = request(a.principal_id(), "/floor-gate", 4000);
    req.default_policy = floor(7);
    assert_eq!(
        w.create_root(&a, &req).await.unwrap_err().0,
        ErrorCode::UnsupportedOperation
    );
    let r = root(&w, &a, "/floor-gate", 4000).await;
    let scope = PolicyScope::Root {
        root_id: r.id.clone(),
    };
    let current = w.effective_policy(&a, &scope).await.unwrap();
    assert_eq!(current.policy, floor(0));
    assert_eq!(
        w.set_policy(
            &a,
            &SetPolicyRequest {
                scope: scope.clone(),
                expected_revision: current.revision.clone(),
                expected_scope_revision: r.revision.clone(),
                policy: floor(7),
                versioning: VersioningMode::IndependentFiles,
            },
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::UnsupportedOperation
    );
    let change = PolicyChange::Set {
        scope,
        expected_policy_revision: current.revision,
        policy: floor(7),
    };
    assert_eq!(
        w.preview_change(
            &a,
            &r.id,
            &PreviewChangeRequest {
                expected_root_revision: r.revision.clone(),
                change,
            },
        )
        .await
        .unwrap_err()
        .0,
        ErrorCode::UnsupportedOperation
    );
    assert_eq!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .max_superseded_days,
        RetentionDays::MAX
    );
    w.set_policy_constraints(
        &a,
        &r.id,
        &PolicyConstraintsRequest {
            expected_revision: r.revision.clone(),
            min_versions: 1.try_into().unwrap(),
            max_versions: 5.try_into().unwrap(),
            allow_relaxed: true,
            max_superseded_days: 30.try_into().unwrap(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        w.root_management(&a, &r.id)
            .await
            .unwrap()
            .max_superseded_days
            .get(),
        30
    );
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn sql_floor_helper_agrees_with_policy_at_day_boundaries() {
    let (_, _, db) = setup().await;
    for days in [0u64, 1, 7] {
        let p = floor(days);
        for offset in [None, Some(0), Some(1), Some(days * 86_400)]
            .into_iter()
            .chain((days > 0).then(|| Some(days * 86_400 - 1)))
        {
            let (elapsed, age): (bool, Option<f64>) = sqlx::query_as("SELECT retention_floor_elapsed(t,$1),extract(epoch FROM clock_timestamp()-t)::float8 FROM (SELECT clock_timestamp()-make_interval(secs=>$2::float8) t) x WHERE $2 IS NOT NULL UNION ALL SELECT retention_floor_elapsed(NULL,$1),NULL WHERE $2 IS NULL")
                .bind(days as i64)
                .bind(offset.map(|o| o as f64))
                .fetch_one(&db)
                .await
                .unwrap();
            let age = age.map(|s| std::time::Duration::from_secs_f64(s.max(0.0)));
            assert_eq!(
                elapsed,
                !sct_core::policy::floor_protected(&p, 1, age),
                "days {days} offset {offset:?}"
            );
        }
    }
}
