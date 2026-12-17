//! Signed-in YouTube Music (InnerTube WEB_REMIX) client.
//!
//! Cookies come from the live Firefox profile (see `cookies.rs`); requests use
//! SAPISIDHASH authorization exactly like the YouTube Music web client.
//! Nothing in this module logs cookies, authorization headers or response
//! bodies. Errors carry only a short code and generic message.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use tokio::sync::Mutex;
use url::Url;

use crate::cookies::{self, CookieJar};

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:143.0) Gecko/20100101 Firefox/143.0";
const FALLBACK_CLIENT_VERSION: &str = "1.20261213.16.00";
const BOOTSTRAP_TTL: Duration = Duration::from_secs(6 * 3600);
const MAX_HOME_CONTINUATIONS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub video_id: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeSection {
    pub title: String,
    pub items: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeFeed {
    pub sections: Vec<HomeSection>,
    pub fetched_at: i64,
}

#[derive(Debug, Clone)]
pub enum YtError {
    NoCookies(String),
    NotSignedIn(String),
    Upstream(String),
    Parse(String),
    InvalidInput(String),
}

impl YtError {
    pub fn code(&self) -> &'static str {
        match self {
            YtError::NoCookies(_) => "yt_no_cookies",
            YtError::NotSignedIn(_) => "yt_not_signed_in",
            YtError::Upstream(_) => "yt_upstream",
            YtError::Parse(_) => "yt_parse",
            YtError::InvalidInput(_) => "invalid_input",
        }
    }

    pub fn user_message(&self) -> String {
        match self {
            YtError::NoCookies(msg) => {
                format!("YouTube cookies unavailable: {msg}. Sign in to YouTube in Firefox or pass --cookies-file.")
            }
            YtError::NotSignedIn(msg) => {
                format!("YouTube Music is not signed in: {msg}. Sign in to YouTube in Firefox, then retry.")
            }
            YtError::Upstream(msg) => format!("YouTube Music request failed: {msg}"),
            YtError::Parse(msg) => format!("YouTube Music response could not be read: {msg}"),
            YtError::InvalidInput(msg) => msg.clone(),
        }
    }
}

impl std::fmt::Display for YtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.user_message())
    }
}

impl std::error::Error for YtError {}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct Bootstrap {
    client_version: String,
    visitor_data: Option<String>,
    fetched_at: i64,
}

#[derive(Clone)]
pub struct YtMusicClient {
    http: reqwest::Client,
    base_url: String,
    firefox_home: PathBuf,
    cookies_file: Option<PathBuf>,
    bootstrap: Arc<Mutex<Option<Bootstrap>>>,
}

