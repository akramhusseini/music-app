//! HTTP API: passkey auth (independent state) + music cache/stream/feedback.
//!
//! No handler logs request bodies, cookies, tokens, feedback tokens or search
//! queries. Errors are short machine codes; upstream failures carry only a
//! generic message and never the raw response body.

use std::collections::HashSet;
use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use crate::auth;
use crate::db::{AddItemResult, CacheStats, HiddenRow, PlaylistItem};
use crate::passkey::{self, Credential};
use crate::state::{AppState, SessionSnapshot};
use crate::webauthn::{self, CeremonyKind, Grant};
use crate::ytmusic::{self, HomeFeed, Track, YtError};

const HOME_TTL: i64 = 15 * 60;
const SEARCH_TTL: i64 = 24 * 60 * 60;
const COVER_TTL: i64 = 30 * 24 * 60 * 60;
const MAX_COVER_BYTES: usize = 2 * 1024 * 1024;

fn json_error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

fn rate_limited(state: &AppState) -> Option<Response> {
    if state.allow_auth_attempt() {
        None
    } else {
        Some(json_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited"))
    }
}

fn require_session(
    state: &AppState,
    headers: &HeaderMap,
    touch: bool,
) -> Result<SessionSnapshot, Response> {
    if state.duplicate_cookie(headers) {
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "ambiguous_session_cookie",
        ));
    }
    state
        .session_from_headers(headers, touch)
        .ok_or_else(|| json_error(StatusCode::UNAUTHORIZED, "unauthenticated"))
}

fn require_step_up(state: &AppState, headers: &HeaderMap) -> Result<SessionSnapshot, Response> {
    let session = require_session(state, headers, true)?;
    if !session.step_up_ok {
        return Err(json_error(StatusCode::FORBIDDEN, "step_up_required"));
    }
    Ok(session)
}

fn now_secs() -> i64 {
    auth::unix_secs(SystemTime::now())
}

fn state_dir(state: &AppState) -> &FsPath {
    FsPath::new(&state.cfg.state_dir)
}

fn response_with_session(state: &AppState, sid: &str, body: serde_json::Value) -> Response {
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        state.session_cookie(Some(sid)),
    );
    no_store(response)
}

fn response_without_session(state: &AppState, body: serde_json::Value) -> Response {
    let mut response = Json(body).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        state.session_cookie(None),
    );
    no_store(response)
}

// --- auth: configuration and dev login -------------------------------------

pub async fn auth_config(State(state): State<Arc<AppState>>) -> Response {
    let has_passkeys = !AppState::lock(&state.store).credentials.is_empty();
    no_store(
        Json(json!({
            "app": "music",
            "dev_auth": state.cfg.dev_auth,
            "rp_id": state.cfg.rp_id,
            "has_passkeys": has_passkeys,
            "user_verification": "required",
            "step_up_window_seconds": auth::STEP_UP_WINDOW.as_secs(),
            "session_idle_seconds": state.cfg.session_idle().as_secs(),
        }))
        .into_response(),
    )
}

#[derive(Deserialize)]
pub struct LoginBody {
    token: String,
}

/// Loopback-only dev login. 404 unless `--dev-auth`.
pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    if !state.cfg.dev_auth {
        return json_error(StatusCode::NOT_FOUND, "not_found");
    }
    if let Some(response) = rate_limited(&state) {
        return response;
    }
    if !auth::ct_eq(&state.token, &body.token) {
        state.audit("login_fail", None, None);
        return json_error(StatusCode::UNAUTHORIZED, "bad_token");
    }
    let (sid, csrf) = state.create_session(&headers, true);
    let prefix = auth::session_prefix(&auth::sha256_hex(&sid));
    state.audit("login_ok", Some(&prefix), None);
    state.audit("session_created", Some(&prefix), None);
    response_with_session(
        &state,
        &sid,
        json!({ "ok": true, "csrf": csrf, "dev": true }),
    )
}

pub async fn me(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match require_session(&state, &headers, true) {
        Ok(session) => Json(json!({
            "authenticated": true,
            "csrf": session.csrf,
            "session": session.prefix(),
            "step_up_ok": session.step_up_ok,
            "last_step_up": session.last_uv,
            "idle_timeout_seconds": state.cfg.session_idle().as_secs(),
            "absolute_timeout_seconds": auth::SESSION_ABSOLUTE.as_secs(),
        }))
        .into_response(),
        Err(response) => response,
    }
}

// --- auth: registration ----------------------------------------------------

#[derive(Deserialize)]
pub struct RegisterStartBody {
    code: Option<String>,
    label: Option<String>,
}

pub async fn register_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<RegisterStartBody>,
) -> Response {
    if let Some(response) = rate_limited(&state) {
        return response;
    }
    let label = passkey::sanitise_label(body.label.as_deref().unwrap_or(""));

    let grant = match body.code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(code) => {
            if state.consume_recovery_grant(code) {
                Grant::Recovery
            } else {
                let consumed =
                    passkey::consume_enroll(state_dir(&state), code, now_secs()).unwrap_or(false);
                if !consumed {
                    state.audit("register_fail", None, None);
                    return json_error(StatusCode::FORBIDDEN, "invalid_code");
                }
                Grant::EnrollCode
            }
        }
        None => match require_step_up(&state, &headers) {
            Ok(_session) => Grant::Session,
            Err(response) => return response,
        },
    };

    let (handle, exclude, first) = {
        let store = AppState::lock(&state.store);
        let handle = match store.user_handle_bytes() {
            Ok(bytes) => match uuid::Uuid::from_slice(&bytes) {
                Ok(uuid) => uuid,
                Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "bad_state"),
            },
            Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "bad_state"),
        };
        let exclude = store
            .credentials
            .iter()
            .map(|entry| entry.passkey.cred_id().clone())
            .collect::<Vec<_>>();
        (handle, exclude, store.credentials.is_empty())
    };

    let (options, state_) = match webauthn::registration_options(&state.webauthn, handle, exclude) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %err, "registration options failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "webauthn_error");
        }
    };
    let ceremony = state.ceremonies.insert(
        CeremonyKind::Register {
            state: Box::new(state_),
            label,
            grant,
        },
        Instant::now(),
    );
    no_store(
        Json(json!({
            "ceremony": ceremony,
            "options": options,
            "first": first,
            "grant": match grant {
                Grant::EnrollCode => "enroll_code",
                Grant::Recovery => "recovery",
                Grant::Session => "session",
            },
        }))
        .into_response(),
    )
}

