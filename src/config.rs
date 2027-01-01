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
        }
    }
}
