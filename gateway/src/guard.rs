//! Host / Origin / CSRF / Sec-Fetch-Site guard applied to every request.
//!
//! - Host must be in the configured allow-list (DNS-rebinding defence) -> 421.
//! - Origin must match `--origin` exactly on every state-changing request and
//!   on WebSocket upgrades -> 403.
//! - `Sec-Fetch-Site`, when the browser sends it, must be `same-origin` on those
//!   requests -> 403. A missing header is allowed (older clients, curl); the
//!   Origin check still applies, so this only adds a second lock on the same
//!   door for browsers that support it.
//! - POST/DELETE additionally need `X-CSRF-Token` matching the session -> 403.
//!   Only the login/enrolment endpoints are exempt: there is no session yet and
//!   they are the CSRF surface themselves (they still require an exact Origin).

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::state::AppState;

pub fn host_allowed(allowed: &[String], host: Option<&str>) -> bool {
    match host {
        Some(host) => allowed.iter().any(|a| a.eq_ignore_ascii_case(host)),
        None => false,
    }
}

pub fn origin_ok(expected: &str, origin: Option<&str>) -> bool {
    matches!(origin, Some(origin) if origin == expected)
}

/// `Sec-Fetch-Site` logic: absent is fine, anything but `same-origin` is not.
pub fn fetch_site_ok(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(value) => value.eq_ignore_ascii_case("same-origin"),
    }
}

/// Endpoints that must work before a session exists.
pub fn csrf_exempt(path: &str) -> bool {
    matches!(
        path,
        "/api/login"
            | "/api/auth/login/start"
            | "/api/auth/login/finish"
            | "/api/auth/register/start"
            | "/api/auth/register/finish"
            | "/api/auth/recover"
    )
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

pub async fn guard(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let headers = req.headers();

    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !host_allowed(&state.cfg.allowed_hosts, host) {
        return error(StatusCode::from_u16(421).expect("421 is valid"), "bad_host");
    }

    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let is_ws = path.starts_with("/ws/");
    let state_changing = matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );

    if is_ws || state_changing {
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        if !origin_ok(&state.cfg.origin, origin) {
            return error(StatusCode::FORBIDDEN, "bad_origin");
        }
        let site = headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok());
        if !fetch_site_ok(site) {
            return error(StatusCode::FORBIDDEN, "bad_fetch_site");
        }
    }

    if state_changing && !csrf_exempt(&path) {
        // A duplicated session cookie is rejected outright rather than being
        // treated as "no session": two apps fighting over `tsess` must fail
        // closed (401), not silently downgrade the request.
        if state.duplicate_cookie(headers) {
            return error(StatusCode::UNAUTHORIZED, "ambiguous_session_cookie");
        }
        let csrf = match state.current_csrf(headers) {
            Some(csrf) => csrf,
            None => return error(StatusCode::UNAUTHORIZED, "unauthenticated"),
        };
        let provided = headers
            .get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !crate::auth::ct_eq(&csrf, provided) {
            return error(StatusCode::FORBIDDEN, "bad_csrf");
        }
    }

    next.run(req).await
}