#[derive(Deserialize)]
pub struct RegisterFinishBody {
    ceremony: String,
    credential: serde_json::Value,
}

pub async fn register_finish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<RegisterFinishBody>,
) -> Response {
    if let Some(response) = rate_limited(&state) {
        return response;
    }
    let ceremony = match state.ceremonies.take(&body.ceremony, Instant::now()) {
        Some(ceremony) => ceremony,
        None => return json_error(StatusCode::BAD_REQUEST, "unknown_ceremony"),
    };
    let (registration, label, grant) = match ceremony.kind {
        CeremonyKind::Register {
            state: registration,
            label,
            grant,
        } => (registration, label, grant),
        _ => return json_error(StatusCode::BAD_REQUEST, "wrong_ceremony"),
    };

    let credential = match webauthn::parse_registration(&body.credential) {
        Ok(credential) => credential,
        Err(code) => return json_error(StatusCode::BAD_REQUEST, &code),
    };
    let passkey = match webauthn::finish_registration(&state.webauthn, &credential, &registration) {
        Ok(passkey) => passkey,
        Err(err) => {
            tracing::warn!(error = %err, "registration verification failed");
            state.audit("register_fail", None, None);
            return json_error(StatusCode::BAD_REQUEST, "registration_failed");
        }
    };

    let now = now_secs();
    let (entry_id, first, had_duplicate) = {
        let mut store = AppState::lock(&state.store);
        if store.find_by_cred_id(passkey.cred_id()).is_some() {
            (String::new(), false, true)
        } else {
            let first = store.credentials.is_empty();
            let id = uuid::Uuid::new_v4().to_string();
            store.credentials.push(Credential {
                id: id.clone(),
                label: label.clone(),
                created: now,
                last_used: None,
                passkey,
            });
            (id, first, false)
        }
    };
    if had_duplicate {
        return json_error(StatusCode::CONFLICT, "duplicate_credential");
    }
    if let Err(err) = AppState::lock(&state.store).save(state_dir(&state)) {
        tracing::warn!(error = %err, "cannot persist credentials");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error");
    }
    state.audit("register", None, None);

    let recovery_code = if first || grant == Grant::Recovery {
        let code = passkey::generate_recovery_code();
        match passkey::write_recovery(state_dir(&state), &code, now) {
            Ok(()) => Some(code),
            Err(err) => {
                tracing::warn!(error = %err, "cannot persist recovery code");
                None
            }
        }
    } else {
        None
    };

    let label_json = label;
    match grant {
        Grant::Session => no_store(
            Json(json!({
                "ok": true,
                "id": entry_id,
                "label": label_json,
                "recovery_code": recovery_code,
                "logged_in": false,
            }))
            .into_response(),
        ),
        Grant::EnrollCode | Grant::Recovery => {
            let (sid, csrf) = state.create_session(&headers, false);
            let prefix = auth::session_prefix(&auth::sha256_hex(&sid));
            state.audit("login_ok", Some(&prefix), None);
            state.audit("session_created", Some(&prefix), None);
            response_with_session(
                &state,
                &sid,
                json!({
                    "ok": true,
                    "id": entry_id,
                    "label": label_json,
                    "recovery_code": recovery_code,
                    "logged_in": true,
                    "csrf": csrf,
                }),
            )
        }
    }
}

// --- auth: login -----------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct LoginStartBody {
    #[serde(default)]
    step_up: bool,
}

pub async fn login_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Option<Json<LoginStartBody>>,
) -> Response {
    if let Some(response) = rate_limited(&state) {
        return response;
    }
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let session_key = if body.step_up {
        match require_session(&state, &headers, false) {
            Ok(session) => Some(session.key),
            Err(response) => return response,
        }
    } else {
        if state.duplicate_cookie(&headers) {
            return json_error(StatusCode::UNAUTHORIZED, "ambiguous_session_cookie");
        }
        None
    };

    let passkeys = AppState::lock(&state.store).passkeys();
    if passkeys.is_empty() {
        return json_error(StatusCode::CONFLICT, "no_passkeys");
    }
    let (options, state_) = match webauthn::authentication_options(&state.webauthn, &passkeys) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %err, "authentication options failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "webauthn_error");
        }
    };
    let ceremony = state.ceremonies.insert(
        CeremonyKind::Login {
            state: Box::new(state_),
            step_up: body.step_up,
            session: session_key,
        },
        Instant::now(),
    );
    no_store(
        Json(json!({
            "ceremony": ceremony,
            "options": options,
            "step_up": body.step_up,
        }))
        .into_response(),
    )
}

#[derive(Deserialize)]
pub struct LoginFinishBody {
    ceremony: String,
    credential: serde_json::Value,
}

