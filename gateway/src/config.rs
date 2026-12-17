use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};

/// Configuration for the music gateway.
///
/// Serve arguments live on the top level so the binary can also expose
/// maintenance subcommands (run by the operator in a shell, never over HTTP).
#[derive(Parser, Clone, Debug)]
#[command(
    name = "music-app",
    version,
    about = "Private YouTube Music player (passkey auth)"
)]
pub struct Config {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Listen address. Only loopback addresses are accepted.
    #[arg(long, default_value = "127.0.0.1:8453")]
    pub bind: String,

    /// Directory with the built frontend (index.html, music_web.js, wasm).
    #[arg(long, default_value = "web/dist")]
    pub static_dir: PathBuf,

    /// Exact Origin value allowed for state-changing requests.
    #[arg(long, default_value = "http://localhost:8453")]
    pub origin: String,

    /// WebAuthn relying-party id (a suffix of the origin host).
    #[arg(long, default_value = "localhost")]
    pub rp_id: String,

    /// Accepted Host header values (repeatable). Defaults to the bind address
    /// and the origin's host[:port].
    #[arg(long = "allowed-host")]
    pub allowed_hosts: Vec<String>,

    /// State directory (credentials, codes, audit log). `~` is expanded.
    /// Also accepted after a subcommand.
    #[arg(long, default_value = "~/.local/state/music-app", global = true)]
    pub state_dir: String,

    /// Data directory (SQLite cache, audio, covers). `~` is expanded.
    #[arg(long, default_value = "~/.local/share/music-app", global = true)]
    pub data_dir: String,

    /// Home directory used to locate the live Firefox cookie database.
    #[arg(long, default_value = "~", global = true)]
    pub firefox_home: String,

    /// Optional Netscape-format cookies.txt file. When set, YouTube cookies are
    /// read from this file instead of Firefox's cookie database.
    #[arg(long, global = true)]
    pub cookies_file: Option<String>,

    /// yt-dlp executable.
    #[arg(long, default_value = "yt-dlp")]
    pub yt_dlp: String,

    /// ffmpeg executable (used only when yt-dlp returns a non-M4A stream).
    #[arg(long, default_value = "ffmpeg")]
    pub ffmpeg: String,

    /// Deno executable used by yt-dlp's EJS challenge solver.
    #[arg(long, default_value = "runtime/deno")]
    pub deno: String,

    /// Audio cache cap in GiB; least-recently played tracks are evicted above it.
    #[arg(long, default_value_t = 20)]
    pub cache_max_gb: u64,

    /// YouTube Music origin. Overrides are allowed only for loopback dev tests.
    #[arg(long, default_value = "https://music.youtube.com")]
    pub yt_base_url: String,

    /// Do not set the `Secure` flag on the session cookie (localhost tests only).
    #[arg(long)]
    pub insecure_cookie: bool,

    /// Enable the dev-token login endpoint. Only allowed with a loopback
    /// `--origin`; the process refuses to start otherwise.
    #[arg(long)]
    pub dev_auth: bool,

    /// Authentication attempts allowed per minute (all auth endpoints, global).
    #[arg(long, default_value_t = 5)]
    pub auth_limit_per_min: usize,

    /// Authentication attempts allowed per hour (all auth endpoints, global).
    #[arg(long, default_value_t = 30)]
    pub auth_limit_per_hour: usize,

    /// TEST ONLY: shrink the browser-session idle timeout to N seconds.
    /// Requires --dev-auth and a loopback origin.
    #[arg(long)]
    pub test_session_idle_secs: Option<u64>,

    /// TEST ONLY: shrink the step-up window to N seconds. Loopback origins only.
    #[arg(long)]
    pub test_step_up_secs: Option<u64>,
}

#[derive(Subcommand, Clone, Debug)]
pub enum Command {
    /// Create a single-use enrolment code (10 min, printed once).
    EnrollCode,
    /// List stored passkeys (no credential material).
    ListPasskeys,
    /// Remove a passkey by its id (uuid).
    RemovePasskey { id: String },
    /// Invalidate every browser session of the running gateway.
    RevokeAllSessions,
    /// Check that the configured cookie source has valid YouTube login cookies
    /// (never prints cookie values). Exit 0 when a login cookie is present.
    CheckCookies,
}

