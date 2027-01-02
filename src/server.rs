#![forbid(unsafe_code)]

use crate::api_client::ApiClient;
use crate::config::WebConfig;
use crate::error::WebError;
use crate::identity::{Denied, IdentityClient};
use crate::pages;
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Json, Router,
};
use std::io::Read;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackendCapability {
    DirectReadOnlyDatabase,
    StatelessHttp,
    DurableNats,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartupPlan {
    pub bind: String,
    pub capabilities: Vec<BackendCapability>,
}

pub fn startup_plan(config: &WebConfig) -> Result<StartupPlan, WebError> {
    let bind = non_empty("GHA_INDIE_WORKER_WEB_BIND", &config.bind)?;
    let optional_capabilities = [
        config.database_url.as_ref().map(|value| {
            (
                BackendCapability::DirectReadOnlyDatabase,
                "GHA_INDIE_WORKER_DATABASE_URL",
                value,
            )
        }),
        config.api_http_base.as_ref().map(|value| {
            (
                BackendCapability::StatelessHttp,
                "GHA_INDIE_WORKER_API_HTTP_BASE",
                value,
            )
        }),
        config.nats_url.as_ref().map(|value| {
            (
                BackendCapability::DurableNats,
                "GHA_INDIE_WORKER_NATS_URL",
                value,
            )
        }),
    ];
    let capabilities = optional_capabilities
        .into_iter()
        .flatten()
        .map(|(capability, field, value)| non_empty(field, value).map(|_| capability))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(StartupPlan { bind, capabilities })
}

fn non_empty(field: &'static str, value: &str) -> Result<String, WebError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(WebError::InvalidConfiguration(field));
    }
    Ok(value.to_owned())
}

#[derive(Clone)]
struct AppState {
    api: ApiClient,
    identity: IdentityClient,
}

fn refuse(denied: Denied) -> Response {
    match denied {
        Denied::SignedOut => Redirect::to("/login").into_response(),
        Denied::Unavailable => sign_in_unavailable(),
    }
}

async fn app_root(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match state.identity.require_person(&headers).await {
        Ok(()) => Redirect::to("/app/overview").into_response(),
        Err(denied) => refuse(denied),
    }
}

async fn app_section(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(section): Path<String>,
) -> Response {
    if let Err(denied) = state.identity.require_person(&headers).await {
        return refuse(denied);
    }
    (
        [(header::CACHE_CONTROL, "no-store, private")],
        Html(pages::dashboard::markup(
            &section,
            &state.api.status().await,
        )),
    )
        .into_response()
}

async fn auth_start(State(state): State<AppState>) -> Response {
    state
        .identity
        .sign_in()
        .map_or_else(sign_in_unavailable, |path| {
            Redirect::to(path).into_response()
        })
}

fn sign_in_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Html(
            "<!doctype html><html><body><h1>Sign-in is not available</h1><p>The login service is not set up for this site or does not answer. Nobody is let in without it.</p><a href=\"/login\">Back to sign in</a></body></html>"
                .to_string(),
        ),
    )
        .into_response()
}

/// The Cloudflare availability Worker requires this exact JSON shape.
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true, "service": "gha-indie-worker-web-server" }))
}

const MAX_STATUS_BYTES: u64 = 1024 * 1024;

fn read_status_file(path: &str) -> Option<String> {
    let mut body = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_STATUS_BYTES + 1)
        .read_to_string(&mut body)
        .ok()?;
    let valid = body.len() as u64 <= MAX_STATUS_BYTES
        && serde_json::from_str::<serde::de::IgnoredAny>(&body).is_ok();
    valid.then_some(body)
}

/// Recent CI runs for the status page. A missing, oversized or malformed file
/// is reported as unavailable, never as an empty list.
async fn runs(status_file: Option<String>) -> Response {
    let body = match status_file {
        Some(path) => tokio::task::spawn_blocking(move || read_status_file(&path))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let (status, body) = match body {
        Some(body) => (StatusCode::OK, body),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"error":"execution evidence unavailable"}"#.to_owned(),
        ),
    };
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

pub fn router(api: ApiClient, identity: IdentityClient, status_file: Option<String>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(pages::home::markup()) }))
        .route("/login", get(|| async { Html(pages::login::markup()) }))
        .route("/auth/start", get(auth_start))
        .route("/app", get(app_root))
        .route("/app/{section}", get(app_section))
        .route("/healthz", get(health))
        .route("/readyz", get(health))
        .route("/status", get(|| async { Html(pages::status::markup()) }))
        .route("/api/runs", get(move || runs(status_file.clone())))
        .with_state(AppState { api, identity })
}