impl YtMusicClient {
    pub fn new(
        base_url: &str,
        firefox_home: PathBuf,
        cookies_file: Option<PathBuf>,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(UA)
            .build()
            .map_err(|e| format!("cannot build HTTP client: {e}"))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            firefox_home,
            cookies_file,
            bootstrap: Arc::new(Mutex::new(None)),
        })
    }

    fn load_cookies(&self) -> Result<CookieJar, YtError> {
        match &self.cookies_file {
            Some(path) => cookies::load_from_file(path, unix_now()).map_err(YtError::NoCookies),
            None => cookies::load_from_home(&self.firefox_home).map_err(YtError::NoCookies),
        }
    }

    pub fn sapisid_authorization(timestamp: i64, sapisid: &str, origin: &str) -> String {
        let mut hasher = Sha1::new();
        hasher.update(format!("{timestamp} {sapisid} {origin}").as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(40);
        for byte in digest {
            hex.push_str(&format!("{byte:02x}"));
        }
        format!("SAPISIDHASH {timestamp}_{hex}")
    }

    async fn bootstrap(&self) -> Result<Bootstrap, YtError> {
        {
            let guard = self.bootstrap.lock().await;
            if let Some(cached) = guard.as_ref() {
                if unix_now() - cached.fetched_at < BOOTSTRAP_TTL.as_secs() as i64 {
                    return Ok(cached.clone());
                }
            }
        }
        let jar = self.load_cookies()?;
        if jar.auth_cookie().is_none() {
            return Err(YtError::NotSignedIn(
                "Firefox has no YouTube login cookies".to_string(),
            ));
        }
        let url = format!("{}/", self.base_url);
        let response = self
            .http
            .get(&url)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(reqwest::header::COOKIE, jar.header())
            .send()
            .await
            .map_err(|_| YtError::Upstream("cannot reach music.youtube.com".to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(YtError::Upstream(format!("home page HTTP {}", status.as_u16())));
        }
        let html = response
            .text()
            .await
            .map_err(|_| YtError::Upstream("cannot read music.youtube.com page".to_string()))?;
        if logged_in_from_html(&html) == Some(false) {
            return Err(YtError::NotSignedIn(
                "the Firefox YouTube session is signed out".to_string(),
            ));
        }
        let client_version = json_string_after(&html, "INNERTUBE_CLIENT_VERSION")
            .unwrap_or_else(|| FALLBACK_CLIENT_VERSION.to_string());
        let visitor_data = json_string_after(&html, "VISITOR_DATA")
            .or_else(|| json_string_after(&html, "visitorData"));
        let boot = Bootstrap {
            client_version,
            visitor_data,
            fetched_at: unix_now(),
        };
        *self.bootstrap.lock().await = Some(boot.clone());
        Ok(boot)
    }

    async fn call(&self, endpoint: &str, payload: Value) -> Result<Value, YtError> {
        let boot = self.bootstrap().await?;
        let jar = self.load_cookies()?;
        let sapisid = jar.auth_cookie().ok_or_else(|| {
            YtError::NotSignedIn("Firefox has no YouTube login cookies".to_string())
        })?;
        let origin = self.base_url.clone();
        let ts = unix_now();
        let authorization = Self::sapisid_authorization(ts, sapisid, &origin);

        let mut client = Map::new();
        client.insert("clientName".into(), json!("WEB_REMIX"));
        client.insert("clientVersion".into(), json!(boot.client_version));
        client.insert("hl".into(), json!("en"));
        client.insert("gl".into(), json!("US"));
        client.insert("originalUrl".into(), json!(format!("{origin}/")));
        if let Some(visitor) = &boot.visitor_data {
            client.insert("visitorData".into(), json!(visitor));
        }
        let context = json!({
            "client": Value::Object(client),
            "user": { "lockedSafetyMode": false }
        });

        let mut body = Map::new();
        body.insert("context".into(), context);
        if let Value::Object(map) = payload {
            for (k, v) in map {
                body.insert(k, v);
            }
        } else {
            return Err(YtError::InvalidInput("request body must be an object".into()));
        }

        let url = format!("{origin}/youtubei/v1/{endpoint}?prettyPrint=false");
        let response = self
            .http
            .post(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(reqwest::header::ORIGIN, &origin)
            .header(reqwest::header::REFERER, format!("{origin}/"))
            .header(reqwest::header::COOKIE, jar.header())
            .header("X-Goog-AuthUser", "0")
            .header("X-Origin", &origin)
            .header("X-Youtube-Client-Name", "67")
            .header("X-Youtube-Client-Version", &boot.client_version)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .json(&Value::Object(body))
            .send()
            .await
            .map_err(|_| YtError::Upstream("request could not be sent".to_string()))?;
        let status = response.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            *self.bootstrap.lock().await = None;
            return Err(YtError::NotSignedIn(
                "YouTube rejected the Firefox session".to_string(),
            ));
        }
        if !status.is_success() {
            return Err(YtError::Upstream(format!("HTTP {}", status.as_u16())));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| YtError::Parse("invalid JSON".to_string()))?;
        if let Some(err) = value.get("error") {
            if !err.is_null() {
                return Err(YtError::Upstream("YouTube returned an error".to_string()));
            }
        }
        Ok(value)
    }

    pub async fn home(&self) -> Result<HomeFeed, YtError> {
        let first = self.call("browse", json!({ "browseId": "FEmusic_home" })).await?;
        let mut sections = parse_home_value(&first);
        let mut next_token = home_continuation(&first);
        let mut seen_tokens = std::collections::HashSet::new();
        let mut pages = 0;
        while let Some(token) = next_token {
            if pages >= MAX_HOME_CONTINUATIONS || !seen_tokens.insert(token.clone()) {
                break;
            }
            pages += 1;
            let page = match self.call("browse", json!({ "continuation": token })).await {
                Ok(v) => v,
                Err(_) => break,
            };
            let mut extra = parse_continuation_sections(&page);
            for section in extra.drain(..) {
                if !section.items.is_empty() {
                    sections.push(section);
                }
            }
            next_token = continuation_token_from_section_list(&page);
        }
        dedupe_sections(&mut sections);
        Ok(HomeFeed {
            sections,
            fetched_at: unix_now(),
        })
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Track>, YtError> {
        let q = query.trim();
        if q.is_empty() {
            return Err(YtError::InvalidInput("search query is empty".into()));
        }
        if q.chars().count() > 200 {
            return Err(YtError::InvalidInput("search query is too long".into()));
        }
        let value = self.call("search", json!({ "query": q })).await?;
        Ok(parse_search_value(&value))
    }

    pub async fn dislike(&self, video_id: &str) -> Result<(), YtError> {
        validate_video_id(video_id)?;
        self.call("like/dislike", json!({ "target": { "videoId": video_id } }))
            .await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn removelike(&self, video_id: &str) -> Result<(), YtError> {
        validate_video_id(video_id)?;
        self.call("like/removelike", json!({ "target": { "videoId": video_id } }))
            .await?;
        Ok(())
    }

    pub async fn feedback(&self, token: &str) -> Result<(), YtError> {
        if token.is_empty() || token.len() > 4096 {
            return Err(YtError::InvalidInput("invalid feedback token".into()));
        }
        self.call("feedback", json!({ "feedbackTokens": [token] }))
            .await?;
        Ok(())
    }
}

pub fn validate_video_id(id: &str) -> Result<(), YtError> {
    if id.len() != 11 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(YtError::InvalidInput("invalid video id".into()));
    }
    Ok(())
}

// --- parsing helpers -------------------------------------------------------

fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            if let Some(s) = map.get("simpleText").and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
            if let Some(runs) = map.get("runs").and_then(|v| v.as_array()) {
                let joined: String = runs
                    .iter()
                    .filter_map(|run| run.get("text").and_then(|v| v.as_str()))
                    .collect();
                if !joined.is_empty() {
                    return Some(joined);
                }
            }
            if let Some(text) = map.get("text") {
                if let Some(s) = text.as_str() {
                    return Some(s.to_string());
                }
                if let Some(s) = text_of(text) {
                    return Some(s);
                }
            }
            if let Some(content) = map.get("content") {
                if let Some(s) = content.as_str() {
                    return Some(s.to_string());
                }
                if let Some(s) = text_of(content) {
                    return Some(s);
                }
            }
            None
        }
        _ => None,
    }
}