pub async fn login_finish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<LoginFinishBody>,
) -> Response {
    if let Some(response) = rate_limited(&state) {
        return response;
    }
    let ceremony = match state.ceremonies.take(&body.ceremony, Instant::now()) {
        Some(ceremony) => ceremony,
        None => return json_error(StatusCode::BAD_REQUEST, "unknown_ceremony"),
    };
    let (authentication, step_up, session_key) = match ceremony.kind {
        CeremonyKind::Login {
            state: authentication,
            step_up,
            session,
        } => (authentication, step_up, session),
        _ => return json_error(StatusCode::BAD_REQUEST, "wrong_ceremony"),
    };

    let current = if step_up {
        match require_session(&state, &headers, false) {
            Ok(session) => Some(session),
            Err(response) => return response,
        }
    } else {
        None
    };
    if let (Some(current), Some(expected)) = (current.as_ref(), session_key.as_ref()) {
        if &current.key != expected {
            state.audit("login_fail", Some(&current.prefix()), None);
            return json_error(StatusCode::UNAUTHORIZED, "session_mismatch");
        }
    }

    let credential = match webauthn::parse_authentication(&body.credential) {
        Ok(credential) => credential,
        Err(code) => return json_error(StatusCode::BAD_REQUEST, &code),
    };
    let result =
        match webauthn::finish_authentication(&state.webauthn, &credential, &authentication) {
            Ok(result) => result,
            Err(err) => {
                tracing::warn!(error = %err, "assertion verification failed");
                state.audit("login_fail", None, None);
                return json_error(StatusCode::UNAUTHORIZED, "assertion_failed");
            }
        };

    let user_handle_ok = {
        let store = AppState::lock(&state.store);
        match (
            credential.get_user_unique_id(),
            store.user_handle_bytes().ok(),
        ) {
            (Some(handle), Some(expected)) => handle == expected.as_slice(),
            (None, _) => true,
            (Some(_), None) => false,
        }
    };
    if !user_handle_ok {
        state.audit("login_fail", None, None);
        return json_error(StatusCode::UNAUTHORIZED, "wrong_user_handle");
    }

    let updated = {
        let mut store = AppState::lock(&state.store);
        match store.find_by_cred_id(result.cred_id()) {
            Some(index) => {
                let entry = &mut store.credentials[index];
                let _ = entry.passkey.update_credential(&result);
                entry.last_used = Some(now_secs());
                true
            }
            None => false,
        }
    };
    if !updated {
        state.audit("login_fail", None, None);
        return json_error(StatusCode::UNAUTHORIZED, "unknown_credential");
    }
    if let Err(err) = AppState::lock(&state.store).save(state_dir(&state)) {
        tracing::warn!(error = %err, "cannot persist credentials");
    }

    match current {
        Some(session) => {
            state.mark_step_up(&session.key);
            state.audit("login_ok", Some(&session.prefix()), None);
            no_store(Json(json!({ "ok": true, "stepped_up": true })).into_response())
        }
        None => {
            let (sid, csrf) = state.create_session(&headers, false);
            let prefix = auth::session_prefix(&auth::sha256_hex(&sid));
            state.audit("login_ok", Some(&prefix), None);
            state.audit("session_created", Some(&prefix), None);
            response_with_session(&state, &sid, json!({ "ok": true, "csrf": csrf }))
        }
    }
}

// --- auth: recovery --------------------------------------------------------

#[derive(Deserialize)]
pub struct RecoverBody {
    recovery_code: String,
}

pub async fn recover(
    State(state): State<Arc<AppState>>,
    Json(body): Json<RecoverBody>,
) -> Response {
    if let Some(response) = rate_limited(&state) {
        return response;
    }
    let consumed =
        passkey::consume_recovery(state_dir(&state), &body.recovery_code, now_secs())
            .unwrap_or(false);
    if !consumed {
        state.audit("recover_fail", None, None);
        return json_error(StatusCode::UNAUTHORIZED, "invalid_recovery_code");
    }
    let grant = state.issue_recovery_grant();
    state.audit("recover", None, None);
    no_store(
        Json(json!({
            "ok": true,
            "grant": grant,
            "expires_in": auth::RECOVERY_GRANT_TTL.as_secs(),
        }))
        .into_response(),
    )
}

// --- auth: sessions --------------------------------------------------------

pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Ok(session) = require_session(&state, &headers, false) {
        state.remove_session(&session.key);
        state.audit("logout", Some(&session.prefix()), None);
    }
    response_without_session(&state, json!({ "ok": true }))
}

pub async fn logout_all(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let session = match require_session(&state, &headers, false) {
        Ok(session) => session,
        Err(response) => return response,
    };
    state.audit("logout_all", Some(&session.prefix()), None);
    state.bump_epoch();
    response_without_session(&state, json!({ "ok": true }))
}

pub async fn list_browser_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let current = match require_session(&state, &headers, true) {
        Ok(session) => session,
        Err(response) => return response,
    };
    let sessions: Vec<serde_json::Value> = state
        .list_sessions()
        .into_iter()
        .map(|session| {
            json!({
                "id": session.prefix(),
                "created": session.created,
                "last_seen": session.last_seen,
                "last_step_up": session.last_uv,
                "user_agent": session.user_agent,
                "current": session.key == current.key,
                "dev": session.dev,
            })
        })
        .collect();
    no_store(Json(json!({ "sessions": sessions })).into_response())
}

pub async fn delete_browser_session(
    State(state): State<Arc<AppState>>,
    Path(prefix): Path<String>,
    headers: HeaderMap,
) -> Response {
    let current = match require_step_up(&state, &headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if prefix.len() < 8
        || prefix.len() > 64
        || !prefix.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return json_error(StatusCode::BAD_REQUEST, "invalid_prefix");
    }
    let matches: Vec<SessionSnapshot> = state
        .list_sessions()
        .into_iter()
        .filter(|session| session.key.starts_with(&prefix))
        .collect();
    match matches.len() {
        0 => json_error(StatusCode::NOT_FOUND, "no_such_session"),
        1 => {
            let target = &matches[0];
            state.remove_session(&target.key);
            state.audit("session_revoked", Some(&target.prefix()), None);
            let mut response = Json(json!({ "ok": true })).into_response();
            if target.key == current.key {
                response.headers_mut().insert(
                    header::SET_COOKIE,
                    state.session_cookie(None),
                );
            }
            no_store(response)
        }
        _ => json_error(StatusCode::CONFLICT, "ambiguous_prefix"),
    }
}

