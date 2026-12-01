use axum::{
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use mongodb::Client;
use orderrecon::{
    gatekeeper::GatekeeperAuthorizer,
    routes::{AppState, create_router},
    security::SecurityState,
};
use std::error::Error;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tower::ServiceExt;

async fn mock_gatekeeper(
    status: u16,
    body: &'static str,
) -> Result<(String, tokio::task::JoinHandle<()>), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;

    let task = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };

        let mut request = vec![0_u8; 8192];
        if stream.read(&mut request).await.is_err() {
            return;
        }

        let response = format!(
            "HTTP/1.1 {status} Test\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{}",
            body.len(),
            body
        );

        let _ = stream.write_all(response.as_bytes()).await;
    });

    Ok((format!("http://{address}"), task))
}

async fn security_test_app_with_gatekeeper(
    gatekeeper_url: String,
) -> Result<axum::Router, Box<dyn Error>> {
    let client = Client::with_uri_str("mongodb://127.0.0.1:27017").await?;
    let database = client.database("orderrecon_security_test");
    let authorizer = GatekeeperAuthorizer::new(gatekeeper_url)?;

    Ok(create_router(
        AppState { database },
        SecurityState {
            authorizer,
            hookrelay_shared_secret: "test-only-hookrelay-secret".to_string(),
        },
    ))
}

async fn security_test_app() -> Result<axum::Router, Box<dyn Error>> {
    // Creating the client does not ping MongoDB. These tests must reject
    // unauthorized requests before any business handler accesses the database.
    let client = Client::with_uri_str("mongodb://127.0.0.1:27017").await?;
    let database = client.database("orderrecon_security_test");

    let authorizer = GatekeeperAuthorizer::new("http://127.0.0.1:1")?;

    Ok(create_router(
        AppState { database },
        SecurityState {
            authorizer,
            hookrelay_shared_secret: "test-only-hookrelay-secret".to_string(),
        },
    ))
}

#[tokio::test]
async fn protected_orders_route_rejects_missing_bearer_token() -> Result<(), Box<dyn Error>> {
    let app = security_test_app().await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/orders")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn hookrelay_rejects_missing_shared_secret() -> Result<(), Box<dyn Error>> {
    let app = security_test_app().await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks/hookrelay")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn hookrelay_rejects_incorrect_shared_secret() -> Result<(), Box<dyn Error>> {
    let app = security_test_app().await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/webhooks/hookrelay")
                .header("x-hookrelay-secret", "incorrect-secret")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn unknown_path_preserves_not_found_behavior() -> Result<(), Box<dyn Error>> {
    let app = security_test_app().await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/definitely-not-a-route")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn unsupported_method_preserves_method_not_allowed_behavior() -> Result<(), Box<dyn Error>> {
    let app = security_test_app().await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/v1/orders")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    Ok(())
}

#[tokio::test]
async fn gatekeeper_permission_denial_returns_forbidden() -> Result<(), Box<dyn Error>> {
    let (url, server) = mock_gatekeeper(403, r#"{"error":"permission_denied"}"#).await?;
    let app = security_test_app_with_gatekeeper(url).await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/orders")
                .header(AUTHORIZATION, "Bearer integration-test-token")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    server.await?;
    Ok(())
}

#[tokio::test]
async fn gatekeeper_outage_returns_service_unavailable() -> Result<(), Box<dyn Error>> {
    let (url, server) = mock_gatekeeper(500, r#"{"error":"internal_error"}"#).await?;
    let app = security_test_app_with_gatekeeper(url).await?;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/orders")
                .header(AUTHORIZATION, "Bearer integration-test-token")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    server.await?;
    Ok(())
}