fn walk_values<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            out.push(value);
            for child in map.values() {
                walk_values(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk_values(child, out);
            }
        }
        _ => {}
    }
}

fn extract_video_id(renderer: &Value) -> Option<String> {
    if let Some(id) = renderer
        .pointer("/playlistItemData/videoId")
        .and_then(|v| v.as_str())
    {
        if validate_video_id(id).is_ok() {
            return Some(id.to_string());
        }
    }
    let mut found = Vec::new();
    walk_values(renderer, &mut found);
    for node in found {
        if let Some(map) = node.as_object() {
            if let Some(id) = map.get("videoId").and_then(|v| v.as_str()) {
                if validate_video_id(id).is_ok() {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

fn extract_thumbnail(renderer: &Value) -> Option<String> {
    let mut nodes = Vec::new();
    walk_values(renderer, &mut nodes);
    let mut best: Option<(i64, String)> = None;
    for node in nodes {
        if let Some(arr) = node.get("thumbnails").and_then(|v| v.as_array()) {
            for item in arr {
                let Some(url) = item.get("url").and_then(|v| v.as_str()) else {
                    continue;
                };
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    continue;
                }
                let width = item.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
                if best.as_ref().map(|(w, _)| width > *w).unwrap_or(true) {
                    best = Some((width, url.to_string()));
                }
            }
        }
    }
    best.map(|(_, url)| url)
}

fn extract_feedback_token(renderer: &Value) -> Option<String> {
    let mut nodes = Vec::new();
    walk_values(renderer, &mut nodes);
    for node in nodes {
        let Some(map) = node.as_object() else {
            continue;
        };
        if let Some(feedback) = map.get("feedbackEndpoint").and_then(|v| v.as_object()) {
            if let Some(token) = feedback.get("feedbackToken").and_then(|v| v.as_str()) {
                if !token.is_empty() && token.len() <= 4096 {
                    return Some(token.to_string());
                }
            }
        }
    }
    None
}

fn responsive_track(renderer: &Value) -> Option<Track> {
    let columns = renderer.get("flexColumns").and_then(|v| v.as_array())?;
    let column_text = |index: usize| -> Option<String> {
        columns
            .get(index)?
            .pointer("/musicResponsiveListItemFlexColumnRenderer/text")
            .and_then(text_of)
    };
    let title = column_text(0)?;
    if title.trim().is_empty() {
        return None;
    }
    let video_id = extract_video_id(renderer)?;
    let mut parts = Vec::new();
    for i in 1..columns.len() {
        if let Some(text) = column_text(i) {
            let text = text.trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    Some(Track {
        video_id,
        title: title.trim().to_string(),
        subtitle: parts.join(" · "),
        thumbnail: extract_thumbnail(renderer),
        feedback_token: extract_feedback_token(renderer),
    })
}

fn two_row_track(renderer: &Value) -> Option<Track> {
    let title = renderer.get("title").and_then(text_of)?;
    // Only playable single items (watchEndpoint). Stations/playlists are left out.
    let video_id = renderer
        .pointer("/navigationEndpoint/watchEndpoint/videoId")
        .and_then(|v| v.as_str())
        .filter(|id| validate_video_id(id).is_ok())
        .map(|s| s.to_string())?;
    Some(Track {
        video_id,
        title: title.trim().to_string(),
        subtitle: renderer
            .get("subtitle")
            .and_then(text_of)
            .unwrap_or_default(),
        thumbnail: extract_thumbnail(renderer),
        feedback_token: extract_feedback_token(renderer),
    })
}

fn collect_tracks_from_value(value: &Value) -> Vec<Track> {
    let mut nodes = Vec::new();
    walk_values(value, &mut nodes);
    let mut tracks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for node in nodes {
        let Some(map) = node.as_object() else { continue };
        let track = if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
            responsive_track(renderer)
        } else if let Some(renderer) = map.get("musicTwoRowItemRenderer") {
            two_row_track(renderer)
        } else {
            None
        };
        if let Some(track) = track {
            if !is_live_station_track(&track) && seen.insert(track.video_id.clone()) {
                tracks.push(track);
            }
        }
    }
    tracks
}

/// True for YouTube Music's live Listen-together station rows ("Artist • 104
/// watching"). Those are 24/7 streams and cannot be downloaded as on-demand
/// audio tracks.
pub fn is_live_station_track(track: &Track) -> bool {
    track.subtitle.split(['•', '·', ',']).any(|part| {
        let part = part.trim().to_ascii_lowercase();
        part == "watching"
            || part.ends_with(" watching")
            || part == "listening now"
            || part.ends_with(" listening now")
    })
}

pub fn is_live_station_section(title: &str) -> bool {
    title.trim().eq_ignore_ascii_case("listen together")
}

fn section_title(section: &Value) -> Option<String> {
    if let Some(title) = section
        .pointer("/musicCarouselShelfRenderer/header/musicCarouselShelfBasicHeaderRenderer/title")
        .and_then(text_of)
    {
        return Some(title);
    }
    if let Some(title) = section
        .pointer("/header/sectionHeaderViewModel/headline")
        .and_then(text_of)
    {
        return Some(title);
    }
    let mut nodes = Vec::new();
    walk_values(section, &mut nodes);
    for node in &nodes {
        if let Some(map) = node.as_object() {
            if let Some(header) = map
                .get("musicCarouselShelfBasicHeaderRenderer")
                .or_else(|| map.get("musicShelfRenderer"))
                .and_then(|v| v.as_object())
            {
                if let Some(title) = header.get("title").and_then(text_of) {
                    return Some(title);
                }
            }
            if let Some(header) = map.get("sectionHeaderViewModel").and_then(|v| v.as_object()) {
                if let Some(title) = header.get("headline").and_then(text_of) {
                    return Some(title);
                }
            }
            if let Some(title) = map.get("gridShelfHeaderViewModel").and_then(text_of) {
                return Some(title);
            }
        }
    }
    None
}

fn parse_sections_from_contents(contents: &Value) -> Vec<HomeSection> {
    let Some(array) = contents.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for section in array {
        let title = section_title(section).unwrap_or_else(|| "Recommended".to_string());
        if is_live_station_section(&title) {
            continue;
        }
        let items = collect_tracks_from_value(section);
        if items.is_empty() {
            continue;
        }
        out.push(HomeSection { title, items });
    }
    out
}

pub fn parse_home_value(value: &Value) -> Vec<HomeSection> {
    let contents = value
        .pointer(
            "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
        )
        .or_else(|| {
            value.pointer(
                "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
            )
        });
    let mut sections = contents
        .map(parse_sections_from_contents)
        .unwrap_or_default();
    if sections.is_empty() {
        let items = collect_tracks_from_value(value);
        if !items.is_empty() {
            sections.push(HomeSection {
                title: "Recommended".into(),
                items,
            });
        }
    }
    dedupe_sections(&mut sections);
    sections
}

pub fn parse_continuation_sections(value: &Value) -> Vec<HomeSection> {
    let contents = value
        .pointer("/continuationContents/sectionListContinuation/contents")
        .or_else(|| {
            value.pointer(
                "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListContinuation/contents",
            )
        });
    let mut sections = contents
        .map(parse_sections_from_contents)
        .unwrap_or_default();
    for section in &mut sections {
        if section.title == "Recommended" {
            section.title = "More for you".into();
        }
    }
    sections
}

pub fn parse_search_value(value: &Value) -> Vec<Track> {
    let mut tracks = collect_tracks_from_value(value);
    if tracks.len() > 40 {
        tracks.truncate(40);
    }
    tracks
}

fn dedupe_sections(sections: &mut Vec<HomeSection>) {
    let mut seen = std::collections::HashSet::new();
    for section in sections.iter_mut() {
        section
            .items
            .retain(|track| seen.insert(track.video_id.clone()));
    }
    sections.retain(|section| !section.items.is_empty());
}

fn home_continuation(value: &Value) -> Option<String> {
    let continuations = value
        .pointer(
            "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/continuations",
        )
        .and_then(|v| v.as_array())?;
    for item in continuations {
        if let Some(token) = item
            .pointer("/nextContinuationData/continuation")
            .and_then(|v| v.as_str())
        {
            return Some(token.to_string());
        }
        let mut nodes = Vec::new();
        walk_values(item, &mut nodes);
        for node in nodes {
            if let Some(token) = node.get("continuation").and_then(|v| v.as_str()) {
                return Some(token.to_string());
            }
        }
    }
    None
}

fn continuation_token_from_section_list(value: &Value) -> Option<String> {
    let continuations = value
        .pointer("/continuationContents/sectionListContinuation/continuations")
        .or_else(|| {
            value.pointer(
                "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/continuations",
            )
        })
        .and_then(|v| v.as_array())?;
    for item in continuations {
        if let Some(token) = item
            .pointer("/nextContinuationData/continuation")
            .and_then(|v| v.as_str())
        {
            return Some(token.to_string());
        }
        let mut nodes = Vec::new();
        walk_values(item, &mut nodes);
        for node in nodes {
            if let Some(token) = node.get("continuation").and_then(|v| v.as_str()) {
                return Some(token.to_string());
            }
        }
    }
    None
}

pub fn json_string_after(html: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = html.find(&needle)? + needle.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

pub fn logged_in_from_html(html: &str) -> Option<bool> {
    let needle = "\"LOGGED_IN\":";
    let start = html.find(needle)? + needle.len();
    let rest = html[start..].trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Validate an image URL used by the cover cache (SSRF boundary).
pub fn cover_url_allowed(raw: &str, allow_loopback_http: bool) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if url.username() != "" || url.password().is_some() {
        return false;
    }
    if url.scheme() != "https" {
        let loopback = matches!(url.host_str(), Some("127.0.0.1") | Some("localhost"));
        if !(allow_loopback_http && url.scheme() == "http" && loopback) {
            return false;
        }
        // Loopback HTTP is accepted only in loopback dev-auth tests.
        if allow_loopback_http && loopback {
            return true;
        }
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host.ends_with(".googleusercontent.com")
        || host.ends_with(".ggpht.com")
        || host.ends_with(".ytimg.com")
        || (host == "music.youtube.com" && url.path().starts_with("/image/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_fixture() -> Value {
        json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{"text": "Song mixes"}] }
                                                    }
                                                },
                                                "contents": [
                                                    {
                                                        "musicResponsiveListItemRenderer": {
                                                            "thumbnail": {
                                                                "musicThumbnailRenderer": {
                                                                    "thumbnail": { "thumbnails": [
                                                                        {"url": "https://lh3.googleusercontent.com/a=w60", "width": 60},
                                                                        {"url": "https://lh3.googleusercontent.com/a=w226", "width": 226}
                                                                    ]}
                                                                }
                                                            },
                                                            "flexColumns": [
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song One"}]}}},
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist A"}, {"text": " • 3:20"}]}}}
                                                            ],
                                                            "menu": {"menuRenderer": {"items": [{
                                                                "menuServiceItemRenderer": {
                                                                    "text": {"runs": [{"text": "Not interested"}]},
                                                                    "serviceEndpoint": {
                                                                        "feedbackEndpoint": { "feedbackToken": "TOKEN_ONE" }
                                                                    }
                                                                }
                                                            }]}},
                                                            "playlistItemData": { "videoId": "AAAAAAAAAAA" }
                                                        }
                                                    },
                                                    {
                                                        "musicResponsiveListItemRenderer": {
                                                            "flexColumns": [
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song Two"}]}}},
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Artist B • 4:00"}}}
                                                            ],
                                                            "playlistItemData": { "videoId": "BBBBBBBBBBB" }
                                                        }
                                                    }
                                                ]
                                            }
                                        },
                                        {
                                            "musicGridCarouselShelfViewModel": {
                                                "header": {"sectionHeaderViewModel": {"headline": {"content": "Speed dial"}}},
                                                "contents": [
                                                    {"lockupViewModel": {"contentId": "MPREb_x"}}
                                                ]
                                            }
                                        }
                                    ],
                                    "continuations": [{"nextContinuationData": {"continuation": "CONT1"}}]
                                }
                            }
                        }
                    }]
                }
            }
        })
    }

    #[test]
    fn parses_home_sections_tracks_and_feedback_tokens() {
        let sections = parse_home_value(&home_fixture());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "Song mixes");
        assert_eq!(sections[0].items.len(), 2);
        let first = &sections[0].items[0];
        assert_eq!(first.video_id, "AAAAAAAAAAA");
        assert_eq!(first.title, "Song One");
        assert!(first.subtitle.contains("Artist A"));
        assert_eq!(first.thumbnail.as_deref(), Some("https://lh3.googleusercontent.com/a=w226"));
        assert_eq!(first.feedback_token.as_deref(), Some("TOKEN_ONE"));
        assert!(sections[0].items[1].feedback_token.is_none());
        assert_eq!(home_continuation(&home_fixture()).as_deref(), Some("CONT1"));
    }

    #[test]
    fn parses_search_results_and_dedupes() {
        let value = json!({
            "contents": {"searchResultsRenderer": {"tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [{
                "musicShelfRenderer": {"contents": [
                    {"musicResponsiveListItemRenderer": {
                        "flexColumns": [
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Kifak Inta"}]}}},
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Fairuz • 3:32"}]}}}
                        ],
                        "playlistItemData": {"videoId": "BseDR3HzeKU"}
                    }},
                    {"musicResponsiveListItemRenderer": {
                        "flexColumns": [
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Duplicate"}]}}}
                        ],
                        "playlistItemData": {"videoId": "BseDR3HzeKU"}
                    }},
                    {"musicResponsiveListItemRenderer": {
                        "flexColumns": [
                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Album"}]}}}
                        ]
                    }}
                ]}}
            ]}}}}]}}
        });
        let tracks = parse_search_value(&value);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].video_id, "BseDR3HzeKU");
        assert_eq!(tracks[0].subtitle, "Fairuz • 3:32");
    }

    #[test]
    fn filters_live_listen_together_stations() {
        let value = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": {"runs": [{"text": "Listen together"}]}
                                                    }
                                                },
                                                "contents": [{
                                                    "musicTwoRowItemRenderer": {
                                                        "title": {"runs": [{"text": "Live Station — 24/7"}]},
                                                        "subtitle": {"runs": [{"text": "Artist L • 104 watching"}]},
                                                        "navigationEndpoint": {"watchEndpoint": {"videoId": "LLLLLLLLLLL"}}
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": {"runs": [{"text": "Song mixes"}]}
                                                    }
                                                },
                                                "contents": [
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": {"runs": [{"text": "Normal Song"}]},
                                                            "subtitle": {"runs": [{"text": "Artist A • 2:00"}]},
                                                            "navigationEndpoint": {"watchEndpoint": {"videoId": "AAAAAAAAAAA"}}
                                                        }
                                                    },
                                                    {
                                                        "musicResponsiveListItemRenderer": {
                                                            "flexColumns": [
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Live Station"}]}}},
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist B · 50 watching"}]}}}
                                                            ],
                                                            "playlistItemData": {"videoId": "CCCCCCCCCCC"}
                                                        }
                                                    }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let sections = parse_home_value(&value);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "Song mixes");
        assert_eq!(sections[0].items.len(), 1);
        assert_eq!(sections[0].items[0].video_id, "AAAAAAAAAAA");
        let live = Track {
            video_id: "LLLLLLLLLLL".into(), title: "Station".into(),
            subtitle: "Artist L • 104 watching".into(), thumbnail: None, feedback_token: None,
        };
        assert!(is_live_station_track(&live));
        assert!(is_live_station_section("Listen together"));
        let normal = Track { subtitle: "Artist • 3:20".into(), ..live };
        assert!(!is_live_station_track(&normal));
    }

    #[test]
    fn sapisid_authorization_matches_known_format() {
        let auth = YtMusicClient::sapisid_authorization(1700000000, "abc", "https://music.youtube.com");
        assert!(auth.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(auth.len(), "SAPISIDHASH 1700000000_".len() + 40);
    }

    #[test]
    fn bootstrap_helpers_parse_html() {
        let html = r#"{"INNERTUBE_CLIENT_VERSION":"1.20261213.16.00","VISITOR_DATA":"Cgtabc","LOGGED_IN": true}"#;
        assert_eq!(
            json_string_after(html, "INNERTUBE_CLIENT_VERSION").as_deref(),
            Some("1.20261213.16.00")
        );
        assert_eq!(json_string_after(html, "VISITOR_DATA").as_deref(), Some("Cgtabc"));
        assert_eq!(logged_in_from_html(html), Some(true));
        assert_eq!(logged_in_from_html(r#"{"LOGGED_IN":false}"#), Some(false));
        assert_eq!(logged_in_from_html("<html></html>"), None);
    }

    #[test]
    fn video_id_validation() {
        assert!(validate_video_id("BseDR3HzeKU").is_ok());
        assert!(validate_video_id("../etc/passwd").is_err());
        assert!(validate_video_id("short").is_err());
        assert!(validate_video_id("AAAAAAAAAAA/").is_err());
    }

    #[test]
    fn cover_url_allow_list() {
        assert!(cover_url_allowed("https://lh3.googleusercontent.com/abc=w226", false));
        assert!(cover_url_allowed("https://i.ytimg.com/vi/x/hq.jpg", false));
        assert!(cover_url_allowed("https://yt3.ggpht.com/x", false));
        assert!(cover_url_allowed("https://music.youtube.com/image/mixart?r=x", false));
        assert!(!cover_url_allowed("https://music.youtube.com/other", false));
        assert!(!cover_url_allowed("http://lh3.googleusercontent.com/x", false));
        assert!(!cover_url_allowed("https://evil.example/x", false));
        assert!(!cover_url_allowed("https://lh3.googleusercontent.com.evil.example/x", false));
        assert!(!cover_url_allowed("https://user:pass@lh3.googleusercontent.com/x", false));
        // Loopback HTTP only when dev tests allow it.
        assert!(!cover_url_allowed("http://127.0.0.1:9/x.jpg", false));
        assert!(cover_url_allowed("http://127.0.0.1:9/x.jpg", true));
    }
}
