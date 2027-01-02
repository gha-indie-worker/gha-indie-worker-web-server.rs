#![forbid(unsafe_code)]

use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct WebConfig {
    pub bind: String,
    pub api_http_base: Option<String>,
    pub database_url: Option<String>,
    pub nats_url: Option<String>,
    /// JSON file with recent CI runs, served unchanged at `/api/runs`.
    pub status_file: Option<String>,
    /// The shared login service, asked about every session.
    pub shared_auth_base: Option<String>,
    /// The cookie in which the login service keeps a browser's session.
    pub session_cookie_name: Option<String>,
    /// The path on this site under which the login service's pages are served.
    pub sign_in_prefix: Option<String>,
}

impl WebConfig {
    pub fn from_map(environment: &BTreeMap<String, String>) -> Self {
        Self {
            bind: environment
                .get("GHA_INDIE_WORKER_WEB_BIND")
                .cloned()
                .unwrap_or_else(|| "127.0.0.1:8081".into()),
            api_http_base: environment.get("GHA_INDIE_WORKER_API_HTTP_BASE").cloned(),
            database_url: environment.get("GHA_INDIE_WORKER_DATABASE_URL").cloned(),
            nats_url: environment.get("GHA_INDIE_WORKER_NATS_URL").cloned(),
            status_file: environment.get("GHA_INDIE_WORKER_STATUS_FILE").cloned(),
            shared_auth_base: environment.get("SHARED_AUTH_BASE").cloned(),
            session_cookie_name: environment
                .get("GHA_INDIE_WORKER_SESSION_COOKIE_NAME")
                .cloned(),
            sign_in_prefix: environment.get("GHA_INDIE_WORKER_SIGN_IN_PREFIX").cloned(),
        }
    }
}
