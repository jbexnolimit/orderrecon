use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use mongodb::{Client, Database, bson::doc};
use orderrecon::{
    database,
    routes::{AppState, create_test_router},
};
use serde_json::{Value, json};
use std::{env, error::Error};
use tower::ServiceExt;

async fn test_app() -> Result<axum::Router, Box<dyn Error>> {
    dotenvy::dotenv().ok();

    let test_db_name =
        env::var("ORDERRECON_TEST_DATABASE").expect("Set ORDERRECON_TEST_DATABASE=orderrecon_test");

    assert_eq!(test_db_name, "orderrecon_test");

    if let Ok(app_db_name) = env::var("MONGODB_DATABASE") {
        assert_ne!(test_db_name, app_db_name);
    }

    let uri = env::var("MONGODB_URI").unwrap_or_else(|_| "mongodb://127.0.0.1:27017".to_string());

    let client = Client::with_uri_str(&uri).await?;
    let database: Database = client.database(&test_db_name);

    database.run_command(doc! { "ping": 1 }).await?;
    database::ensure_indexes(&database).await?;

    Ok(create_test_router(AppState { database }))
}

async fn send_event(
    app: axum::Router,
    payload: Value,
) -> Result<(StatusCode, Value), Box<dyn Error>> {
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/webhooks/hookrelay")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&payload)?))?;

    let response = app.oneshot(request).await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: Value = serde_json::from_slice(&body)?;

    Ok((status, json))
}

fn event_id() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicI64 = AtomicI64::new(0);

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("System clock must be after UNIX epoch")
        .as_millis() as i64;

    timestamp * 1_000 + COUNTER.fetch_add(1, Ordering::Relaxed) % 1_000
}

fn order_ref() -> String {
    format!("HOOK-{}", mongodb::bson::oid::ObjectId::new())
}

fn event_payload(event_id: i64, order_ref: &str) -> Value {
    json!({
        "event_id": event_id,
        "event_type": "order.created",
        "payload": {
            "order_ref": order_ref,
            "amount_minor": 25000,
            "currency": "php",
            "status": "placed"
        }
    })
}

#[tokio::test]
async fn receives_order_created_event_and_creates_order() -> Result<(), Box<dyn Error>> {
    let app = test_app().await?;
    let id = event_id();
    let reference = order_ref();

    let (status, body) = send_event(app, event_payload(id, &reference)).await?;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["status"], "processed");
    assert_eq!(body["event_id"], id);
    assert_eq!(body["order_ref"], reference);
    assert_eq!(body["idempotent_replay"], false);

    Ok(())
}

#[tokio::test]
async fn repeated_event_is_idempotent() -> Result<(), Box<dyn Error>> {
    let app = test_app().await?;
    let id = event_id();
    let reference = order_ref();
    let payload = event_payload(id, &reference);

    let (first_status, _) = send_event(app.clone(), payload.clone()).await?;
    let (second_status, second_body) = send_event(app, payload).await?;

    assert_eq!(first_status, StatusCode::CREATED);
    assert_eq!(second_status, StatusCode::OK);
    assert_eq!(second_body["idempotent_replay"], true);

    Ok(())
}

#[tokio::test]
async fn reused_event_id_with_different_payload_is_rejected() -> Result<(), Box<dyn Error>> {
    let app = test_app().await?;
    let id = event_id();
    let reference = order_ref();

    let (first_status, _) = send_event(app.clone(), event_payload(id, &reference)).await?;

    let mut changed = event_payload(id, &reference);
    changed["payload"]["amount_minor"] = json!(99000);

    let (second_status, body) = send_event(app, changed).await?;

    assert_eq!(first_status, StatusCode::CREATED);
    assert_eq!(second_status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "EVENT_ID_CONFLICT");

    Ok(())
}

#[tokio::test]
async fn unsupported_event_type_is_rejected() -> Result<(), Box<dyn Error>> {
    let app = test_app().await?;
    let id = event_id();
    let reference = order_ref();

    let mut payload = event_payload(id, &reference);
    payload["event_type"] = json!("payment.received");

    let (status, body) = send_event(app, payload).await?;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "UNSUPPORTED_EVENT");

    Ok(())
}

#[tokio::test]
async fn existing_order_with_different_amount_is_rejected() -> Result<(), Box<dyn Error>> {
    let app = test_app().await?;
    let reference = order_ref();

    let (first_status, _) = send_event(app.clone(), event_payload(event_id(), &reference)).await?;

    let mut changed = event_payload(event_id(), &reference);
    changed["payload"]["amount_minor"] = json!(99000);

    let (second_status, body) = send_event(app, changed).await?;

    assert_eq!(first_status, StatusCode::CREATED);
    assert_eq!(second_status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "ORDER_CONFLICT");

    Ok(())
}
