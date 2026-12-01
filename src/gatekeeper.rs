use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use serde_json::Value;

const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct GatekeeperAuthorizer {
    client: reqwest::Client,
    base_url: String,
}

impl GatekeeperAuthorizer {
    pub fn new(base_url: impl Into<String>) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .timeout(AUTHORIZATION_TIMEOUT)
            .build()?;

        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
        })
    }

    pub async fn authorize(&self, headers: &HeaderMap, permission: &str) -> Result<(), StatusCode> {
        let authorization = headers
            .get(AUTHORIZATION)
            .filter(|value| {
                value.to_str().is_ok_and(|value| {
                    value
                        .strip_prefix("Bearer ")
                        .is_some_and(|token| !token.trim().is_empty())
                })
            })
            .cloned()
            .ok_or(StatusCode::UNAUTHORIZED)?;

        let response = self
            .client
            .post(format!("{}/api/auth/authorize", self.base_url))
            .header(AUTHORIZATION, authorization)
            .json(&serde_json::json!({ "permission": permission }))
            .send()
            .await
            .map_err(|error| {
                tracing::warn!("Gatekeeper authorization request failed: {error}");
                StatusCode::SERVICE_UNAVAILABLE
            })?;

        match response.status() {
            StatusCode::UNAUTHORIZED => Err(StatusCode::UNAUTHORIZED),
            StatusCode::FORBIDDEN => Err(StatusCode::FORBIDDEN),
            status if !status.is_success() => {
                tracing::warn!(
                    status = %status,
                    "Gatekeeper returned an unsuccessful authorization response"
                );
                Err(StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => {
                let body: Value = response.json().await.map_err(|error| {
                    tracing::warn!("Invalid Gatekeeper authorization response: {error}");
                    StatusCode::SERVICE_UNAVAILABLE
                })?;

                if body.get("allowed").and_then(Value::as_bool) == Some(true) {
                    Ok(())
                } else {
                    Err(StatusCode::FORBIDDEN)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn mock_gatekeeper(
        status: u16,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 8192];

            let _ = stream.read(&mut request).await.unwrap();

            let response = format!(
                "HTTP/1.1 {status} Test\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                body.len(),
                body
            );

            stream.write_all(response.as_bytes()).await.unwrap();
        });

        (format!("http://{address}"), task)
    }

    fn bearer_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer test-token"));
        headers
    }

    #[tokio::test]
    async fn rejects_missing_bearer_token_without_calling_gatekeeper() {
        let client = GatekeeperAuthorizer::new("http://127.0.0.1:1").unwrap();

        let result = client.authorize(&HeaderMap::new(), "orders.read").await;

        assert_eq!(result, Err(StatusCode::UNAUTHORIZED));
    }

    #[tokio::test]
    async fn accepts_explicit_gatekeeper_allow_response() {
        let (url, server) = mock_gatekeeper(200, r#"{"allowed":true}"#).await;
        let client = GatekeeperAuthorizer::new(url).unwrap();

        assert_eq!(
            client.authorize(&bearer_headers(), "orders.read").await,
            Ok(())
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn maps_gatekeeper_authentication_denial() {
        let (url, server) = mock_gatekeeper(401, r#"{"error":"unauthorized"}"#).await;
        let client = GatekeeperAuthorizer::new(url).unwrap();

        assert_eq!(
            client.authorize(&bearer_headers(), "orders.read").await,
            Err(StatusCode::UNAUTHORIZED)
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn maps_gatekeeper_permission_denial() {
        let (url, server) = mock_gatekeeper(403, r#"{"error":"permission_denied"}"#).await;
        let client = GatekeeperAuthorizer::new(url).unwrap();

        assert_eq!(
            client.authorize(&bearer_headers(), "orders.read").await,
            Err(StatusCode::FORBIDDEN)
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn fails_closed_when_gatekeeper_returns_server_error() {
        let (url, server) = mock_gatekeeper(500, r#"{"error":"internal_error"}"#).await;
        let client = GatekeeperAuthorizer::new(url).unwrap();

        assert_eq!(
            client.authorize(&bearer_headers(), "orders.read").await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_success_response_without_explicit_allow() {
        let (url, server) = mock_gatekeeper(200, r#"{"message":"Permission granted."}"#).await;
        let client = GatekeeperAuthorizer::new(url).unwrap();

        assert_eq!(
            client.authorize(&bearer_headers(), "orders.read").await,
            Err(StatusCode::FORBIDDEN)
        );

        server.await.unwrap();
    }
}
