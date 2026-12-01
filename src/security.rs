use axum::{
    Json,
    extract::{Request, State},
    http::{Method, StatusCode, header::HeaderName},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::gatekeeper::GatekeeperAuthorizer;

const HOOKRELAY_SECRET_HEADER: HeaderName = HeaderName::from_static("x-hookrelay-secret");

#[derive(Clone)]
pub struct SecurityState {
    pub authorizer: GatekeeperAuthorizer,
    pub hookrelay_shared_secret: String,
}

#[derive(Debug, PartialEq, Eq)]
enum RoutePolicy {
    Public,
    Permission(&'static str),
    HookRelay,
    Unmapped,
}

fn route_policy(method: &Method, path: &str) -> RoutePolicy {
    match (method, path) {
        (&Method::GET, "/api/v1/health") => RoutePolicy::Public,

        (&Method::POST, "/api/v1/webhooks/hookrelay") => RoutePolicy::HookRelay,

        (&Method::GET, "/api/v1/orders") | (&Method::GET, "/api/v1/orders/{order_ref}") => {
            RoutePolicy::Permission("orders.read")
        }
        (&Method::POST, "/api/v1/orders") => RoutePolicy::Permission("orders.create"),

        (&Method::GET, "/api/v1/payments") => RoutePolicy::Permission("payments.read"),
        (&Method::POST, "/api/v1/payments/import") => RoutePolicy::Permission("payments.import"),

        (&Method::GET, "/api/v1/reconciliation-runs")
        | (&Method::GET, "/api/v1/reconciliation-runs/{id}") => {
            RoutePolicy::Permission("reconciliation.read")
        }
        (&Method::POST, "/api/v1/reconciliation-runs") => {
            RoutePolicy::Permission("reconciliation.execute")
        }

        (&Method::GET, "/api/v1/discrepancies") | (&Method::GET, "/api/v1/discrepancies/{id}") => {
            RoutePolicy::Permission("discrepancies.read")
        }
        (&Method::PATCH, "/api/v1/discrepancies/{id}/resolution") => {
            RoutePolicy::Permission("discrepancies.resolve")
        }

        (&Method::GET, "/api/v1/reports/reconciliation") => RoutePolicy::Permission("reports.read"),

        _ => RoutePolicy::Unmapped,
    }
}

fn path_matches_route_pattern(pattern: &str, path: &str) -> bool {
    let expected: Vec<_> = pattern.trim_matches('/').split('/').collect();
    let actual: Vec<_> = path.trim_matches('/').split('/').collect();

    expected.len() == actual.len()
        && expected
            .iter()
            .zip(actual.iter())
            .all(|(expected, actual)| {
                expected.starts_with('{') && expected.ends_with('}') || expected == actual
            })
}

fn is_registered_route_path(path: &str) -> bool {
    const EXACT_PATHS: &[&str] = &[
        "/api/v1/health",
        "/api/v1/webhooks/hookrelay",
        "/api/v1/orders",
        "/api/v1/payments",
        "/api/v1/payments/import",
        "/api/v1/reconciliation-runs",
        "/api/v1/discrepancies",
        "/api/v1/reports/reconciliation",
    ];

    EXACT_PATHS.contains(&path)
        || [
            "/api/v1/orders/{order_ref}",
            "/api/v1/reconciliation-runs/{id}",
            "/api/v1/discrepancies/{id}",
            "/api/v1/discrepancies/{id}/resolution",
        ]
        .iter()
        .any(|pattern| path_matches_route_pattern(pattern, path))
}

fn policy_for_request(method: &Method, path: &str) -> RoutePolicy {
    // Resolve parameterized paths without changing the actual request URI.
    for pattern in [
        "/api/v1/orders/{order_ref}",
        "/api/v1/reconciliation-runs/{id}",
        "/api/v1/discrepancies/{id}",
        "/api/v1/discrepancies/{id}/resolution",
    ] {
        if path_matches_route_pattern(pattern, path) {
            return route_policy(method, pattern);
        }
    }

    route_policy(method, path)
}

pub async fn enforce_security(
    State(security): State<SecurityState>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();

    match policy_for_request(&method, &path) {
        RoutePolicy::Public => next.run(request).await,

        RoutePolicy::HookRelay => {
            let supplied_secret = request
                .headers()
                .get(&HOOKRELAY_SECRET_HEADER)
                .and_then(|value| value.to_str().ok());

            if supplied_secret == Some(security.hookrelay_shared_secret.as_str()) {
                next.run(request).await
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "error": {
                            "code": "UNAUTHORIZED",
                            "message": "A valid HookRelay secret is required."
                        }
                    })),
                )
                    .into_response()
            }
        }

        RoutePolicy::Permission(permission) => {
            match security
                .authorizer
                .authorize(request.headers(), permission)
                .await
            {
                Ok(()) => next.run(request).await,
                Err(status) => {
                    let (code, message) = match status {
                        StatusCode::UNAUTHORIZED => {
                            ("UNAUTHORIZED", "A valid bearer token is required.")
                        }
                        StatusCode::FORBIDDEN => (
                            "PERMISSION_DENIED",
                            "You do not have permission to perform this action.",
                        ),
                        _ => (
                            "AUTHORIZATION_UNAVAILABLE",
                            "Authorization is temporarily unavailable.",
                        ),
                    };

                    (
                        status,
                        Json(json!({
                            "error": {
                                "code": code,
                                "message": message
                            }
                        })),
                    )
                        .into_response()
                }
            }
        }

        RoutePolicy::Unmapped if is_registered_route_path(&path) => {
            // The path exists, but this HTTP method has no security policy.
            // Delegate to Axum so it can return its normal 405 response.
            next.run(request).await
        }

        RoutePolicy::Unmapped => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": {
                    "code": "SECURITY_POLICY_MISSING",
                    "message": "No security policy is configured for this endpoint."
                }
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigns_read_permission_to_order_get_routes() {
        assert_eq!(
            policy_for_request(&Method::GET, "/api/v1/orders"),
            RoutePolicy::Permission("orders.read")
        );

        assert_eq!(
            policy_for_request(&Method::GET, "/api/v1/orders/ORD-1001"),
            RoutePolicy::Permission("orders.read")
        );
    }

    #[test]
    fn distinguishes_order_read_and_create_permissions() {
        assert_eq!(
            policy_for_request(&Method::POST, "/api/v1/orders"),
            RoutePolicy::Permission("orders.create")
        );
    }

    #[test]
    fn assigns_permissions_to_other_api_routes() {
        assert_eq!(
            policy_for_request(&Method::POST, "/api/v1/payments/import"),
            RoutePolicy::Permission("payments.import")
        );

        assert_eq!(
            policy_for_request(&Method::POST, "/api/v1/reconciliation-runs"),
            RoutePolicy::Permission("reconciliation.execute")
        );

        assert_eq!(
            policy_for_request(
                &Method::PATCH,
                "/api/v1/discrepancies/507f1f77bcf86cd799439011/resolution"
            ),
            RoutePolicy::Permission("discrepancies.resolve")
        );

        assert_eq!(
            policy_for_request(&Method::GET, "/api/v1/reports/reconciliation"),
            RoutePolicy::Permission("reports.read")
        );
    }

    #[test]
    fn keeps_health_public_and_hookrelay_separate() {
        assert_eq!(
            policy_for_request(&Method::GET, "/api/v1/health"),
            RoutePolicy::Public
        );

        assert_eq!(
            policy_for_request(&Method::POST, "/api/v1/webhooks/hookrelay"),
            RoutePolicy::HookRelay
        );
    }

    #[test]
    fn every_registered_route_has_an_explicit_policy() {
        let cases = [
            (&Method::GET, "/api/v1/health", RoutePolicy::Public),
            (
                &Method::POST,
                "/api/v1/webhooks/hookrelay",
                RoutePolicy::HookRelay,
            ),
            (
                &Method::GET,
                "/api/v1/orders",
                RoutePolicy::Permission("orders.read"),
            ),
            (
                &Method::POST,
                "/api/v1/orders",
                RoutePolicy::Permission("orders.create"),
            ),
            (
                &Method::GET,
                "/api/v1/orders/ORD-1001",
                RoutePolicy::Permission("orders.read"),
            ),
            (
                &Method::GET,
                "/api/v1/payments",
                RoutePolicy::Permission("payments.read"),
            ),
            (
                &Method::POST,
                "/api/v1/payments/import",
                RoutePolicy::Permission("payments.import"),
            ),
            (
                &Method::GET,
                "/api/v1/reconciliation-runs",
                RoutePolicy::Permission("reconciliation.read"),
            ),
            (
                &Method::GET,
                "/api/v1/reconciliation-runs/run-123",
                RoutePolicy::Permission("reconciliation.read"),
            ),
            (
                &Method::POST,
                "/api/v1/reconciliation-runs",
                RoutePolicy::Permission("reconciliation.execute"),
            ),
            (
                &Method::GET,
                "/api/v1/discrepancies",
                RoutePolicy::Permission("discrepancies.read"),
            ),
            (
                &Method::GET,
                "/api/v1/discrepancies/disc-123",
                RoutePolicy::Permission("discrepancies.read"),
            ),
            (
                &Method::PATCH,
                "/api/v1/discrepancies/disc-123/resolution",
                RoutePolicy::Permission("discrepancies.resolve"),
            ),
            (
                &Method::GET,
                "/api/v1/reports/reconciliation",
                RoutePolicy::Permission("reports.read"),
            ),
        ];

        assert_eq!(cases.len(), 14);

        for (method, path, expected) in cases {
            assert_eq!(
                policy_for_request(method, path),
                expected,
                "Unexpected security policy for {method} {path}"
            );
        }
    }

    #[test]
    fn flags_unmapped_methods_and_paths() {
        assert_eq!(
            policy_for_request(&Method::DELETE, "/api/v1/orders"),
            RoutePolicy::Unmapped
        );

        assert_eq!(
            policy_for_request(&Method::GET, "/api/v1/not-a-route"),
            RoutePolicy::Unmapped
        );
    }
}
