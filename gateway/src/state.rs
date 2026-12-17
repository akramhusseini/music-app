use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Instant, SystemTime};

use axum::http::{HeaderMap, HeaderValue};
use webauthn_rs::prelude::Webauthn;

use crate::auth::{self, CookieLookup, RateLimiter, Session};
use crate::config::Config;
use crate::db::Db;
use crate::download::{DownloadConfig, DownloadManager};
use crate::passkey::{self, Store};
use crate::webauthn::Ceremonies;
use crate::ytmusic::YtMusicClient;

/// A read-only view of a session, safe to hand to handlers.
#[derive(Clone)]
pub struct SessionSnapshot {
    /// SHA-256 of the cookie value (the map key).
    pub key: String,
    pub csrf: String,
    pub created: i64,
    pub last_seen: i64,
    /// Unix seconds of the last passkey assertion, if any.
    pub last_uv: Option<i64>,
    pub user_agent: String,
    pub step_up_ok: bool,
    pub dev: bool,
}

impl SessionSnapshot {
    /// Eight hex characters, the only form that appears in logs and the UI.
    pub fn prefix(&self) -> String {
        auth::session_prefix(&self.key)
    }
}

pub struct AppState {
    pub cfg: Config,
    /// Dev token (hex). Empty unless `--dev-auth`.
    pub token: String,
    /// key = SHA-256(session id), value = session.
    pub sessions: Mutex<HashMap<String, Session>>,
    /// Global auth rate limiter (all auth endpoints share it).
    pub limiter: Mutex<RateLimiter>,
    pub webauthn: Webauthn,
    /// Passkeys + installation user handle (file-backed).
    pub store: Mutex<Store>,
    pub ceremonies: Ceremonies,
    /// Recovery grants (10 min, single use) -> expiry.
    pub recovery_grants: Mutex<HashMap<String, Instant>>,
    /// Revocation epoch: a session is dead when the epoch moved on.
    epoch: AtomicU64,
    /// SQLite cache and local state.
    pub db: Db,
    /// Signed-in YouTube Music client.
    pub yt: YtMusicClient,
    /// Audio download manager.
    pub downloads: DownloadManager,
    /// HTTP client for bounded cover fetches.
    pub http: reqwest::Client,
    pub data_dir: PathBuf,
}

