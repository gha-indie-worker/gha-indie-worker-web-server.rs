#![forbid(unsafe_code)]

//! The sign-in form every product host serves for itself.
//!
//! Session cookies are host-only, so signing in on `user.` cannot sign anyone
//! in on `app.`. Each host therefore owns `/login`, and all of them come here.

use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, MethodRouter};
use axum::{Extension, Form};
use maud::{html, Markup};
use serde::Deserialize;

use crate::error::WebError;
use crate::hosts::{common, Surface};
use crate::middleware::RequestCtx;
use crate::session::{is_safe_next, now_unix, with_cookie, SessionData};
use crate::state::AppState;
use crate::ui::chat_widget::ChatAudience;
use crate::ui::forms;
use crate::ui::layout::PageMeta;

#[derive(Debug, Default, Deserialize)]
pub struct NextQuery {
    #[serde(default)]
    pub next: Option<String>,
}

#[derive(Deserialize)]
pub struct Credentials {
    #[serde(default)]
    pub csrf_token: Option<String>,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub next: Option<String>,
}

#[must_use]
pub fn route() -> MethodRouter<AppState> {
    get(page).post(submit)
}

const fn home_of(surface: Surface) -> &'static str {
    match surface {
        Surface::User => "/workspace",
        Surface::Org => "/",
        Surface::App | Surface::Mobile | Surface::Unknown => "/dashboard",
    }
}

fn destination(surface: Surface, next: Option<String>) -> String {
    next.filter(|value| is_safe_next(value))
        .unwrap_or_else(|| home_of(surface).to_owned())
}

/// A redirect the browser follows as a page load, even when htmx sent the form.
fn go(context: &RequestCtx, target: &str) -> Response {
    if context.is_htmx {
        if let Ok(value) = HeaderValue::from_str(target) {
            return (StatusCode::OK, [("hx-redirect", value)]).into_response();
        }
    }
    Redirect::to(target).into_response()
}

async fn page(Extension(context): Extension<RequestCtx>, Query(query): Query<NextQuery>) -> Response {
    let next = destination(context.surface, query.next);
    if context.actor.is_some() {
        return Redirect::to(&next).into_response();
    }
    render(&context, &next, "", None)
}

fn render(context: &RequestCtx, next: &str, email: &str, problem: Option<&str>) -> Response {
    let meta = PageMeta::new("Sign in", "Sign in to GHA Indie Worker").with_chat(ChatAudience::Visitor);
    common::render(context, &meta, form(context, next, email, problem))
}

#[must_use]
pub fn form(context: &RequestCtx, next: &str, email: &str, problem: Option<&str>) -> Markup {
    let (eyebrow, title) = match context.surface {
        Surface::Org => ("ORGANIZATIONS", "Sign in to your organization"),
        Surface::User => ("INDIVIDUALS", "Personal account"),
        Surface::App | Surface::Mobile | Surface::Unknown => ("SIGN IN", "Sign in"),
    };
    html! {
        section class="section" {
            p class="eyebrow" { (eyebrow) }
            h1 { (title) }
            p class="lede" { "Your account is held by Shared Auth. This page passes your password to it once and keeps no copy." }
            @if let Some(problem) = problem {
                div role="alert" {
                    (crate::ui::components::alert(crate::ui::components::Tone::Warn, "Not signed in", problem))
                }
            }
            (forms::form(&forms::FormAction::post("/login"), &context.csrf_token, html! {
                input type="hidden" name="next" value=(next);
                div class="field" {
                    label for="login-email" { "Email" }
                    input id="login-email" name="email" type="email" value=(email) required="required" autocomplete="username";
                }
                div class="field" {
                    label for="login-password" { "Password" }
                    input id="login-password" name="password" type="password" required="required" autocomplete="current-password";
                }
                (forms::actions("Sign in", "", ""))
            }))
            p { "Accounts are created by the administrator of this server." }
        }
    }
}

async fn submit(
    Extension(context): Extension<RequestCtx>,
    State(state): State<AppState>,
    Form(form): Form<Credentials>,
) -> Response {
    if let Err(error) = context.verify_form_csrf(&state.csrf, form.csrf_token.as_deref()) {
        return common::error_page(&context, &error);
    }
    let next = destination(context.surface, form.next);
    let email = form.email.trim();
    let problem = match sign_in(&context, &state, email, &form.password).await {
        Ok(response) => return with_cookie(go(&context, &next), Some(response)),
        Err(WebError::Unauthenticated) => "That email and password were not accepted.",
        Err(WebError::Forbidden) => "This account cannot be used here.",
        Err(WebError::RateLimited) => "Too many attempts. Wait a few minutes, then try again.",
        Err(_) => "Sign-in is not available right now. Try again shortly.",
    };
    render(&context, &next, email, Some(problem))
}

