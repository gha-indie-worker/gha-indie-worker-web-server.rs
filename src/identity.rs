//! Asks the shared login service who is signed in.
//!
//! The service checks the signature, the expiry and whether the session was
//! ended, so this server holds neither a signing key nor a service secret.
#![forbid(unsafe_code)]

use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};

use crate::auth::require_bearer;
use crate::config::WebConfig;
use crate::error::WebError;

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const SIGN_IN_PATH: &str = "/auth/browser/sign-in?return=/app/overview";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Denied {
    /// No session, or one that the login service does not accept.
    SignedOut,
    /// The login service is not configured or did not give a usable answer.
    Unavailable,
}

#[derive(Clone, Debug)]
pub struct IdentityClient {
    verify: Option<reqwest::Url>,
    session_cookie: Option<String>,
    sign_in: Option<String>,
    http: reqwest::Client,
}

impl IdentityClient {
    pub fn new(config: &WebConfig) -> Result<Self, WebError> {
        Ok(Self {
            verify: config
                .shared_auth_base
                .as_deref()
                .map(verify_url)
                .transpose()?,
            session_cookie: config
                .session_cookie_name
                .as_deref()
                .map(session_cookie_name)
                .transpose()?,
            sign_in: config
                .sign_in_prefix
                .as_deref()
                .map(sign_in_path)
                .transpose()?,
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| WebError::Unavailable)?,
        })
    }

    /// Where a browser signs in, if this deployment offers it.
    pub fn sign_in(&self) -> Option<&str> {
        self.sign_in.as_deref()
    }

    /// Accepts only a session that the login service confirms for a person.
    pub async fn require_person(&self, headers: &HeaderMap) -> Result<(), Denied> {
        let token = self.token(headers)?;
        let url = self.verify.clone().ok_or(Denied::Unavailable)?;
        let mut authorization =
            HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| Denied::SignedOut)?;
        authorization.set_sensitive(true);
        let response = self
            .http
            .get(url)
            .header(header::AUTHORIZATION, authorization)
            .send()
            .await
            .map_err(|_| Denied::Unavailable)?;
        match response.status() {
            StatusCode::OK => confirm_person(response.headers()),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Denied::SignedOut),
            _ => Err(Denied::Unavailable),
        }
    }

    /// An `Authorization` header wins over the session cookie, even if it is invalid.
    fn token<'a>(&self, headers: &'a HeaderMap) -> Result<&'a str, Denied> {
        let token = match headers.get(header::AUTHORIZATION) {
            Some(value) => require_bearer(value.to_str().ok()).ok(),
            None => self
                .session_cookie
                .as_deref()
                .and_then(|name| only_cookie(headers, name)),
        };
        token
            .filter(|token| !token.is_empty() && token.len() <= MAX_TOKEN_BYTES)
            .ok_or(Denied::SignedOut)
    }
}

/// The customer pages are for people, not for workloads or sandboxed credentials.
fn confirm_person(answer: &HeaderMap) -> Result<(), Denied> {
    let user = answer
        .get("x-auth-user-id")
        .and_then(|value| value.to_str().ok())
        .filter(|user| !user.is_empty())
        .ok_or(Denied::Unavailable)?;
    if user.starts_with("workload:") || answer.contains_key("x-auth-cred") {
        return Err(Denied::SignedOut);
    }
    Ok(())
}

/// The value of a cookie that was sent exactly once. A second one may have been planted.
fn only_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|part| part.trim().split_once('='))
        .filter_map(|(key, value)| (key == name).then_some(value));
    values.next().filter(|_| values.next().is_none())
}

/// The visitor's token travels to this address, so plain HTTP is only for this machine.
fn verify_url(base: &str) -> Result<reqwest::Url, WebError> {
    let base = base.trim().trim_end_matches('/');
    reqwest::Url::parse(base)
        .ok()
        .filter(|url| url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url)))
        .filter(|url| url.username().is_empty() && url.password().is_none())
        .filter(|url| url.query().is_none() && url.fragment().is_none())
        .and_then(|_| reqwest::Url::parse(&format!("{base}/auth/verify")).ok())
        .ok_or(WebError::InvalidConfiguration("SHARED_AUTH_BASE"))
}

