#![forbid(unsafe_code)]

//! Password sign-in against shared-auth, and the server-side half of a session.
//!
//! Shared-auth access tokens live for at most ten minutes and its refresh tokens
//! rotate on every use. The browser therefore holds neither refresh token nor
//! anything renewable: its signed cookie names an entry here, and this module
//! renews the access token when a request needs one. A per-session lock keeps
//! two concurrent requests from spending the same refresh token, which
//! shared-auth would treat as theft.
//!
//! Entries live in memory, so restarting the web server signs everyone out.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use tokio::sync::Mutex;

use crate::error::WebError;
use crate::session::now_unix;

/// Renew this long before expiry, so a token cannot lapse mid-request.
const RENEW_MARGIN_SECONDS: i64 = 60;
const MAX_SESSIONS: usize = 10_000;

/// What shared-auth returns from `/auth/login` and `/auth/refresh`.
#[derive(Clone, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub expires_at: i64,
    pub refresh_token: String,
}

struct Live {
    tokens: Tokens,
    closes_at: i64,
}

type Slot = Arc<Mutex<Live>>;

pub struct SignIn {
    http: reqwest::Client,
    base: Option<String>,
    ttl_seconds: i64,
    sessions: Mutex<HashMap<String, Slot>>,
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignIn")
            .field("configured", &self.base.is_some())
            .finish_non_exhaustive()
    }
}