impl AppState {
    pub fn new(cfg: Config) -> Result<Self, Box<dyn Error>> {
        let state_dir = auth::ensure_state_dir(Path::new(&cfg.state_dir))?;
        let data_dir = PathBuf::from(&cfg.data_dir);
        fs::create_dir_all(&data_dir)?;
        let _ = fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700));
        for sub in ["audio", "covers", "tmp", "yt-dlp-cache", "cache", "deno-cache"] {
            let p = data_dir.join(sub);
            fs::create_dir_all(&p)?;
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
        }
        let token = if cfg.dev_auth {
            auth::load_or_create_dev_token(&state_dir)?
        } else {
            String::new()
        };
        let webauthn = crate::webauthn::build(&cfg.rp_id, &cfg.origin)?;
        let store = passkey::load_or_create_store(&state_dir)?;
        let epoch = passkey::read_epoch(&state_dir);
        let limiter = RateLimiter::new(cfg.auth_limit_per_min, cfg.auth_limit_per_hour);
        let db = Db::open(&data_dir.join("music.db"))?;
        let cookies_file = cfg.cookies_file.as_ref().map(PathBuf::from);
        let yt = YtMusicClient::new(
            &cfg.yt_base_url,
            PathBuf::from(&cfg.firefox_home),
            cookies_file.clone(),
        )?;
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .user_agent("Mozilla/5.0 (X11; Linux x86_64; rv:143.0) Gecko/20100101 Firefox/143.0")
            .build()?;
        let downloads = DownloadManager::new(
            db.clone(),
            DownloadConfig {
                data_dir: data_dir.clone(),
                yt_dlp: cfg.yt_dlp.clone(),
                ffmpeg: cfg.ffmpeg.clone(),
                deno: cfg.deno.clone(),
                cookies_file,
                cache_max_bytes: cfg.cache_max_bytes(),
            },
        );
        Ok(Self {
            cfg,
            token,
            sessions: Mutex::new(HashMap::new()),
            limiter: Mutex::new(limiter),
            webauthn,
            store: Mutex::new(store),
            ceremonies: Ceremonies::new(),
            recovery_grants: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(epoch),
            db,
            yt,
            downloads,
            http,
            data_dir,
        })
    }

    /// Lock a std mutex, recovering from a poisoned mutex.
    pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn state_dir(&self) -> &Path {
        Path::new(&self.cfg.state_dir)
    }

    /// Current revocation epoch, adopting a newer value written by the CLI.
    pub fn current_epoch(&self) -> u64 {
        let from_file = passkey::read_epoch(self.state_dir());
        self.epoch.fetch_max(from_file, Ordering::Relaxed);
        self.epoch.load(Ordering::Relaxed)
    }

    /// Invalidate every session (logout-all).
    pub fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn valid(&self, session: &Session, epoch: u64, now: SystemTime) -> bool {
        session.epoch == epoch && !session.expired(now, self.cfg.session_idle())
    }

    pub fn validate_cookie(&self, value: &str, touch: bool) -> Option<SessionSnapshot> {
        let key = auth::sha256_hex(value);
        self.validate_key(&key, touch)
    }

    pub fn validate_key(&self, key: &str, touch: bool) -> Option<SessionSnapshot> {
        let now = SystemTime::now();
        let epoch = self.current_epoch();
        let mut sessions = Self::lock(&self.sessions);
        sessions.retain(|_, session| session.epoch == epoch);
        let session = sessions.get_mut(key)?;
        if !self.valid(session, epoch, now) {
            sessions.remove(key);
            return None;
        }
        if touch {
            session.last_seen = now;
        }
        Some(SessionSnapshot {
            key: key.to_string(),
            csrf: session.csrf.clone(),
            created: auth::unix_secs(session.created),
            last_seen: auth::unix_secs(session.last_seen),
            last_uv: session.last_uv.map(auth::unix_secs),
            user_agent: session.user_agent.clone(),
            step_up_ok: session.step_up_ok(now, self.cfg.step_up_window()),
            dev: session.dev,
        })
    }

    pub fn session_from_headers(&self, headers: &HeaderMap, touch: bool) -> Option<SessionSnapshot> {
        match auth::cookie_lookup(headers, self.cfg.cookie_name()) {
            CookieLookup::Single(value) => self.validate_cookie(&value, touch),
            CookieLookup::Absent | CookieLookup::Duplicate => None,
        }
    }

    pub fn current_csrf(&self, headers: &HeaderMap) -> Option<String> {
        self.session_from_headers(headers, true).map(|s| s.csrf)
    }

    pub fn duplicate_cookie(&self, headers: &HeaderMap) -> bool {
        auth::cookie_lookup(headers, self.cfg.cookie_name()) == CookieLookup::Duplicate
    }

    pub fn create_session(&self, headers: &HeaderMap, dev: bool) -> (String, String) {
        let sid = auth::random_hex(32);
        let csrf = auth::random_hex(32);
        let now = SystemTime::now();
        let epoch = self.current_epoch();
        let session = Session {
            csrf: csrf.clone(),
            created: now,
            last_seen: now,
            last_uv: Some(now),
            user_agent: auth::ua_summary(headers),
            epoch,
            dev,
        };
        let key = auth::sha256_hex(&sid);
        Self::lock(&self.sessions).insert(key, session);
        (sid, csrf)
    }

    pub fn session_cookie(&self, sid: Option<&str>) -> HeaderValue {
        let name = self.cfg.cookie_name();
        let value = match sid {
            Some(sid) => sid.to_string(),
            None => String::new(),
        };
        let mut cookie = format!("{name}={value}; Path=/; HttpOnly; SameSite=Strict");
        if sid.is_none() {
            cookie.push_str("; Max-Age=0");
        }
        if !self.cfg.insecure_cookie {
            cookie.push_str("; Secure");
        }
        HeaderValue::from_str(&cookie).expect("cookie is ASCII")
    }

    pub fn allow_auth_attempt(&self) -> bool {
        Self::lock(&self.limiter).allow(Instant::now())
    }

    pub fn remove_session(&self, key: &str) -> bool {
        Self::lock(&self.sessions).remove(key).is_some()
    }

    pub fn list_sessions(&self) -> Vec<SessionSnapshot> {
        let now = SystemTime::now();
        let epoch = self.current_epoch();
        let mut sessions = Self::lock(&self.sessions);
        sessions.retain(|_, session| self.valid(session, epoch, now));
        let mut out: Vec<SessionSnapshot> = sessions
            .iter()
            .map(|(key, session)| SessionSnapshot {
                key: key.clone(),
                csrf: session.csrf.clone(),
                created: auth::unix_secs(session.created),
                last_seen: auth::unix_secs(session.last_seen),
                last_uv: session.last_uv.map(auth::unix_secs),
                user_agent: session.user_agent.clone(),
                step_up_ok: session.step_up_ok(now, self.cfg.step_up_window()),
                dev: session.dev,
            })
            .collect();
        out.sort_by_key(|session| session.created);
        out
    }

    pub fn mark_step_up(&self, key: &str) -> bool {
        let mut sessions = Self::lock(&self.sessions);
        match sessions.get_mut(key) {
            Some(session) => {
                session.last_uv = Some(SystemTime::now());
                true
            }
            None => false,
        }
    }

    pub fn issue_recovery_grant(&self) -> String {
        let token = auth::random_hex(16);
        let now = Instant::now();
        let mut grants = Self::lock(&self.recovery_grants);
        grants.retain(|_, expires| *expires > now);
        grants.insert(token.clone(), now + auth::RECOVERY_GRANT_TTL);
        token
    }

    pub fn consume_recovery_grant(&self, token: &str) -> bool {
        let now = Instant::now();
        let mut grants = Self::lock(&self.recovery_grants);
        grants.retain(|_, expires| *expires > now);
        match grants.remove(token) {
            Some(expires) => expires > now,
            None => false,
        }
    }

    /// Append to the audit log; failures are logged (metadata only) not fatal.
    pub fn audit(&self, event: &str, prefix: Option<&str>, detail: Option<&str>) {
        if let Err(err) = passkey::audit(self.state_dir(), event, prefix, detail) {
            tracing::warn!(error = %err, event = %event, "cannot append to the audit log");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config as GwConfig;
    use clap::Parser;
    use std::sync::Arc;

    fn state() -> (std::path::PathBuf, Arc<AppState>) {
        let base = std::env::temp_dir().join(format!(
            "music-app-state-test-{}",
            auth::random_hex(8)
        ));
        let args = vec![
            "music-app".to_string(),
            "--dev-auth".to_string(),
            "--insecure-cookie".to_string(),
            "--origin".to_string(),
            "http://localhost:18453".to_string(),
            "--rp-id".to_string(),
            "localhost".to_string(),
            "--state-dir".to_string(),
            base.join("state").to_string_lossy().to_string(),
            "--data-dir".to_string(),
            base.join("data").to_string_lossy().to_string(),
            "--firefox-home".to_string(),
            base.join("home").to_string_lossy().to_string(),
        ];
        let cfg = GwConfig::parse_from(args).finalize();
        cfg.validate_serve().unwrap();
        let state = Arc::new(AppState::new(cfg).unwrap());
        (base, state)
    }

    fn headers_with(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(axum::http::header::COOKIE, cookie.parse().unwrap());
        headers
    }

    #[test]
    fn session_lifecycle_and_cookie_name() {
        let (base, state) = state();
        assert_eq!(state.cfg.cookie_name(), "msess");
        let headers = headers_with("");
        let (sid, csrf) = state.create_session(&headers, true);
        assert_eq!(state.validate_cookie(&sid, false).unwrap().csrf, csrf);
        let cookie = headers_with(&format!("msess={sid}"));
        assert!(state.session_from_headers(&cookie, false).is_some());
        let other = headers_with(&format!("__Host-msess={sid}"));
        assert!(state.session_from_headers(&other, false).is_none());
        assert!(state.remove_session(&auth::sha256_hex(&sid)));
        assert!(state.validate_cookie(&sid, false).is_none());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn duplicate_cookies_are_not_a_session() {
        let (base, state) = state();
        let (sid, _) = state.create_session(&HeaderMap::new(), true);
        let mut headers = HeaderMap::new();
        headers.append(
            axum::http::header::COOKIE,
            format!("msess={sid}").parse().unwrap(),
        );
        headers.append(
            axum::http::header::COOKIE,
            format!("msess={sid}").parse().unwrap(),
        );
        assert!(state.session_from_headers(&headers, false).is_none());
        assert!(state.duplicate_cookie(&headers));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn logout_all_revokes_every_session() {
        let (base, state) = state();
        let (sid_a, _) = state.create_session(&HeaderMap::new(), true);
        let (sid_b, _) = state.create_session(&HeaderMap::new(), true);
        assert_eq!(state.list_sessions().len(), 2);
        state.bump_epoch();
        assert!(state.validate_cookie(&sid_a, false).is_none());
        assert!(state.validate_cookie(&sid_b, false).is_none());
        assert!(state.list_sessions().is_empty());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn epoch_file_revocation_is_picked_up() {
        let (base, state) = state();
        let (sid, _) = state.create_session(&HeaderMap::new(), true);
        assert!(state.validate_cookie(&sid, false).is_some());
        passkey::bump_epoch(Path::new(&state.cfg.state_dir)).unwrap();
        assert!(state.validate_cookie(&sid, false).is_none());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn recovery_grants_are_single_use() {
        let (base, state) = state();
        let token = state.issue_recovery_grant();
        assert!(state.consume_recovery_grant(&token));
        assert!(!state.consume_recovery_grant(&token));
        std::fs::remove_dir_all(base).unwrap();
    }
}
