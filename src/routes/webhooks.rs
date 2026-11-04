use axum::{Json, extract::State, http::StatusCode};
use mongodb::bson::{DateTime, doc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::AppState;
use crate::models::order::{Order, OrderStatus};

#[derive(Debug, Deserialize)]
pub struct HookRelayEnvelope {
    event_id: i64,
    event_type: String,
    payload: HookRelayOrderPayload,
}

#[derive(Debug, Deserialize)]
pub struct HookRelayOrderPayload {
    order_ref: String,
    amount_minor: i64,
    currency: String,
    status: Option<OrderStatus>,
}

fn error_response(status: StatusCode, code: &str, message: &str) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message
            }
        })),
    )
}

pub async fn receive_hookrelay_event(
    State(state): State<AppState>,
    Json(input): Json<HookRelayEnvelope>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if input.event_id <= 0 {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            "event_id must be a positive integer.",
        ));
    }

    if input.event_type != "order.created" {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "UNSUPPORTED_EVENT",
            "Only order.created events are supported.",
        ));
    }

    let order_ref = input.payload.order_ref.trim().to_string();
    let currency = input.payload.currency.trim().to_ascii_uppercase();

    if order_ref.is_empty() || order_ref.len() > 100 {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            "order_ref must contain between 1 and 100 characters.",
        ));
    }

    if input.payload.amount_minor <= 0 {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            "amount_minor must be a positive integer.",
        ));
    }

    if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            "currency must be a three-letter code, such as PHP or USD.",
        ));
    }

    let status = input.payload.status.unwrap_or(OrderStatus::Placed);

    let event_collection = state
        .database
        .collection::<mongodb::bson::Document>("processed_events");

    let event_filter = doc! {
        "source": "hookrelay",
        "event_id": input.event_id
    };

    let event_document = doc! {
        "source": "hookrelay",
        "event_id": input.event_id,
        "event_type": &input.event_type,
        "order_ref": &order_ref,
        "amount_minor": input.payload.amount_minor,
        "currency": &currency,
        "status": match &status {
            OrderStatus::Placed => "placed",
            OrderStatus::Fulfilled => "fulfilled",
            OrderStatus::Cancelled => "cancelled",
        },
        "state": "processing",
        "created_at": DateTime::now(),
    };

    match event_collection.insert_one(event_document).await {
        Ok(_) => {}
        Err(error) if error.to_string().contains("E11000") => {
            let existing = event_collection
                .find_one(event_filter.clone())
                .await
                .map_err(|error| {
                    tracing::error!("Failed to retrieve processed event: {error}");
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "INTERNAL_ERROR",
                        "The event could not be retrieved.",
                    )
                })?;

            let Some(existing) = existing else {
                return Err(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL_ERROR",
                    "The existing event could not be retrieved.",
                ));
            };

            let incoming_status = match &status {
                OrderStatus::Placed => "placed",
                OrderStatus::Fulfilled => "fulfilled",
                OrderStatus::Cancelled => "cancelled",
            };

            let same_payload = existing.get_str("event_type").ok()
                == Some(input.event_type.as_str())
                && existing.get_str("order_ref").ok() == Some(order_ref.as_str())
                && existing.get_i64("amount_minor").ok() == Some(input.payload.amount_minor)
                && existing.get_str("currency").ok() == Some(currency.as_str())
                && existing.get_str("status").ok() == Some(incoming_status);

            if !same_payload {
                return Err(error_response(
                    StatusCode::CONFLICT,
                    "EVENT_ID_CONFLICT",
                    "This event ID has already been used with different order details.",
                ));
            }

            if existing.get_str("state").ok() == Some("processed") {
                return Ok((
                    StatusCode::OK,
                    Json(json!({
                        "status": "processed",
                        "idempotent_replay": true,
                        "event_id": input.event_id,
                        "order_ref": order_ref
                    })),
                ));
            }
        }
        Err(error) => {
            tracing::error!("Failed to record HookRelay event: {error}");
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "The event could not be recorded.",
            ));
        }
    }

    let orders = state.database.collection::<Order>("orders");

    let order = Order {
        id: None,
        order_ref: order_ref.clone(),
        amount_minor: input.payload.amount_minor,
        currency: currency.clone(),
        status: status.clone(),
        created_at: DateTime::now(),
    };

    let created = match orders.insert_one(&order).await {
        Ok(_) => true,
        Err(error) if error.to_string().contains("E11000") => {
            let existing = orders
                .find_one(doc! { "order_ref": &order_ref })
                .await
                .map_err(|error| {
                    tracing::error!("Failed to check existing order: {error}");
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "INTERNAL_ERROR",
                        "The order could not be checked.",
                    )
                })?;

            let Some(existing) = existing else {
                return Err(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL_ERROR",
                    "The existing order could not be retrieved.",
                ));
            };

            let same_order = existing.amount_minor == order.amount_minor
                && existing.currency == order.currency
                && std::mem::discriminant(&existing.status)
                    == std::mem::discriminant(&order.status);

            if !same_order {
                return Err(error_response(
                    StatusCode::CONFLICT,
                    "ORDER_CONFLICT",
                    "An order with this order_ref already exists with different details.",
                ));
            }

            false
        }
        Err(error) => {
            tracing::error!("Failed to create order from HookRelay event: {error}");
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "The order could not be created.",
            ));
        }
    };

    event_collection
        .update_one(
            event_filter,
            doc! {
                "$set": {
                    "state": "processed",
                    "processed_at": DateTime::now()
                }
            },
        )
        .await
        .map_err(|error| {
            tracing::error!("Failed to mark HookRelay event as processed: {error}");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "The event could not be marked as processed.",
            )
        })?;

    let body = json!({
        "status": "processed",
        "idempotent_replay": !created,
        "event_id": input.event_id,
        "order_ref": order_ref
    });

    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(body),
    ))
}