/// Strip ids so logs never contain them (the route template requirement).
pub fn route_template(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/api/auth/sessions/") {
        if !rest.is_empty() && !rest.contains('/') {
            return "/api/auth/sessions/:prefix".to_string();
        }
    }
    if let Some(rest) = path.strip_prefix("/api/auth/passkeys/") {
        if !rest.is_empty() && !rest.contains('/') {
            return "/api/auth/passkeys/:id".to_string();
        }
    }
    if let Some(rest) = path.strip_prefix("/api/hidden/") {
        if !rest.is_empty() && !rest.contains('/') {
            return "/api/hidden/:id".to_string();
        }
    }
    if let Some(rest) = path.strip_prefix("/api/audio/") {
        if !rest.is_empty() && !rest.contains('/') {
            return "/api/audio/:id".to_string();
        }
    }
    if let Some(rest) = path.strip_prefix("/api/tracks/") {
        if let Some(id) = rest.strip_suffix("/status") {
            if !id.is_empty() && !id.contains('/') {
                return "/api/tracks/:id/status".to_string();
            }
        }
        if let Some(id) = rest.strip_suffix("/prepare") {
            if !id.is_empty() && !id.contains('/') {
                return "/api/tracks/:id/prepare".to_string();
            }
        }
    }
    if let Some(rest) = path.strip_prefix("/api/playlists/") {
        if let Some(id) = rest.strip_suffix("/items") {
            if !id.is_empty() && !id.contains('/') {
                return "/api/playlists/:id/items".to_string();
            }
        }
        if let Some((id, video_id)) = rest.split_once("/items/") {
            if !id.is_empty()
                && !id.contains('/')
                && !video_id.is_empty()
                && !video_id.contains('/')
            {
                return "/api/playlists/:id/items/:video_id".to_string();
            }
        }
        if !rest.is_empty() && !rest.contains('/') {
            return "/api/playlists/:id".to_string();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["127.0.0.1:8453".to_string()]
    }

    #[test]
    fn host_must_match_exactly() {
        assert!(host_allowed(&hosts(), Some("127.0.0.1:8453")));
        assert!(!host_allowed(&hosts(), Some("127.0.0.1:18453")));
        assert!(!host_allowed(&hosts(), Some("evil.example")));
        assert!(!host_allowed(&hosts(), None));
    }

    #[test]
    fn origin_must_match_exactly() {
        let expected = "http://127.0.0.1:8453";
        assert!(origin_ok(expected, Some(expected)));
        assert!(!origin_ok(expected, Some("http://127.0.0.1:8452/")));
        assert!(!origin_ok(expected, Some("https://evil.example")));
        assert!(!origin_ok(expected, None));
        assert!(!origin_ok(expected, Some("null")));
    }

    #[test]
    fn sec_fetch_site_logic() {
        assert!(fetch_site_ok(None), "missing header is allowed");
        assert!(fetch_site_ok(Some("same-origin")));
        assert!(fetch_site_ok(Some("Same-Origin")));
        for value in ["cross-site", "same-site", "none", "Same-Site", ""] {
            assert!(!fetch_site_ok(Some(value)), "{value:?} must be rejected");
        }
    }

    #[test]
    fn only_login_and_enrol_are_csrf_exempt() {
        assert!(csrf_exempt("/api/auth/login/start"));
        assert!(csrf_exempt("/api/auth/register/finish"));
        assert!(csrf_exempt("/api/auth/recover"));
        assert!(csrf_exempt("/api/login"));
        for path in [
            "/api/auth/logout",
            "/api/auth/logout-all",
            "/api/auth/sessions/0123abcd",
            "/api/auth/passkeys/abc",
            "/api/feedback",
            "/api/hidden/AAAAAAAAAAA",
            "/api/tracks/AAAAAAAAAAA/prepare",
            "/api/cache/audio",
        ] {
            assert!(!csrf_exempt(path), "{path} must require CSRF");
        }
    }

    #[test]
    fn route_templates_hide_ids() {
        assert_eq!(
            route_template("/api/auth/sessions/deadbeef"),
            "/api/auth/sessions/:prefix"
        );
        assert_eq!(
            route_template("/api/auth/passkeys/9f8e7d"),
            "/api/auth/passkeys/:id"
        );
        assert_eq!(route_template("/api/auth/passkeys"), "/api/auth/passkeys");
        assert_eq!(route_template("/api/hidden/AAAAAAAAAAA"), "/api/hidden/:id");
        assert_eq!(route_template("/api/audio/AAAAAAAAAAA"), "/api/audio/:id");
        assert_eq!(
            route_template("/api/tracks/AAAAAAAAAAA/prepare"),
            "/api/tracks/:id/prepare"
        );
        assert_eq!(
            route_template("/api/tracks/AAAAAAAAAAA/status"),
            "/api/tracks/:id/status"
        );
        assert_eq!(route_template("/music_web.js"), "/music_web.js");
        assert_eq!(route_template("/"), "/");
        assert_eq!(route_template("/api/playlists/12"), "/api/playlists/:id");
        assert_eq!(route_template("/api/playlists/12/items"), "/api/playlists/:id/items");
        assert_eq!(
            route_template("/api/playlists/12/items/AAAAAAAAAAA"),
            "/api/playlists/:id/items/:video_id"
        );
    }
}