fn is_loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Browsers let only this host set a `__Host-` cookie; the login service requires it too.
fn session_cookie_name(name: &str) -> Result<String, WebError> {
    let valid = name.len() > "__Host-".len()
        && name.starts_with("__Host-")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    valid
        .then(|| name.to_owned())
        .ok_or(WebError::InvalidConfiguration(
            "GHA_INDIE_WORKER_SESSION_COOKIE_NAME",
        ))
}

/// A path on this site, so that the setting cannot send people to another one.
/// `/` means that the login service's pages are served without a prefix.
fn sign_in_path(setting: &str) -> Result<String, WebError> {
    let prefix = setting.trim_end_matches('/');
    let valid = setting.starts_with('/')
        && !setting.starts_with("//")
        && prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_'));
    valid
        .then(|| format!("{prefix}{SIGN_IN_PATH}"))
        .ok_or(WebError::InvalidConfiguration(
            "GHA_INDIE_WORKER_SIGN_IN_PREFIX",
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const COOKIE: &str = "__Host-giw";

    fn config(pairs: &[(&str, &str)]) -> WebConfig {
        WebConfig::from_map(
            &pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    header::HeaderName::from_static(name),
                    HeaderValue::from_str(value).expect("header value"),
                )
            })
            .collect()
    }

    /// A login service that gives `status` and `answer` for the token `good` and 401 otherwise.
    async fn login_service(status: StatusCode, answer: HeaderMap) -> String {
        let verify = move |headers: HeaderMap| async move {
            if headers
                .get(header::AUTHORIZATION)
                .is_some_and(|value| value == "Bearer good")
            {
                (status, answer)
            } else {
                (StatusCode::UNAUTHORIZED, HeaderMap::new())
            }
        };
        let router =
            axum::Router::new().route("/shared-auth/auth/verify", axum::routing::get(verify));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}/shared-auth/")
    }

    async fn check(base: &str, request: &[(&'static str, &str)]) -> Result<(), Denied> {
        IdentityClient::new(&config(&[
            ("SHARED_AUTH_BASE", base),
            ("GHA_INDIE_WORKER_SESSION_COOKIE_NAME", COOKIE),
        ]))
        .expect("client")
        .require_person(&headers(request))
        .await
    }

    #[tokio::test]
    async fn only_a_session_confirmed_by_the_login_service_is_accepted() {
        let person = headers(&[("x-auth-user-id", "9b2f")]);
        let base = login_service(StatusCode::OK, person).await;
        let signed_out = Err(Denied::SignedOut);
        let cases: [(&[(&'static str, &str)], _); 10] = [
            (&[("authorization", "Bearer good")], Ok(())),
            (&[("cookie", "a=b; __Host-giw=good")], Ok(())),
            (&[("authorization", "Bearer made-up")], signed_out),
            (&[("cookie", "__Host-giw=made-up")], signed_out),
            (&[("cookie", "giw=good")], signed_out),
            (&[("cookie", "__Host-giw=good; __Host-giw=x")], signed_out),
            (
                &[("cookie", "__Host-giw=good"), ("cookie", "__Host-giw=x")],
                signed_out,
            ),
            (
                &[("authorization", "Basic x"), ("cookie", "__Host-giw=good")],
                signed_out,
            ),
            (&[("x-auth-user-id", "9b2f")], signed_out),
            (&[], signed_out),
        ];
        for (request, expected) in cases {
            assert_eq!(check(&base, request).await, expected, "{request:?}");
        }
    }

    #[tokio::test]
    async fn machine_credentials_cannot_open_the_customer_pages() {
        for answer in [
            headers(&[("x-auth-user-id", "workload:7")]),
            headers(&[("x-auth-user-id", "9b2f"), ("x-auth-cred", "sandbox")]),
        ] {
            let base = login_service(StatusCode::OK, answer).await;
            assert_eq!(
                check(&base, &[("authorization", "Bearer good")]).await,
                Err(Denied::SignedOut)
            );
        }
    }

    #[tokio::test]
    async fn a_failing_or_missing_login_service_lets_nobody_in() {
        let request = [("authorization", "Bearer good")];
        for status in [
            StatusCode::OK, // without a user ID
            StatusCode::NO_CONTENT,
            StatusCode::FOUND,
            StatusCode::NOT_FOUND,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let base = login_service(status, HeaderMap::new()).await;
            assert_eq!(check(&base, &request).await, Err(Denied::Unavailable));
        }
        assert_eq!(
            check("http://127.0.0.1:1", &request).await,
            Err(Denied::Unavailable)
        );
        let unconfigured = IdentityClient::new(&config(&[])).expect("client");
        assert_eq!(
            unconfigured.require_person(&headers(&request)).await,
            Err(Denied::Unavailable)
        );
    }

    #[test]
    fn unsafe_settings_stop_the_start_without_being_repeated() {
        for (key, value) in [
            ("SHARED_AUTH_BASE", ""),
            ("SHARED_AUTH_BASE", "ftp://auth.invalid"),
            ("SHARED_AUTH_BASE", "http://secret.invalid"),
            ("SHARED_AUTH_BASE", "http://localhost.secret.invalid"),
            ("SHARED_AUTH_BASE", "https://user:secret@auth.invalid"),
            ("SHARED_AUTH_BASE", "https://auth.invalid?secret"),
            ("GHA_INDIE_WORKER_SESSION_COOKIE_NAME", "secret"),
            ("GHA_INDIE_WORKER_SESSION_COOKIE_NAME", "__Host-"),
            ("GHA_INDIE_WORKER_SESSION_COOKIE_NAME", "__Host-a;secret"),
            ("GHA_INDIE_WORKER_SIGN_IN_PREFIX", ""),
            ("GHA_INDIE_WORKER_SIGN_IN_PREFIX", "//secret.invalid"),
            ("GHA_INDIE_WORKER_SIGN_IN_PREFIX", "https://secret.invalid"),
            ("GHA_INDIE_WORKER_SIGN_IN_PREFIX", "/\\secret.invalid"),
        ] {
            let error = IdentityClient::new(&config(&[(key, value)])).expect_err(value);
            assert!(error.to_string().contains(key), "{error}");
            assert!(!error.to_string().contains("secret"), "{error}");
        }
    }

    #[test]
    fn the_login_service_is_reached_over_https_or_on_this_machine() {
        for base in [
            "https://auth.invalid/shared-auth",
            "http://127.0.0.1:8120",
            "http://localhost:8120/",
            "http://[::1]:8120",
        ] {
            let client = IdentityClient::new(&config(&[("SHARED_AUTH_BASE", base)]));
            assert!(client.is_ok(), "{base}");
        }
    }

    #[test]
    fn the_sign_in_page_is_on_this_site() {
        for (prefix, path) in [
            (
                "/shared-auth/",
                "/shared-auth/auth/browser/sign-in?return=/app/overview",
            ),
            ("/", "/auth/browser/sign-in?return=/app/overview"),
        ] {
            let client =
                IdentityClient::new(&config(&[("GHA_INDIE_WORKER_SIGN_IN_PREFIX", prefix)]));
            assert_eq!(client.expect("client").sign_in(), Some(path));
        }
        for prefix in ["", "//", "//other.example", "https://other.example", "x"] {
            let client =
                IdentityClient::new(&config(&[("GHA_INDIE_WORKER_SIGN_IN_PREFIX", prefix)]));
            assert!(client.is_err(), "{prefix}");
        }
    }
}