impl SignIn {
    #[must_use]
    pub fn new(http: reqwest::Client, base: Option<&str>, ttl_seconds: u64) -> Self {
        Self {
            http,
            base: base.map(|value| value.trim_end_matches('/').to_owned()),
            ttl_seconds: i64::try_from(ttl_seconds).unwrap_or(i64::MAX),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    async fn call(&self, path: &str, body: &serde_json::Value) -> Result<reqwest::Response, WebError> {
        let base = self.base.as_deref().ok_or(WebError::Unavailable)?;
        self.http
            .post(format!("{base}{path}"))
            .json(body)
            .send()
            .await
            .map_err(|_| WebError::Unavailable)
    }

    async fn tokens(response: reqwest::Response) -> Result<Tokens, WebError> {
        match response.status().as_u16() {
            200 => response.json().await.map_err(|_| WebError::Unavailable),
            400 | 401 | 422 => Err(WebError::Unauthenticated),
            429 => Err(WebError::RateLimited),
            _ => Err(WebError::Unavailable),
        }
    }

    /// The password is forwarded once and never stored or logged.
    pub async fn password(&self, email: &str, password: &str) -> Result<Tokens, WebError> {
        let body = serde_json::json!({ "email": email, "password": password });
        Self::tokens(self.call("/auth/login", &body).await?).await
    }

    /// Keeps `tokens` on this server and returns the id the cookie carries.
    pub async fn open(&self, tokens: Tokens) -> Result<String, WebError> {
        let now = now_unix();
        let mut sessions = self.sessions.lock().await;
        // A locked entry is in use, so it is not stale.
        sessions.retain(|_, slot| slot.try_lock().map_or(true, |live| live.closes_at > now));
        if sessions.len() >= MAX_SESSIONS {
            return Err(WebError::Unavailable);
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let live = Live {
            tokens,
            closes_at: now.saturating_add(self.ttl_seconds),
        };
        sessions.insert(id.clone(), Arc::new(Mutex::new(live)));
        Ok(id)
    }

    async fn slot(&self, id: &str) -> Option<Slot> {
        self.sessions.lock().await.get(id).cloned()
    }

    /// A currently valid access token, renewed if needed. `None` means the
    /// session is over, or could not be renewed just now.
    pub async fn access_token(&self, id: &str) -> Option<String> {
        let slot = self.slot(id).await?;
        let mut live = slot.lock().await;
        let now = now_unix();
        if live.closes_at <= now {
            return None;
        }
        if live.tokens.expires_at.saturating_sub(RENEW_MARGIN_SECONDS) > now {
            return Some(live.tokens.access_token.clone());
        }
        let body = serde_json::json!({ "refresh_token": live.tokens.refresh_token });
        let renewed = match self.call("/auth/refresh", &body).await {
            Ok(response) => Self::tokens(response).await,
            Err(error) => Err(error),
        };
        match renewed {
            Ok(tokens) => {
                live.tokens = tokens;
                Some(live.tokens.access_token.clone())
            }
            Err(WebError::Unauthenticated) => {
                drop(live);
                self.sessions.lock().await.remove(id);
                None
            }
            Err(_) => (live.tokens.expires_at > now).then(|| live.tokens.access_token.clone()),
        }
    }

    /// Records the stronger token a completed second factor returns.
    pub async fn step_up(&self, id: &str, access_token: String, expires_at: i64) {
        if let Some(slot) = self.slot(id).await {
            let mut live = slot.lock().await;
            live.tokens.access_token = access_token;
            live.tokens.expires_at = expires_at;
        }
    }

    /// Ends the session here and at shared-auth.
    pub async fn close(&self, id: &str) {
        let Some(slot) = self.sessions.lock().await.remove(id) else {
            return;
        };
        let live = slot.lock().await;
        let body = serde_json::json!({ "refresh_token": live.tokens.refresh_token });
        let ended = self.call("/auth/logout", &body).await;
        if !ended.is_ok_and(|response| response.status().is_success()) {
            tracing::warn!("shared-auth did not confirm a sign-out; the session was dropped locally");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};

    use super::*;

    async fn refresh(State(calls): State<Arc<AtomicUsize>>, Json(body): Json<serde_json::Value>) -> Response {
        let call = calls.fetch_add(1, Ordering::SeqCst);
        // Rotation: only the first token is ever accepted, and only once.
        if call > 0 || body["refresh_token"] != "r0" {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(Json(serde_json::json!({
            "access_token": "a1", "expires_at": now_unix() + 600, "refresh_token": "r1"
        })))
    }
    type Response = Result<Json<serde_json::Value>, StatusCode>;

    async fn authority() -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/auth/refresh", post(refresh))
            .with_state(Arc::clone(&calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, app).await });
        (base, calls)
    }

    fn tokens(expires_in: i64, refresh_token: &str) -> Tokens {
        Tokens {
            access_token: "a0".into(),
            expires_at: now_unix() + expires_in,
            refresh_token: refresh_token.into(),
        }
    }

    #[tokio::test]
    async fn concurrent_requests_spend_a_refresh_token_once() {
        let (base, calls) = authority().await;
        let signin = SignIn::new(reqwest::Client::new(), Some(&base), 3_600);
        let id = signin.open(tokens(5, "r0")).await.expect("opens");
        let (a, b, c) = tokio::join!(
            signin.access_token(&id),
            signin.access_token(&id),
            signin.access_token(&id)
        );
        assert_eq!([a.as_deref(), b.as_deref(), c.as_deref()], [Some("a1"); 3]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_refused_refresh_ends_the_session() {
        let (base, _) = authority().await;
        let signin = SignIn::new(reqwest::Client::new(), Some(&base), 3_600);
        let id = signin.open(tokens(5, "revoked")).await.expect("opens");
        assert_eq!(signin.access_token(&id).await, None);
        assert!(signin.slot(&id).await.is_none());
    }

    #[tokio::test]
    async fn a_fresh_token_needs_no_network_and_an_unknown_id_is_nobody() {
        let signin = SignIn::new(reqwest::Client::new(), None, 3_600);
        let id = signin.open(tokens(600, "r0")).await.expect("opens");
        assert_eq!(signin.access_token(&id).await.as_deref(), Some("a0"));
        assert_eq!(signin.access_token("forged").await, None);
        signin.close(&id).await;
        assert_eq!(signin.access_token(&id).await, None);
    }
}