impl Config {
    /// Expand `~`, default the allowed hosts from the bind address and origin.
    pub fn finalize(mut self) -> Self {
        self.state_dir = expand_tilde(&self.state_dir);
        self.data_dir = expand_tilde(&self.data_dir);
        self.firefox_home = expand_tilde(&self.firefox_home);
        if let Some(path) = self.cookies_file.take() {
            self.cookies_file = Some(expand_tilde(&path));
        }
        self.yt_dlp = expand_tilde(&self.yt_dlp);
        self.deno = expand_tilde(&self.deno);
        if self.allowed_hosts.is_empty() {
            self.allowed_hosts.push(self.bind.clone());
            if let Ok(url) = url::Url::parse(&self.origin) {
                if let Some(host) = url.host_str() {
                    let authority = match url.port() {
                        Some(port) => format!("{host}:{port}"),
                        None => host.to_string(),
                    };
                    if !self.allowed_hosts.contains(&authority) {
                        self.allowed_hosts.push(authority);
                    }
                }
            }
        }
        self
    }

    /// Startup checks. Errors are printed and the process exits with status 2.
    pub fn validate_serve(&self) -> Result<(), String> {
        let origin = url::Url::parse(&self.origin)
            .map_err(|err| format!("invalid --origin {:?}: {err}", self.origin))?;
        if origin.host_str().is_none() {
            return Err(format!("--origin {:?} has no host", self.origin));
        }
        if self.rp_id.is_empty() || self.rp_id.contains('/') || self.rp_id.contains(':') {
            return Err(format!("invalid --rp-id {:?}", self.rp_id));
        }
        if self.cache_max_gb == 0 {
            return Err("--cache-max-gb must be at least 1".to_string());
        }
        if self.dev_auth {
            if !is_loopback_origin(&self.origin) {
                return Err(format!(
                    "--dev-auth is only allowed with a loopback --origin \
                     (http://127.0.0.1:<port> or http://localhost:<port>), got {:?}",
                    self.origin
                ));
            }
            if origin.scheme() == "https" {
                return Err(
                    "--dev-auth requires a plain-http loopback origin; refusing https".to_string(),
                );
            }
        }
        if self.test_session_idle_secs.is_some() && !self.dev_auth {
            return Err("--test-session-idle-secs requires --dev-auth".to_string());
        }
        if self.test_step_up_secs.is_some() && !is_loopback_origin(&self.origin) {
            return Err(
                "--test-step-up-secs is only allowed with a loopback --origin".to_string(),
            );
        }
        if self.yt_base_url.trim_end_matches('/') != "https://music.youtube.com" {
            let parsed = url::Url::parse(&self.yt_base_url)
                .map_err(|err| format!("invalid --yt-base-url: {err}"))?;
            let loopback_host = matches!(parsed.host_str(), Some("127.0.0.1") | Some("localhost"));
            if !(is_loopback_origin(&self.origin) && loopback_host) {
                return Err(
                    "--yt-base-url may only be overridden for loopback tests".to_string(),
                );
            }
        }
        Ok(())
    }

    /// Session cookie name. `__Host-` requires HTTPS, so tests get the plain name.
    pub fn cookie_name(&self) -> &'static str {
        if self.insecure_cookie {
            "msess"
        } else {
            "__Host-msess"
        }
    }

    /// How long a passkey assertion counts as step-up.
    pub fn step_up_window(&self) -> Duration {
        match self.test_step_up_secs {
            Some(secs) => Duration::from_secs(secs.max(1)),
            None => crate::auth::STEP_UP_WINDOW,
        }
    }

    /// Idle timeout for browser sessions.
    pub fn session_idle(&self) -> Duration {
        match self.test_session_idle_secs {
            Some(secs) => Duration::from_secs(secs.max(1)),
            None => crate::auth::SESSION_IDLE,
        }
    }

    pub fn cache_max_bytes(&self) -> u64 {
        self.cache_max_gb.saturating_mul(1024 * 1024 * 1024)
    }
}

/// True for `http://127.0.0.1[:port]` and `http://localhost[:port]`.
pub fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"))
}

