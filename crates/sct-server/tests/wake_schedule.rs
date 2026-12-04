#[path = "../../sct-core/tests/support/mod.rs"]
mod support;
use sct_client::{Client, Error, protocol::*};
use sct_core::backend::Registry;

fn code(error: Error) -> ErrorCode {
    match error {
        Error::Server(response) => response.code,
        other => panic!("expected a server error, got {other}"),
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn administrators_set_the_wake_window_that_any_principal_can_read() {
    let (catalog, _) = support::database().await;
    let writer = catalog.acquire_writer().await.unwrap();
    let token = writer.recover_administrator().await.unwrap();
    let admin_secret = token.secret.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = sct_server::api::App {
        writer: writer.clone(),
        registry: Registry::default(),
        oidc: None,
        public_url: origin.clone(),
        secure_cookies: false,
        transfer: None,
    };
    tokio::spawn(async move {
        simple_server::web::serve(
            listener,
            sct_server::application(app, "nonexistent".into()),
            simple_server::lifecycle::Shutdown::new(),
        )
        .await
        .unwrap();
    });
    let admin = Client::new(origin.parse().unwrap())
        .unwrap()
        .with_token(token.secret)
        .unwrap();
    admin.check_readiness().await.unwrap();

    // A new installation has no window: every request may wake the storage.
    let initial = admin.wake_schedule().await.unwrap();
    assert_eq!(initial.window, None);

    // A principal without grants (the storage gateway) can read, not change.
    let gateway = admin
        .create_principal(&CreatePrincipalRequest {
            id: "storage-gateway".parse().unwrap(),
        })
        .await
        .unwrap();
    let issued = admin.issue_credential(&gateway.id).await.unwrap();
    let gateway = Client::new(origin.parse().unwrap())
        .unwrap()
        .with_token(issued.secret)
        .unwrap();
    assert_eq!(gateway.wake_schedule().await.unwrap(), initial);

    let window = WakeWindow {
        start_minute_utc: 60.try_into().unwrap(),
        duration_minutes: 120.try_into().unwrap(),
    };
    let request = UpdateWakeScheduleRequest {
        expected_revision: initial.revision.clone(),
        window: Some(window.clone()),
    };
    assert_eq!(
        code(gateway.update_wake_schedule(&request).await.unwrap_err()),
        ErrorCode::Forbidden
    );

    let updated = admin.update_wake_schedule(&request).await.unwrap();
    assert_eq!(updated.window, Some(window));
    assert_ne!(updated.revision, initial.revision);
    assert_eq!(gateway.wake_schedule().await.unwrap(), updated);

    // A stale revision is refused; the stored schedule is unchanged.
    assert_eq!(
        code(admin.update_wake_schedule(&request).await.unwrap_err()),
        ErrorCode::RevisionConflict
    );
    assert_eq!(admin.wake_schedule().await.unwrap(), updated);

    // Removing the window restores wake-on-demand for everything.
    let cleared = admin
        .update_wake_schedule(&UpdateWakeScheduleRequest {
            expected_revision: updated.revision,
            window: None,
        })
        .await
        .unwrap();
    assert_eq!(cleared.window, None);

    // Malformed windows never reach the database.
    let raw = reqwest::Client::new()
        .put(format!("{origin}/api/v1/admin/wake-schedule"))
        .bearer_auth(&admin_secret)
        .json(&serde_json::json!({
            "expected_revision": cleared.revision.as_str(),
            "window": {"start_minute_utc": 1440, "duration_minutes": 60}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status(), 400);
}
