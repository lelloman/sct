mod support;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL; run scripts/test-integration"]
async fn lease_excludes_second_writer_and_fences_expired_owner() {
    let (catalog, pool) = support::database().await;
    let first = catalog.acquire_writer().await.unwrap();
    assert!(first.ready().await);
    assert!(catalog.acquire_writer().await.is_err());
    sqlx::query("UPDATE server_lease SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!first.ready().await);
    assert!(first.renew().await.is_err());
    let second = catalog.acquire_writer().await.unwrap();
    assert!(!first.ready().await);
    first.release().await.unwrap();
    assert!(second.ready().await);
    second.release().await.unwrap();
    assert!(catalog.acquire_writer().await.is_ok());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL; run scripts/test-integration"]
async fn open_transactions_do_not_block_renewal_but_block_takeover() {
    use std::time::Duration;
    let (catalog, pool) = support::database().await;
    let first = catalog.acquire_writer().await.unwrap();
    let held = first.held_transaction().await.unwrap();
    // A long fenced transaction must not delay renewal: with a SHARE lock on
    // the lease row, renewal waited for it and the lease expired.
    tokio::time::timeout(Duration::from_secs(5), first.renew())
        .await
        .expect("renewal waited for an open transaction")
        .unwrap();
    // Nor must it let an expired lease be taken over before it finishes.
    sqlx::query("UPDATE server_lease SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let takeover = tokio::spawn({
        let catalog = catalog.clone();
        async move { catalog.acquire_writer().await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !takeover.is_finished(),
        "takeover did not wait for the open transaction"
    );
    held.commit().await.unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), takeover)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(first.renew().await.is_err());
    assert!(second.ready().await);
}