// --- auth: passkeys --------------------------------------------------------

pub async fn list_passkeys(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let store = AppState::lock(&state.store);
    let passkeys: Vec<serde_json::Value> = store
        .credentials
        .iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "label": entry.label,
                "created": entry.created,
                "last_used": entry.last_used,
            })
        })
        .collect();
    no_store(Json(json!({ "passkeys": passkeys })).into_response())
}

pub async fn delete_passkey(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let session = match require_step_up(&state, &headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return json_error(StatusCode::BAD_REQUEST, "invalid_id");
    }
    let removed = {
        let mut store = AppState::lock(&state.store);
        match store.find_by_id(&id) {
            Some(_) if store.credentials.len() <= 1 => {
                return json_error(StatusCode::CONFLICT, "last_passkey")
            }
            Some(index) => {
                store.credentials.remove(index);
                true
            }
            None => false,
        }
    };
    if !removed {
        return json_error(StatusCode::NOT_FOUND, "no_such_passkey");
    }
    if let Err(err) = AppState::lock(&state.store).save(state_dir(&state)) {
        tracing::warn!(error = %err, "cannot persist credentials");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error");
    }
    state.audit("passkey_removed", Some(&session.prefix()), None);
    no_store(Json(json!({ "ok": true })).into_response())
}

// --- music: home and search ------------------------------------------------

fn yt_error_response(err: YtError) -> Response {
    let status = match err {
        YtError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        YtError::NoCookies(_) | YtError::NotSignedIn(_) => StatusCode::SERVICE_UNAVAILABLE,
        YtError::Upstream(_) | YtError::Parse(_) => StatusCode::BAD_GATEWAY,
    };
    let mut response = Json(json!({
        "error": err.code(),
        "message": err.user_message(),
    }))
    .into_response();
    *response.status_mut() = status;
    no_store(response)
}

fn filter_home(mut feed: HomeFeed, hidden: &HashSet<String>) -> HomeFeed {
    for section in &mut feed.sections {
        section.items.retain(|t| {
            !hidden.contains(&t.video_id) && !ytmusic::is_live_station_track(t)
        });
    }
    feed.sections.retain(|s| {
        !s.items.is_empty() && !ytmusic::is_live_station_section(&s.title)
    });
    feed
}

fn filter_tracks(tracks: Vec<Track>, hidden: &HashSet<String>) -> Vec<Track> {
    tracks
        .into_iter()
        .filter(|t| !hidden.contains(&t.video_id) && !ytmusic::is_live_station_track(t))
        .collect()
}

#[derive(Deserialize)]
pub struct HomeQuery {
    refresh: Option<u8>,
}

pub async fn home(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HomeQuery>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let hidden = state.db.hidden_ids().unwrap_or_default();
    let cached = state
        .db
        .kv_get("home")
        .ok()
        .flatten()
        .and_then(|(raw, ts)| serde_json::from_str::<HomeFeed>(&raw).ok().map(|f| (f, ts)));
    let now = now_secs();
    let force = query.refresh.unwrap_or(0) != 0;

    if !force {
        if let Some((feed, ts)) = &cached {
            if now - *ts < HOME_TTL {
                let filtered = filter_home(feed.clone(), &hidden);
                return Json(json!({
                    "sections": filtered.sections,
                    "fetched_at": feed.fetched_at,
                    "cached": true,
                    "stale": false,
                }))
                .into_response();
            }
        }
    }

    match state.yt.home().await {
        Ok(feed) => {
            let filtered = filter_home(feed.clone(), &hidden);
            if let Ok(raw) = serde_json::to_string(&feed) {
                let _ = state.db.kv_set("home", &raw, now);
            }
            Json(json!({
                "sections": filtered.sections,
                "fetched_at": feed.fetched_at,
                "cached": false,
                "stale": false,
            }))
            .into_response()
        }
        Err(err) => {
            if let Some((feed, _)) = cached {
                let filtered = filter_home(feed.clone(), &hidden);
                Json(json!({
                    "sections": filtered.sections,
                    "fetched_at": feed.fetched_at,
                    "cached": true,
                    "stale": true,
                    "warning": err.user_message(),
                }))
                .into_response()
            } else {
                yt_error_response(err)
            }
        }
    }
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    refresh: Option<u8>,
}

#[derive(Serialize, Deserialize)]
struct SearchCache {
    query: String,
    items: Vec<Track>,
    fetched_at: i64,
}