pub async fn run(config: &WebConfig) -> Result<(), WebError> {
    let plan = startup_plan(config)?;
    let api = ApiClient::new(config.api_http_base.as_deref())?;
    let identity = IdentityClient::new(config)?;
    let listener = tokio::net::TcpListener::bind(&plan.bind).await?;
    println!("web Http endpoint {}", listener.local_addr()?);
    axum::serve(listener, router(api, identity, config.status_file.clone())).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::{Method, Request},
    };
    use std::collections::BTreeMap;
    use tower::ServiceExt;

    /// An identity check that uses a login service which knows only `test-token`.
    async fn identity() -> IdentityClient {
        let verify = |headers: HeaderMap| async move {
            let known = headers
                .get(header::AUTHORIZATION)
                .is_some_and(|value| value == "Bearer test-token");
            if known {
                (StatusCode::OK, [("x-auth-user-id", "9b2f")]).into_response()
            } else {
                StatusCode::UNAUTHORIZED.into_response()
            }
        };
        let login_service = Router::new().route("/auth/verify", get(verify));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, login_service).await });
        identity_with(&[("SHARED_AUTH_BASE", &base)])
    }

    fn identity_with(settings: &[(&str, &str)]) -> IdentityClient {
        let settings = settings
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        IdentityClient::new(&WebConfig::from_map(&settings)).expect("identity client")
    }

    #[test]
    fn startup_plan_derives_capabilities_without_retaining_the_database_url() {
        let config = WebConfig {
            bind: " 127.0.0.1:8081 ".into(),
            api_http_base: Some("http://api:8080".into()),
            database_url: Some("postgres://sensitive-value".into()),
            nats_url: Some("nats://worker:credential@nats.internal:4222".into()),
            ..WebConfig::from_map(&BTreeMap::new())
        };

        let plan = startup_plan(&config).expect("valid web startup plan");

        assert_eq!(
            plan,
            StartupPlan {
                bind: "127.0.0.1:8081".into(),
                capabilities: vec![
                    BackendCapability::DirectReadOnlyDatabase,
                    BackendCapability::StatelessHttp,
                    BackendCapability::DurableNats,
                ],
            }
        );
        assert!(!format!("{plan:?}").contains("sensitive-value"));
        assert!(!format!("{plan:?}").contains("credential"));
    }

    #[test]
    fn startup_plan_rejects_blank_optional_configuration() {
        let error = startup_plan(&WebConfig {
            api_http_base: Some("  ".into()),
            ..WebConfig::from_map(&BTreeMap::new())
        })
        .expect_err("blank API base must fail closed");

        assert!(matches!(
            error,
            WebError::InvalidConfiguration("GHA_INDIE_WORKER_API_HTTP_BASE")
        ));
    }

    async fn request(
        method: Method,
        path: &str,
        bearer: Option<&str>,
    ) -> (StatusCode, HeaderMap, String) {
        request_to(identity().await, method, path, bearer).await
    }

    async fn request_to(
        identity: IdentityClient,
        method: Method,
        path: &str,
        bearer: Option<&str>,
    ) -> (StatusCode, HeaderMap, String) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router(ApiClient::new(None).expect("client"), identity, None)
            .oneshot(builder.body(Body::empty()).expect("request"))
            .await
            .expect("router response");
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 256 * 1024)
            .await
            .expect("response body");
        (
            status,
            headers,
            String::from_utf8(body.to_vec()).expect("utf8 body"),
        )
    }

    #[tokio::test]
    async fn home_surface_is_html_and_has_login_entry() {
        let (status, headers, body) = request(Method::GET, "/", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .starts_with("text/html"));
        assert!(body.contains("IndieBuild"));
        assert!(body.contains("href=\"/login\""));
    }

    #[tokio::test]
    async fn recent_builds_stay_reachable_from_the_home_page() {
        let (_, _, home) = request(Method::GET, "/", None).await;
        assert!(home.contains("href=\"/status\""));

        let (status, _, body) = request(Method::GET, "/status", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Latest verification runs"));
        assert!(body.contains("fetch('/api/runs'"));
    }

    #[tokio::test]
    async fn signed_out_dashboard_redirects_to_login() {
        let (status, headers, _) = request(Method::GET, "/app/pipelines", None).await;
        assert!(status.is_redirection());
        assert_eq!(
            headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
            Some("/login")
        );
    }

    #[tokio::test]
    async fn bearer_identity_reaches_operational_dashboard() {
        let (status, headers, body) =
            request(Method::GET, "/app/pipelines", Some("test-token")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store, private");
        assert!(body.contains("Run attempt DAG"));
        assert!(body.contains("Infrastructure"));
        assert!(body.contains("Errors"));
        assert!(body.contains("Ecosystem"));
    }

    #[tokio::test]
    async fn a_made_up_token_does_not_open_the_dashboard() {
        for path in ["/app", "/app/pipelines"] {
            let (status, headers, body) = request(Method::GET, path, Some("made-up")).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            assert_eq!(headers[header::LOCATION], "/login");
            assert!(body.is_empty());
        }
    }

    #[tokio::test]
    async fn without_a_login_service_a_token_opens_nothing() {
        let (status, _, body) = request_to(
            identity_with(&[]),
            Method::GET,
            "/app/pipelines",
            Some("test-token"),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!body.contains("Run attempt DAG"));
    }

    #[tokio::test]
    async fn signing_in_starts_at_the_login_service_when_it_is_served_here() {
        let identity = identity_with(&[("GHA_INDIE_WORKER_SIGN_IN_PREFIX", "/shared-auth")]);
        let (status, headers, _) = request_to(identity, Method::GET, "/auth/start", None).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            headers[header::LOCATION],
            "/shared-auth/auth/browser/sign-in?return=/app/overview"
        );
    }

    #[tokio::test]
    async fn sign_in_is_unavailable_until_the_login_service_is_set_up() {
        let (login_status, _, login_body) = request(Method::GET, "/login", None).await;
        assert_eq!(login_status, StatusCode::OK);
        assert!(login_body.contains("Continue with IndieBuild"));

        let (start_status, _, start_body) = request(Method::GET, "/auth/start", None).await;
        assert_eq!(start_status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(start_body.contains("Sign-in is not available"));
    }

    #[tokio::test]
    async fn app_root_preserves_auth_boundary() {
        let (anonymous, anonymous_headers, _) = request(Method::GET, "/app", None).await;
        assert!(anonymous.is_redirection());
        assert_eq!(
            anonymous_headers
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/login")
        );

        let (authenticated, authenticated_headers, _) =
            request(Method::GET, "/app", Some("test-token")).await;
        assert!(authenticated.is_redirection());
        assert_eq!(
            authenticated_headers
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/app/overview")
        );
    }

    #[tokio::test]
    async fn health_and_ready_match_the_availability_worker_contract() {
        for path in ["/healthz", "/readyz"] {
            let (status, _, body) = request(Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK);
            let payload: serde_json::Value = serde_json::from_str(&body).expect("health JSON");
            assert_eq!(payload["ok"], true);
            assert_eq!(payload["service"], "gha-indie-worker-web-server");
        }
    }

    #[tokio::test]
    async fn router_fails_closed_for_unknown_routes_and_wrong_methods() {
        let (missing, _, _) = request(Method::GET, "/does-not-exist", None).await;
        let (wrong_method, _, _) = request(Method::POST, "/", None).await;
        assert_eq!(missing, StatusCode::NOT_FOUND);
        assert_eq!(wrong_method, StatusCode::METHOD_NOT_ALLOWED);
    }

    async fn runs_response(status_file: Option<String>) -> (StatusCode, HeaderMap, String) {
        let identity = identity_with(&[]);
        let response = router(ApiClient::new(None).expect("client"), identity, status_file)
            .oneshot(
                Request::builder()
                    .uri("/api/runs")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("router response");
        let (status, headers) = (response.status(), response.headers().clone());
        let body = to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .expect("response body");
        (
            status,
            headers,
            String::from_utf8(body.to_vec()).expect("utf8 body"),
        )
    }

    #[tokio::test]
    async fn runs_serves_the_status_file_and_picks_up_changes() {
        let file = tempfile::NamedTempFile::new().expect("status file");
        let path = Some(file.path().to_str().expect("utf8 path").to_owned());
        for expected in [
            r#"{"runs":[],"updatedAt":"a"}"#,
            r#"{"runs":[{}],"updatedAt":"b"}"#,
        ] {
            std::fs::write(file.path(), expected).expect("write status");
            let (status, headers, body) = runs_response(path.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CONTENT_TYPE], "application/json");
            assert_eq!(headers[header::CACHE_CONTROL], "no-store");
            assert_eq!(body, expected);
        }
    }

    #[tokio::test]
    async fn runs_is_unavailable_without_a_valid_bounded_status_file() {
        let file = tempfile::NamedTempFile::new().expect("status file");
        let path = file.path().to_str().expect("utf8 path").to_owned();
        let limit = MAX_STATUS_BYTES as usize;
        let largest = format!("\"{}\"", "a".repeat(limit - 2));
        std::fs::write(&path, &largest).expect("write status");
        assert_eq!(runs_response(Some(path.clone())).await.0, StatusCode::OK);

        for bad in [
            String::new(),
            "{\"runs\":[".to_owned(),
            format!("\"{}\"", "a".repeat(limit - 1)),
        ] {
            std::fs::write(&path, bad).expect("write status");
            let (status, _, body) = runs_response(Some(path.clone())).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(body.contains("unavailable"));
        }
        for missing in [None, Some(format!("{path}.missing"))] {
            assert_eq!(
                runs_response(missing).await.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
