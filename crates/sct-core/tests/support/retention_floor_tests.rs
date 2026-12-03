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