fn expand_tilde(path: &str) -> String {
    if path == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        return format!("{home}/{rest}");
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Config {
        Config::parse_from(std::iter::once("music-app").chain(args.iter().copied()))
    }

    #[test]
    fn tilde_expansion() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_tilde("~/x"), format!("{home}/x"));
        assert_eq!(expand_tilde("/abs"), "/abs");
        assert_eq!(expand_tilde("rel"), "rel");
    }

    #[test]
    fn allowed_hosts_default_to_bind_and_origin() {
        let cfg = parse(&[]).finalize();
        assert_eq!(
            cfg.allowed_hosts,
            vec!["127.0.0.1:8453".to_string(), "localhost:8453".to_string()]
        );
    }

    #[test]
    fn production_defaults_are_secure() {
        let cfg = parse(&[]).finalize();
        assert!(!cfg.dev_auth);
        assert!(!cfg.insecure_cookie);
        assert_eq!(cfg.cookie_name(), "__Host-msess");
        assert_eq!(cfg.rp_id, "localhost");
        assert_eq!(cfg.origin, "http://localhost:8453");
        assert_eq!(cfg.data_dir, expand_tilde("~/.local/share/music-app"));
        assert_eq!(cfg.cache_max_gb, 20);
        cfg.validate_serve().unwrap();
    }

    #[test]
    fn cookies_file_expands_tilde() {
        let cfg = parse(&["--cookies-file", "~/cookies.txt"]).finalize();
        assert_eq!(
            cfg.cookies_file.as_deref(),
            Some(format!("{}/cookies.txt", std::env::var("HOME").unwrap()).as_str())
        );
    }

    #[test]
    fn dev_auth_refused_with_non_loopback_origin() {
        for origin in [
            "https://music.example.com",
            "http://192.0.2.20:8453",
            "http://evil.example",
            "http://127.0.0.1.evil.example:8453",
        ] {
            let cfg = parse(&["--dev-auth", "--origin", origin]).finalize();
            let err = cfg.validate_serve().unwrap_err();
            assert!(err.contains("loopback"), "{origin}: {err}");
        }
    }

    #[test]
    fn dev_auth_allowed_with_loopback_origin() {
        for origin in ["http://127.0.0.1:18453", "http://localhost:18453"] {
            let cfg = parse(&["--dev-auth", "--origin", origin]).finalize();
            cfg.validate_serve().unwrap();
            assert!(is_loopback_origin(origin));
        }
        let cfg = parse(&["--dev-auth", "--origin", "https://localhost:18453"]).finalize();
        assert!(cfg.validate_serve().is_err());
    }

    #[test]
    fn yt_base_url_override_only_in_loopback_tests() {
        let cfg = parse(&[
            "--origin",
            "https://music.example.com",
            "--rp-id",
            "music.example.com",
            "--yt-base-url",
            "http://127.0.0.1:9999",
        ])
        .finalize();
        assert!(cfg.validate_serve().is_err());
        let cfg = parse(&[
            "--origin",
            "http://127.0.0.1:18453",
            "--rp-id",
            "localhost",
            "--yt-base-url",
            "http://127.0.0.1:9999",
        ])
        .finalize();
        cfg.validate_serve().unwrap();
    }

    #[test]
    fn test_idle_flag_requires_dev_auth() {
        let cfg = parse(&["--test-session-idle-secs", "2"]).finalize();
        assert!(cfg.validate_serve().unwrap_err().contains("--dev-auth"));
        let cfg = parse(&[
            "--dev-auth",
            "--origin",
            "http://127.0.0.1:18453",
            "--test-session-idle-secs",
            "2",
        ])
        .finalize();
        cfg.validate_serve().unwrap();
        assert_eq!(cfg.session_idle(), Duration::from_secs(2));
    }

    #[test]
    fn subcommands_parse() {
        let cfg = parse(&["enroll-code"]);
        assert!(matches!(cfg.command, Some(Command::EnrollCode)));
        let cfg = parse(&["remove-passkey", "abc"]);
        assert!(matches!(cfg.command, Some(Command::RemovePasskey { id }) if id == "abc"));
        let cfg = parse(&["check-cookies"]);
        assert!(matches!(cfg.command, Some(Command::CheckCookies)));
        let cfg = parse(&["enroll-code", "--state-dir", "/tmp/x"]);
        assert_eq!(cfg.state_dir, "/tmp/x");
        let cfg = parse(&["check-cookies", "--cookies-file", "/tmp/c.txt"]);
        assert_eq!(cfg.cookies_file.as_deref(), Some("/tmp/c.txt"));
    }
}
