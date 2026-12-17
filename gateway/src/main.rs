mod api;
mod auth;
mod config;
mod cookies;
mod db;
mod download;
mod guard;
mod passkey;
mod state;
mod webauthn;
mod ytmusic;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::extract::Request;
use axum::http::{header, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use clap::Parser;
use tower_http::compression::{Compression, CompressionLayer};
use tower_http::services::ServeDir;

use crate::config::{Command, Config};
use crate::state::AppState;

const CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; \
style-src 'self'; img-src 'self' data:; media-src 'self'; connect-src 'self'; \
font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

fn main() {
    let cfg = Config::parse().finalize();
    if let Some(command) = cfg.command.clone() {
        std::process::exit(run_command(command, &cfg));
    }
    if let Err(err) = cfg.validate_serve() {
        eprintln!("music-app: {err}");
        std::process::exit(2);
    }
    let addr: SocketAddr = match cfg.bind.parse() {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("music-app: invalid --bind {:?}: {err}", cfg.bind);
            std::process::exit(2);
        }
    };
    if !addr.ip().is_loopback() {
        eprintln!("music-app: refusing to bind {addr}: only loopback addresses are allowed");
        std::process::exit(2);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("music-app: cannot start runtime: {err}");
            std::process::exit(1);
        }
    };
    if let Err(err) = runtime.block_on(serve(cfg, addr)) {
        eprintln!("music-app: fatal: {err}");
        std::process::exit(1);
    }
}

fn run_command(command: Command, cfg: &Config) -> i32 {
    if matches!(command, Command::CheckCookies) {
        let now = auth::unix_secs(SystemTime::now());
        let loaded = match cfg.cookies_file.as_deref() {
            Some(path) => cookies::load_from_file(Path::new(path), now),
            None => cookies::load_from_home(Path::new(&cfg.firefox_home)),
        };
        return match loaded {
            Ok(jar) if jar.auth_cookie().is_some() => {
                println!(
                    "OK: {} valid YouTube cookie(s); login cookie present.",
                    jar.cookies.len()
                );
                0
            }
            Ok(jar) => {
                println!(
                    "MISSING: {} YouTube cookie(s) found, but no login cookie \
                     (__Secure-3PAPISID or SAPISID). Sign in to YouTube in Firefox, \
                     or pass a Netscape cookies.txt via --cookies-file.",
                    jar.cookies.len()
                );
                1
            }
            Err(err) => {
                println!(
                    "MISSING: {err}. Sign in to YouTube in Firefox, or pass a \
                     Netscape cookies.txt via --cookies-file."
                );
                1
            }
        };
    }
    let state_dir = match auth::ensure_state_dir(Path::new(&cfg.state_dir)) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("music-app: cannot use {}: {err}", cfg.state_dir);
            return 1;
        }
    };
    let now = auth::unix_secs(SystemTime::now());
    match command {
        Command::EnrollCode => {
            let code = passkey::generate_enroll_code();
            if let Err(err) = passkey::write_enroll(&state_dir, &code, now) {
                eprintln!("music-app: cannot write the enrolment code: {err}");
                return 1;
            }
            println!("Enrolment code (single use, 10 minutes):");
            println!();
            println!("    {code}");
            println!();
            println!("Type it into the first-time setup screen. Any previous unused");
            println!("code has been replaced.");
            0
        }
        Command::ListPasskeys => match passkey::load_or_create_store(&state_dir) {
            Ok(store) if store.credentials.is_empty() => {
                println!("No passkeys enrolled.");
                0
            }
            Ok(store) => {
                println!("{:<38}  {:<20}  {:<20}  {}", "id", "label", "created", "last used");
                for entry in &store.credentials {
                    println!(
                        "{:<38}  {:<20}  {:<20}  {}",
                        entry.id,
                        entry.label,
                        auth::format_ts(entry.created),
                        entry
                            .last_used
                            .map(auth::format_ts)
                            .unwrap_or_else(|| "never".to_string()),
                    );
                }
                0
            }
            Err(err) => {
                eprintln!("music-app: cannot read credentials: {err}");
                1
            }
        },
        Command::RemovePasskey { id } => {
            let mut store = match passkey::load_or_create_store(&state_dir) {
                Ok(store) => store,
                Err(err) => {
                    eprintln!("music-app: cannot read credentials: {err}");
                    return 1;
                }
            };
            let Some(index) = store.find_by_id(&id) else {
                eprintln!("music-app: no passkey with id {id}");
                return 1;
            };
            if store.credentials.len() <= 1 {
                eprintln!(
                    "music-app: refusing to remove the last passkey \
                     (use `enroll-code` to add another first)"
                );
                return 1;
            }
            store.credentials.remove(index);
            if let Err(err) = store.save(&state_dir) {
                eprintln!("music-app: cannot save credentials: {err}");
                return 1;
            }
            let _ = passkey::audit(&state_dir, "passkey_removed", Some("cli"), None);
            println!("Removed passkey {id}.");
            0
        }
        Command::RevokeAllSessions => match passkey::bump_epoch(&state_dir) {
            Ok(epoch) => {
                let _ = passkey::audit(&state_dir, "logout_all", Some("cli"), None);
                println!("Revocation epoch is now {epoch}: every browser session is invalid.");
                0
            }
            Err(err) => {
                eprintln!("music-app: cannot write the revocation epoch: {err}");
                1
            }
        },
        Command::CheckCookies => unreachable!("handled before state directory setup"),
    }
}