fn normalise_query(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub async fn search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let raw_q = query.q.trim();
    if raw_q.is_empty() || raw_q.chars().count() > 200 {
        return json_error(StatusCode::BAD_REQUEST, "invalid_query");
    }
    let key = normalise_query(raw_q);
    let hidden = state.db.hidden_ids().unwrap_or_default();
    let cached = state
        .db
        .search_get(&key)
        .ok()
        .flatten()
        .and_then(|(raw, ts)| serde_json::from_str::<SearchCache>(&raw).ok().map(|c| (c, ts)));
    let now = now_secs();
    let force = query.refresh.unwrap_or(0) != 0;

    if !force {
        if let Some((cache, ts)) = &cached {
            if now - *ts < SEARCH_TTL {
                let items = filter_tracks(cache.items.clone(), &hidden);
                return Json(json!({
                    "items": items,
                    "fetched_at": cache.fetched_at,
                    "cached": true,
                    "stale": false,
                }))
                .into_response();
            }
        }
    }

    match state.yt.search(raw_q).await {
        Ok(items) => {
            let cache = SearchCache {
                query: raw_q.to_string(),
                items: items.clone(),
                fetched_at: now,
            };
            if let Ok(raw) = serde_json::to_string(&cache) {
                let _ = state.db.search_set(&key, &raw, now);
            }
            let filtered = filter_tracks(items, &hidden);
            Json(json!({
                "items": filtered,
                "fetched_at": now,
                "cached": false,
                "stale": false,
            }))
            .into_response()
        }
        Err(err) => {
            if let Some((cache, _)) = cached {
                let items = filter_tracks(cache.items.clone(), &hidden);
                Json(json!({
                    "items": items,
                    "fetched_at": cache.fetched_at,
                    "cached": true,
                    "stale": true,
                    "warning": err.user_message(),
                }))
                .into_response()
            } else {
                yt_error_response(err)
            }
        }
    }
}

// --- music: feedback and hidden list ---------------------------------------

#[derive(Deserialize)]
pub struct FeedbackBody {
    video_id: String,
    mode: String,
    #[serde(default)]
    feedback_token: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    subtitle: String,
}

pub async fn feedback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<FeedbackBody>,
) -> Response {
    let session = match require_session(&state, &headers, true) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if ytmusic::validate_video_id(&body.video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    let mode = match body.mode.as_str() {
        "dislike" => "dislike",
        "dont_recommend" | "not_interested" => "dont_recommend",
        _ => return json_error(StatusCode::BAD_REQUEST, "invalid_mode"),
    };
    let token = body
        .feedback_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());

    let remote_result = if mode == "dislike" {
        state.yt.dislike(&body.video_id).await
    } else if let Some(token) = token {
        state.yt.feedback(token).await
    } else {
        // Search results and older responses have no feedbackToken; a dislike
        // is the closest signal YouTube accepts for that video.
        state.yt.dislike(&body.video_id).await
    };

    let (remote, warning) = match remote_result {
        Ok(()) => (true, None),
        Err(err) => {
            tracing::warn!(video_id = %body.video_id, code = err.code(), "youtube feedback failed");
            (false, Some(err.user_message()))
        }
    };

    let row = HiddenRow {
        video_id: body.video_id.clone(),
        title: if body.title.trim().is_empty() {
            body.video_id.clone()
        } else {
            body.title.trim().chars().take(300).collect()
        },
        artist: body.subtitle.trim().chars().take(300).collect(),
        reason: mode.to_string(),
        created_at: now_secs(),
    };
    if let Err(err) = state.db.add_hidden(&row) {
        tracing::warn!(video_id = %body.video_id, error = %err, "cannot store hidden track");
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error");
    }
    state.audit("track_hidden", Some(&session.prefix()), Some(mode));
    let mut response = Json(json!({
        "ok": true,
        "hidden": true,
        "remote": remote,
        "warning": warning,
    }))
    .into_response();
    response = no_store(response);
    response
}