async fn sign_in(context: &RequestCtx, state: &AppState, email: &str, password: &str) -> Result<HeaderValue, WebError> {
    if email.is_empty() || password.is_empty() {
        return Err(WebError::Unauthenticated);
    }
    let tokens = state.signin.password(email, password).await?;
    let access_token = tokens.access_token.clone();
    let sid = state.signin.open(tokens).await?;
    let outcome = mint(context, state, &access_token, &sid).await;
    if outcome.is_err() {
        state.signin.close(&sid).await;
    }
    outcome
}

async fn mint(context: &RequestCtx, state: &AppState, access_token: &str, sid: &str) -> Result<HeaderValue, WebError> {
    // Checked like any other bearer, so an admin-instance account is refused.
    let actor = state.auth.verify_bearer(access_token).await?;
    // The API decides which organization a caller acts for; the token does not.
    let org_id = state.repo.api().my_org(Some(access_token)).await?;
    let ttl = i64::try_from(state.sessions.ttl_seconds()).unwrap_or(i64::MAX);
    cookie(
        state,
        &SessionData {
            sub: actor.sub,
            access_token: String::new(),
            expires_at: now_unix().saturating_add(ttl),
            email: actor.email,
            org_id,
            roles: actor.roles,
            scopes: actor.scopes,
            acr: actor.acr,
            surface: context.surface.label().to_owned(),
            sid: Some(sid.to_owned()),
        },
    )
}

pub fn cookie(state: &AppState, session: &SessionData) -> Result<HeaderValue, WebError> {
    state
        .sessions
        .encode(session)
        .and_then(|encoded| state.sessions.set_cookie(&encoded))
        .ok_or(WebError::Internal)
}

/// Re-issues the caller's cookie after they created an organization.
pub fn with_org(state: &AppState, context: &RequestCtx, org_id: &str) -> Result<HeaderValue, WebError> {
    let actor = context.actor.as_ref().ok_or(WebError::Unauthenticated)?;
    let ttl = i64::try_from(state.sessions.ttl_seconds()).unwrap_or(i64::MAX);
    let mut session = SessionData::from_actor(actor, context.surface, now_unix().saturating_add(ttl));
    session.org_id = Some(org_id.to_owned());
    cookie(state, &session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(surface: Surface) -> RequestCtx {
        RequestCtx {
            surface,
            host: surface.host("indiebuild.dev"),
            base_domain: "indiebuild.dev".into(),
            path: "/login".into(),
            nonce: "n0nce".into(),
            csrf_token: "tok3n".into(),
            csrf: crate::csrf::CsrfCheck::NotRequired,
            actor: None,
            is_htmx: false,
            subject: crate::csrf::ANONYMOUS_SUBJECT.into(),
            release_manifest_url: None,
            chat_enabled: false,
        }
    }

    #[test]
    fn every_host_posts_its_own_form_with_a_csrf_token() {
        for surface in [Surface::App, Surface::User, Surface::Org, Surface::Mobile] {
            let html = form(&context(surface), home_of(surface), "", None).into_string();
            assert!(html.contains(r#"action="/login""#));
            assert!(html.contains(r#"name="csrf_token" value="tok3n""#));
            assert!(html.contains(r#"type="password""#));
        }
    }

    #[test]
    fn an_unsafe_next_value_falls_back_to_the_hosts_own_page() {
        for hostile in ["https://evil.example/steal", "//evil.example", "/\\evil.example"] {
            assert_eq!(destination(Surface::User, Some(hostile.into())), "/workspace");
        }
        assert_eq!(destination(Surface::App, Some("/runs".into())), "/runs");
        assert_eq!(destination(Surface::App, None), "/dashboard");
    }

    #[test]
    fn a_failed_attempt_keeps_the_email_escaped_and_never_echoes_a_password() {
        let html = form(&context(Surface::App), "/dashboard", "\"><script>", Some("no")).into_string();
        assert!(!html.contains("<script>"));
        assert!(html.contains("Not signed in"));
        assert!(!html.contains(r#"name="password" value"#));
    }
}