async fn serve(cfg: Config, addr: SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let state = Arc::new(AppState::new(cfg)?);

    // JSON API gets gzip. Audio and covers are excluded: Range responses and
    // already-compressed images must not pass through the gzip layer.
    let json_api = Router::new()
        .route("/api/login", post(api::login))
        .route("/api/me", get(api::me))
        .route("/api/auth/config", get(api::auth_config))
        .route("/api/auth/register/start", post(api::register_start))
        .route("/api/auth/register/finish", post(api::register_finish))
        .route("/api/auth/login/start", post(api::login_start))
        .route("/api/auth/login/finish", post(api::login_finish))
        .route("/api/auth/recover", post(api::recover))
        .route("/api/auth/logout", post(api::logout))
        .route("/api/auth/logout-all", post(api::logout_all))
        .route("/api/auth/sessions", get(api::list_browser_sessions))
        .route(
            "/api/auth/sessions/{prefix}",
            delete(api::delete_browser_session),
        )
        .route("/api/auth/passkeys", get(api::list_passkeys))
        .route("/api/auth/passkeys/{id}", delete(api::delete_passkey))
        .route("/api/home", get(api::home))
        .route("/api/search", get(api::search))
        .route("/api/feedback", post(api::feedback))
        .route("/api/hidden", get(api::list_hidden))
        .route("/api/hidden/{id}", delete(api::delete_hidden))
        .route("/api/tracks/{id}/prepare", post(api::prepare_track))
        .route("/api/tracks/{id}/status", get(api::track_status))
        .route("/api/playlists", get(api::list_playlists).post(api::create_playlist))
        .route(
            "/api/playlists/{id}",
            get(api::get_playlist).delete(api::delete_playlist),
        )
        .route("/api/playlists/{id}/items", post(api::add_playlist_item))
        .route(
            "/api/playlists/{id}/items/{video_id}",
            delete(api::remove_playlist_item),
        )
        .route("/api/shuffle", get(api::shuffle))
        .route("/api/cache", get(api::cache_info))
        .route("/api/cache/audio", delete(api::clear_audio_cache))
        .layer(CompressionLayer::new());

    let media = Router::new()
        .route("/api/cover", get(api::cover))
        .route("/api/audio/{id}", get(api::audio));

    let app = Router::new()
        .merge(json_api)
        .merge(media)
        .fallback_service(Compression::new(
            ServeDir::new(&state.cfg.static_dir).append_index_html_on_directories(true),
        ))
        .layer(middleware::from_fn_with_state(state.clone(), guard::guard))
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn(log_requests))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(
        addr = %addr,
        rp_id = %state.cfg.rp_id,
        origin = %state.cfg.origin,
        dev_auth = state.cfg.dev_auth,
        data_dir = %state.cfg.data_dir,
        cache_max_gb = state.cfg.cache_max_gb,
        "music-app listening"
    );
    if state.cfg.dev_auth {
        tracing::warn!(
            "--dev-auth is ON: the token login is a loopback-only development \
             escape hatch, never use it in production"
        );
    }

    let shutdown_state = state.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutdown requested");
        // Sessions are in memory; nothing to flush. Give in-flight responses a moment.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = &shutdown_state;
        std::process::exit(0);
    });

    axum::serve(listener, app).await?;
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(sig) => sig,
        Err(err) => {
            tracing::error!(error = %err, "cannot install SIGTERM handler");
            std::future::pending::<()>().await;
            return;
        }
    };
    let mut int = match signal(SignalKind::interrupt()) {
        Ok(sig) => sig,
        Err(_) => {
            term.recv().await;
            return;
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

fn cache_policy(path: &str, is_html: bool) -> &'static str {
    if is_html || path.starts_with("/api") {
        "no-store"
    } else {
        "no-cache"
    }
}

async fn security_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let mut response = next.run(req).await;
    let is_html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.starts_with("text/html"))
        .unwrap_or(false);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_policy(&path, is_html)),
        );
    }
    response
}

async fn log_requests(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let start = Instant::now();
    let response = next.run(req).await;
    let status = response.status().as_u16();
    tracing::info!(
        method = %method,
        route = %guard::route_template(&path),
        status,
        latency_ms = start.elapsed().as_millis() as u64,
        "request"
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csp_strict_scripts_wasm_and_no_third_party() {
        assert!(CSP.contains("default-src 'none';"));
        assert!(CSP.contains("script-src 'self' 'wasm-unsafe-eval';"));
        assert!(!CSP.contains("unsafe-inline"));
        assert!(!CSP.contains("'unsafe-eval'"));
        assert!(CSP.contains("media-src 'self'"));
        assert!(CSP.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn cache_policy_never_stores_html_or_api_and_revalidates_assets() {
        assert_eq!(cache_policy("/", true), "no-store");
        assert_eq!(cache_policy("/api/home", false), "no-store");
        assert_eq!(cache_policy("/music_web_bg.wasm", false), "no-cache");
        assert_eq!(cache_policy("/styles.css", false), "no-cache");
    }
}
