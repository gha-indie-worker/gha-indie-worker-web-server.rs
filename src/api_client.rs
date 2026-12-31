//! Read-only client for the IndieBuild API server.
#![forbid(unsafe_code)]

use std::time::Duration;

use crate::error::WebError;

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApiStatus {
    NotConfigured,
    Unavailable,
    Connected { resource: String },
}

#[derive(serde::Deserialize)]
struct Catalog {
    resource: String,
}

#[derive(Clone, Debug)]
pub struct ApiClient {
    catalog: Option<reqwest::Url>,
    http: reqwest::Client,
}

impl ApiClient {
    pub fn new(base: Option<&str>) -> Result<Self, WebError> {
        let invalid = || WebError::InvalidConfiguration("GHA_INDIE_WORKER_API_HTTP_BASE");
        let catalog = base
            .map(|value| {
                reqwest::Url::parse(value.trim())
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https"))
                    .filter(|url| url.username().is_empty() && url.password().is_none())
                    .and_then(|url| url.join("/v1/catalog").ok())
                    .ok_or_else(invalid)
            })
            .transpose()?;
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| WebError::Unavailable)?;
        Ok(Self { catalog, http })
    }

    /// Reports what the API answered. Failures are a visible state, never an error page.
    pub async fn status(&self) -> ApiStatus {
        match &self.catalog {
            None => ApiStatus::NotConfigured,
            Some(url) => {
                self.fetch_catalog(url.clone())
                    .await
                    .map_or(ApiStatus::Unavailable, |catalog| ApiStatus::Connected {
                        resource: catalog.resource,
                    })
            }
        }
    }

    async fn fetch_catalog(&self, url: reqwest::Url) -> Option<Catalog> {
        let mut response = self
            .http
            .get(url)
            .send()
            .await
            .ok()
            .filter(|response| response.status().is_success())?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Router};

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}")
    }

    async fn status_of(base: &str) -> ApiStatus {
        ApiClient::new(Some(base))
            .expect("valid base")
            .status()
            .await
    }

    #[tokio::test]
    async fn catalog_response_is_reported_as_connected() {
        let base = serve(Router::new().route(
            "/v1/catalog",
            get(|| async { r#"{"resource":"WorkerLease"}"# }),
        ))
        .await;
        assert_eq!(
            status_of(&base).await,
            ApiStatus::Connected {
                resource: "WorkerLease".into()
            }
        );
    }

    #[tokio::test]
    async fn errors_malformed_and_oversized_responses_are_unavailable() {
        let failing = serve(Router::new().route(
            "/v1/catalog",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        ))
        .await;
        let malformed =
            serve(Router::new().route("/v1/catalog", get(|| async { "not json" }))).await;
        let oversized = serve(Router::new().route(
            "/v1/catalog",
            get(|| async { format!(r#"{{"resource":"{}"}}"#, "x".repeat(MAX_RESPONSE_BYTES)) }),
        ))
        .await;
        for base in [failing, malformed, oversized] {
            assert_eq!(status_of(&base).await, ApiStatus::Unavailable);
        }
    }

    #[tokio::test]
    async fn missing_base_is_not_configured() {
        let client = ApiClient::new(None).expect("client");
        assert_eq!(client.status().await, ApiStatus::NotConfigured);
    }

    #[test]
    fn unsafe_bases_are_rejected_without_echoing_them() {
        for base in ["", "ftp://api.invalid", "http://user:secret@api.invalid"] {
            let error = ApiClient::new(Some(base)).expect_err("unsafe base");
            assert!(!error.to_string().contains("secret"));
        }
    }
}