pub async fn list_hidden(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    match state.db.list_hidden() {
        Ok(items) => no_store(Json(json!({ "items": items })).into_response()),
        Err(err) => {
            tracing::warn!(error = %err, "cannot list hidden tracks");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

pub async fn delete_hidden(
    State(state): State<Arc<AppState>>,
    Path(video_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let session = match require_session(&state, &headers, true) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if ytmusic::validate_video_id(&video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    match state.db.remove_hidden(&video_id) {
        Ok(removed) if removed => {
            state.audit("track_unhidden", Some(&session.prefix()), None);
            no_store(Json(json!({ "ok": true })).into_response())
        }
        Ok(_) => json_error(StatusCode::NOT_FOUND, "no_such_hidden"),
        Err(err) => {
            tracing::warn!(error = %err, "cannot remove hidden track");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

// --- music: playlists ------------------------------------------------------

fn valid_playlist_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 80
        || trimmed.chars().any(|c| c.is_control())
    {
        return None;
    }
    Some(trimmed.to_string())
}

pub async fn list_playlists(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    match state.db.list_playlists() {
        Ok(playlists) => no_store(Json(json!({ "playlists": playlists })).into_response()),
        Err(err) => {
            tracing::warn!(error = %err, "cannot list playlists");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

#[derive(Deserialize)]
pub struct PlaylistCreateBody {
    name: String,
}

pub async fn create_playlist(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<PlaylistCreateBody>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let Some(name) = valid_playlist_name(&body.name) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_name");
    };
    match state.db.create_playlist(&name, now_secs()) {
        Ok(Some(id)) => no_store(
            Json(json!({ "ok": true, "playlist": { "id": id, "name": name, "track_count": 0 } }))
                .into_response(),
        ),
        Ok(None) => json_error(StatusCode::CONFLICT, "playlist_exists"),
        Err(err) => {
            tracing::warn!(error = %err, "cannot create playlist");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

pub async fn get_playlist(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    match state.db.get_playlist(id) {
        Ok(Some(playlist)) => no_store(Json(playlist).into_response()),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "playlist_not_found"),
        Err(err) => {
            tracing::warn!(error = %err, "cannot read playlist");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

pub async fn delete_playlist(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    let session = match require_session(&state, &headers, true) {
        Ok(session) => session,
        Err(response) => return response,
    };
    match state.db.delete_playlist(id) {
        Ok(true) => {
            state.audit("playlist_deleted", Some(&session.prefix()), Some(&id.to_string()));
            no_store(Json(json!({ "ok": true })).into_response())
        }
        Ok(false) => json_error(StatusCode::NOT_FOUND, "playlist_not_found"),
        Err(err) => {
            tracing::warn!(error = %err, "cannot delete playlist");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

#[derive(Deserialize)]
pub struct PlaylistAddBody {
    video_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    feedback_token: Option<String>,
}

pub async fn add_playlist_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Json(body): Json<PlaylistAddBody>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    if ytmusic::validate_video_id(&body.video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    let title_text = body.title.trim();
    let title = if title_text.is_empty() {
        body.video_id.clone()
    } else {
        title_text.chars().take(500).collect()
    };
    let subtitle = body.subtitle.trim().chars().take(500).collect();
    let thumbnail = body.thumbnail.as_deref().map(str::trim).and_then(|url| {
        if (url.starts_with("https://") || url.starts_with("http://")) && url.len() <= 2000 {
            Some(url.to_string())
        } else {
            None
        }
    });
    let feedback_token = body.feedback_token.as_deref().map(str::trim).and_then(|token| {
        if !token.is_empty() && token.len() <= 4096 {
            Some(token.to_string())
        } else {
            None
        }
    });
    let item = PlaylistItem {
        video_id: body.video_id,
        title,
        subtitle,
        thumbnail,
        feedback_token,
    };
    match state.db.add_playlist_item(id, &item, now_secs()) {
        Ok(AddItemResult::Added) => no_store(
            Json(json!({ "ok": true, "added": true })).into_response(),
        ),
        Ok(AddItemResult::AlreadyPresent) => no_store(
            Json(json!({ "ok": true, "added": false })).into_response(),
        ),
        Ok(AddItemResult::NoPlaylist) => {
            json_error(StatusCode::NOT_FOUND, "playlist_not_found")
        }
        Err(err) => {
            tracing::warn!(error = %err, "cannot add playlist item");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

pub async fn remove_playlist_item(
    State(state): State<Arc<AppState>>,
    Path((id, video_id)): Path<(i64, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    if ytmusic::validate_video_id(&video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    match state.db.remove_playlist_item(id, &video_id, now_secs()) {
        Ok(true) => no_store(Json(json!({ "ok": true })).into_response()),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "playlist_item_not_found"),
        Err(err) => {
            tracing::warn!(error = %err, "cannot remove playlist item");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
        }
    }
}

// --- music: shuffle suggestions --------------------------------------------

#[derive(Deserialize)]
pub struct ShuffleQuery {
    count: Option<usize>,
    exclude: Option<String>,
    refresh: Option<u8>,
}

fn unique_home_tracks(feed: &HomeFeed, hidden: &HashSet<String>) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for section in &feed.sections {
        if ytmusic::is_live_station_section(&section.title) {
            continue;
        }
        for track in &section.items {
            if hidden.contains(&track.video_id) || ytmusic::is_live_station_track(track) {
                continue;
            }
            if seen.insert(track.video_id.clone()) {
                out.push(track.clone());
            }
        }
    }
    out
}

pub async fn shuffle(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ShuffleQuery>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let count = query.count.unwrap_or(20).clamp(1, 50);
    let mut exclude_ids = HashSet::new();
    if let Some(raw) = query.exclude.as_deref() {
        for id in raw.split(',').take(500) {
            let id = id.trim();
            if ytmusic::validate_video_id(id).is_ok() {
                exclude_ids.insert(id.to_string());
            }
        }
    }
    let hidden = state.db.hidden_ids().unwrap_or_default();
    let cached = state
        .db
        .kv_get("home")
        .ok()
        .flatten()
        .and_then(|(raw, ts)| serde_json::from_str::<HomeFeed>(&raw).ok().map(|f| (f, ts)));
    let now = now_secs();
    let force = query.refresh.unwrap_or(0) != 0;
    let mut feed: Option<HomeFeed> = None;
    let mut warning: Option<String> = None;
    let mut refreshed = false;

    if !force {
        if let Some((cached_feed, ts)) = &cached {
            if now - *ts < HOME_TTL {
                feed = Some(cached_feed.clone());
            }
        }
    }
    if feed.is_none() {
        match state.yt.home().await {
            Ok(live) => {
                if let Ok(raw) = serde_json::to_string(&live) {
                    let _ = state.db.kv_set("home", &raw, now);
                }
                feed = Some(live);
                refreshed = true;
            }
            Err(err) => {
                if let Some((cached_feed, _)) = &cached {
                    warning = Some(err.user_message());
                    feed = Some(cached_feed.clone());
                } else {
                    return yt_error_response(err);
                }
            }
        }
    }

    let pool = feed
        .as_ref()
        .map(|f| unique_home_tracks(f, &hidden))
        .unwrap_or_default();
    if pool.is_empty() {
        return no_store(
            Json(json!({
                "items": [],
                "refreshed": refreshed,
                "warning": warning,
                "total": 0,
            }))
            .into_response(),
        );
    }
    let mut rng = rand::thread_rng();
    let mut unseen: Vec<Track> = pool
        .iter()
        .filter(|t| !exclude_ids.contains(&t.video_id))
        .cloned()
        .collect();
    let mut seen: Vec<Track> = pool
        .iter()
        .filter(|t| exclude_ids.contains(&t.video_id))
        .cloned()
        .collect();
    unseen.shuffle(&mut rng);
    seen.shuffle(&mut rng);
    let mut items: Vec<Track> = unseen.into_iter().take(count).collect();
    if items.len() < count {
        let remaining = count - items.len();
        items.extend(seen.into_iter().take(remaining));
    }
    let total = pool.len();
    no_store(
        Json(json!({
            "items": items,
            "refreshed": refreshed,
            "warning": warning,
            "total": total,
        }))
        .into_response(),
    )
}

// --- music: cover cache ----------------------------------------------------

#[derive(Deserialize)]
pub struct CoverQuery {
    url: String,
}

fn cover_cache_headers(ctype: &str, max_age: u64) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(ctype) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_str(&format!("private, max-age={max_age}")).unwrap(),
    );
    headers
}

pub async fn cover(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<CoverQuery>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let loopback_test = state.cfg.dev_auth || crate::config::is_loopback_origin(&state.cfg.origin);
    if !ytmusic::cover_url_allowed(&query.url, loopback_test) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_url");
    }
    let hash = auth::sha256_hex(&query.url);
    let covers_dir = state.data_dir.join("covers");
    let path = covers_dir.join(&hash);
    let now = now_secs();
    let existing = state
        .db
        .cover_get(&hash)
        .ok()
        .flatten()
        .filter(|(_, _, fetched)| now - *fetched < COVER_TTL);

    if let Some((_, ctype, _)) = &existing {
        if let Ok(bytes) = tokio::fs::read(&path).await {
            let mut response = Response::new(Body::from(bytes));
            *response.headers_mut() = cover_cache_headers(ctype, COVER_TTL as u64);
            return response;
        }
    }

    let fetched = async {
        let response = state
            .http
            .get(&query.url)
            .header(reqwest::header::ACCEPT, "image/avif,image/webp,image/*,*/*;q=0.8")
            .send()
            .await
            .map_err(|_| "cover request failed".to_string())?;
        if !response.status().is_success() {
            return Err(format!("cover HTTP {}", response.status().as_u16()));
        }
        if let Some(len) = response.content_length() {
            if len as usize > MAX_COVER_BYTES {
                return Err("cover too large".to_string());
            }
        }
        let ctype = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !ctype.starts_with("image/") || ctype.len() > 80 {
            return Err("cover is not an image".to_string());
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "cover stream failed".to_string())?;
            if bytes.len() + chunk.len() > MAX_COVER_BYTES {
                return Err("cover too large".to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err("cover is empty".to_string());
        }
        Ok::<(Vec<u8>, String), String>((bytes, ctype))
    }
    .await;

    match fetched {
        Ok((bytes, ctype)) => {
            let _ = tokio::fs::create_dir_all(&covers_dir).await;
            let tmp = covers_dir.join(format!(".{hash}.{}.tmp", auth::random_hex(4)));
            if tokio::fs::write(&tmp, &bytes).await.is_ok() {
                if tokio::fs::rename(&tmp, &path).await.is_ok() {
                    let _ = state
                        .db
                        .cover_set(&hash, &query.url, &ctype, now, bytes.len() as i64);
                } else {
                    let _ = tokio::fs::remove_file(&tmp).await;
                }
            }
            let mut response = Response::new(Body::from(bytes));
            *response.headers_mut() = cover_cache_headers(&ctype, COVER_TTL as u64);
            response
        }
        Err(message) => {
            // Fall back to a stale cached file if one exists.
            if let Ok(Some((_, ctype, _))) = state.db.cover_get(&hash) {
                if let Ok(bytes) = tokio::fs::read(&path).await {
                    let mut response = Response::new(Body::from(bytes));
                    *response.headers_mut() = cover_cache_headers(&ctype, 0);
                    return response;
                }
            }
            tracing::warn!(error = %message, "cover fetch failed");
            json_error(StatusCode::BAD_GATEWAY, "cover_failed")
        }
    }
}

// --- music: audio preparation, status and streaming ------------------------

#[derive(Deserialize, Default)]
pub struct PrepareBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
}

pub async fn prepare_track(
    State(state): State<Arc<AppState>>,
    Path(video_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<PrepareBody>>,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    if ytmusic::validate_video_id(&video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let status = state
        .downloads
        .prepare(&video_id, &body.title, &body.artist);
    no_store(Json(status).into_response())
}

pub async fn track_status(
    State(state): State<Arc<AppState>>,
    Path(video_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    if ytmusic::validate_video_id(&video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    no_store(Json(state.downloads.status(&video_id)).into_response())
}

fn parse_range(raw: &str, len: u64) -> Result<(u64, u64), ()> {
    let raw = raw.trim();
    let spec = raw.strip_prefix("bytes=").ok_or(())?;
    let first = spec.split(',').next().unwrap_or("").trim();
    let (start_s, end_s) = first.split_once('-').ok_or(())?;
    if len == 0 {
        return Err(());
    }
    if start_s.is_empty() {
        // suffix range: bytes=-N
        let suffix: u64 = end_s.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = len.saturating_sub(suffix);
        return Ok((start, len - 1));
    }
    let start: u64 = start_s.parse().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if end_s.is_empty() {
        len - 1
    } else {
        let requested: u64 = end_s.parse().map_err(|_| ())?;
        if requested < start {
            return Err(());
        }
        requested.min(len - 1)
    };
    Ok((start, end))
}

pub async fn audio(
    State(state): State<Arc<AppState>>,
    Path(video_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    if ytmusic::validate_video_id(&video_id).is_err() {
        return json_error(StatusCode::BAD_REQUEST, "invalid_video_id");
    }
    let Some(path) = state.downloads.audio_file(&video_id) else {
        return json_error(StatusCode::NOT_FOUND, "not_cached");
    };
    let meta = match tokio::fs::metadata(&path).await {
        Ok(meta) => meta,
        Err(_) => return json_error(StatusCode::NOT_FOUND, "not_cached"),
    };
    let len = meta.len();
    if len == 0 {
        return json_error(StatusCode::NOT_FOUND, "not_cached");
    }

    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|raw| parse_range(raw, len));
    let (start, end, partial) = match range {
        None => (0, len - 1, false),
        Some(Ok((start, end))) => (start, end, true),
        Some(Err(())) => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{len}")).unwrap(),
            );
            return response;
        }
    };
    let length = end - start + 1;

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return json_error(StatusCode::NOT_FOUND, "not_cached"),
    };
    if start > 0 {
        if file.seek(SeekFrom::Start(start)).await.is_err() {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "read_error");
        }
    }
    let stream = ReaderStream::new(file.take(length));
    let body = Body::from_stream(stream);
    let status = if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let h = response.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4"));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).unwrap(),
    );
    if partial {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")).unwrap(),
        );
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400, immutable"),
    );
    let _ = state.db.touch_played(&video_id, now_secs());
    response
}

// --- music: cache management -----------------------------------------------

pub async fn cache_info(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = require_session(&state, &headers, true) {
        return response;
    }
    let stats = state
        .db
        .audio_stats()
        .unwrap_or(CacheStats {
            audio_count: 0,
            audio_bytes: 0,
            cover_count: 0,
        });
    let hidden_count = state
        .db
        .hidden_ids()
        .map(|set| set.len())
        .unwrap_or(0);
    no_store(
        Json(json!({
            "audio_count": stats.audio_count,
            "audio_bytes": stats.audio_bytes,
            "cover_count": stats.cover_count,
            "hidden_count": hidden_count,
            "cache_limit_bytes": state.cfg.cache_max_bytes(),
        }))
        .into_response(),
    )
}

pub async fn clear_audio_cache(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let session = match require_session(&state, &headers, true) {
        Ok(session) => session,
        Err(response) => return response,
    };
    match state.downloads.clear_audio() {
        Ok(freed) => {
            state.audit("audio_cache_cleared", Some(&session.prefix()), None);
            no_store(Json(json!({ "ok": true, "bytes_freed": freed })).into_response())
        }
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ytmusic::{HomeSection, Track};

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-9", 100), Ok((0, 9)));
        assert_eq!(parse_range("bytes=10-", 100), Ok((10, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Ok((90, 99)));
        assert_eq!(parse_range("bytes=0-999", 100), Ok((0, 99)));
        assert_eq!(parse_range("bytes=100-", 100), Err(()));
        assert_eq!(parse_range("bytes=5-4", 100), Err(()));
        assert_eq!(parse_range("bytes=-0", 100), Err(()));
        assert_eq!(parse_range("items=0-1", 100), Err(()));
        assert_eq!(parse_range("bytes=abc", 100), Err(()));
        assert_eq!(parse_range("bytes=0-0", 0), Err(()));
    }

    #[test]
    fn hidden_tracks_are_filtered_from_home_and_search() {
        let track = |id: &str| Track {
            video_id: id.to_string(),
            title: id.to_string(),
            subtitle: String::new(),
            thumbnail: None,
            feedback_token: None,
        };
        let feed = HomeFeed {
            sections: vec![
                HomeSection {
                    title: "A".into(),
                    items: vec![track("AAAAAAAAAAA"), track("BBBBBBBBBBB")],
                },
                HomeSection {
                    title: "B".into(),
                    items: vec![track("CCCCCCCCCCC")],
                },
            ],
            fetched_at: 1,
        };
        let hidden: HashSet<String> = ["AAAAAAAAAAA".to_string(), "CCCCCCCCCCC".to_string()]
            .into_iter()
            .collect();
        let filtered = filter_home(feed, &hidden);
        assert_eq!(filtered.sections.len(), 1);
        assert_eq!(filtered.sections[0].title, "A");
        assert_eq!(filtered.sections[0].items.len(), 1);
        assert_eq!(filtered.sections[0].items[0].video_id, "BBBBBBBBBBB");
        let tracks = filter_tracks(vec![track("AAAAAAAAAAA"), track("BBBBBBBBBBB")], &hidden);
        assert_eq!(tracks.len(), 1);
    }

    #[test]
    fn live_stations_are_filtered_from_home_and_shuffle() {
        let live = Track {
            video_id: "LLLLLLLLLLL".into(), title: "Station".into(),
            subtitle: "Artist L • 104 watching".into(), thumbnail: None, feedback_token: None,
        };
        let normal = Track {
            video_id: "AAAAAAAAAAA".into(), title: "Song".into(),
            subtitle: "Artist • 3:20".into(), thumbnail: None, feedback_token: None,
        };
        let feed = HomeFeed {
            sections: vec![
                HomeSection { title: "Listen together".into(), items: vec![live.clone()] },
                HomeSection { title: "Song mixes".into(), items: vec![live.clone(), normal.clone()] },
            ],
            fetched_at: 1,
        };
        let hidden = HashSet::new();
        let filtered = filter_home(feed.clone(), &hidden);
        assert_eq!(filtered.sections.len(), 1);
        assert_eq!(filtered.sections[0].title, "Song mixes");
        assert_eq!(filtered.sections[0].items.len(), 1);
        assert_eq!(filtered.sections[0].items[0].video_id, "AAAAAAAAAAA");
        assert_eq!(filter_tracks(vec![live.clone(), normal.clone()], &hidden).len(), 1);
        assert_eq!(unique_home_tracks(&feed, &hidden).len(), 1);
    }

    #[test]
    fn query_normalisation() {
        assert_eq!(normalise_query("  Fairuz   Kifak  "), "fairuz kifak");
        assert_eq!(normalise_query("LoFi"), "lofi");
    }

    #[test]
    fn playlist_names_are_trimmed_and_validated() {
        assert_eq!(valid_playlist_name("  Road Trip  ").as_deref(), Some("Road Trip"));
        assert_eq!(valid_playlist_name(""), None);
        assert_eq!(valid_playlist_name("   "), None);
        assert_eq!(valid_playlist_name(&"x".repeat(81)), None);
        assert_eq!(valid_playlist_name("bad\nname"), None);
    }
}
