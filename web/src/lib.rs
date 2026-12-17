//! music-app frontend, compiled to WebAssembly (wasm-bindgen + web-sys).
//!
//! Screens: passkey login / first-time setup / recovery -> player app with
//! For you, Search, Playlists and Hidden tabs, a bottom player and settings.
//! Supports looping playlists and an endless shuffle mode fed by YouTube
//! suggestions. All DOM and WebAuthn work is in Rust; the only external JS is
//! the two-line module loader.

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Array, Function, Promise, Reflect, Uint8Array};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    Document, Element, Event, HtmlAudioElement, HtmlInputElement, Request, RequestCredentials,
    RequestInit, Response, Window,
};

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

#[derive(Default)]
struct State {
    csrf: String,
    dev_auth: bool,
    has_passkeys: bool,
    register_grant: Option<String>,
    search_items: Vec<Track>,
    queue: Vec<Track>,
    current_index: Option<usize>,
    current_track: Option<Track>,
    play_seq: u64,
    play_mode: PlayMode,
    mode_note: String,
    preparing: bool,
    shuffle_loading: bool,
    shuffle_prefetching: bool,
    pending_add: Option<Track>,
    current_playlist: Option<PlaylistDetail>,
    playlists: Vec<PlaylistSummary>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum PlayMode {
    #[default]
    Normal,
    LoopPlaylist,
    Shuffle,
}

#[derive(Debug, Clone, Deserialize)]
struct PlaylistSummary {
    id: i64,
    name: String,
    track_count: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct PlaylistDetail {
    id: i64,
    name: String,
    #[serde(default)]
    items: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Track {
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

#[derive(Debug, Clone, Deserialize)]
struct HiddenItem {
    video_id: String,
    title: String,
    artist: String,
    reason: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PasskeyItem {
    id: String,
    label: String,
    created: i64,
    last_used: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct BrowserSessionItem {
    id: String,
    user_agent: String,
    current: bool,
    last_seen: i64,
}

// --- small DOM helpers -----------------------------------------------------

fn window() -> Window {
    web_sys::window().expect("window")
}

fn document() -> Document {
    window().document().expect("document")
}

fn get_el(id: &str) -> Element {
    document()
        .get_element_by_id(id)
        .unwrap_or_else(|| panic!("missing element #{id}"))
}

fn input_el(id: &str) -> HtmlInputElement {
    get_el(id)
        .dyn_into::<HtmlInputElement>()
        .unwrap_or_else(|_| panic!("#{id} is not an input"))
}

fn audio_el() -> HtmlAudioElement {
    get_el("audio")
        .dyn_into::<HtmlAudioElement>()
        .expect("audio element")
}

fn set_hidden(el: &Element, hidden: bool) {
    let _ = if hidden {
        el.class_list().add_1("hidden")
    } else {
        el.class_list().remove_1("hidden")
    };
}

fn set_text(id: &str, text: &str) {
    get_el(id).set_text_content(Some(text));
}

fn show_screen(screen: &str) {
    for name in ["screen-login", "screen-app"] {
        set_hidden(&get_el(name), name != screen);
    }
    if screen == "screen-login" {
        set_hidden(&get_el("panel-settings"), true);
    }
}

fn on_click<F: FnMut() + 'static>(el: &Element, f: F) {
    // Persistent listener: buttons can be clicked repeatedly. Static controls
    // live for the page lifetime; dynamic row handlers are dropped with rows
    // but kept alive here (small, bounded by the rendered list size).
    let cb = Closure::wrap(Box::new(f) as Box<dyn FnMut()>);
    let _ = el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref::<Function>());
    cb.forget();
}

fn on_event<F: FnMut(Event) + 'static>(el: &Element, event: &str, mut f: F) {
    let cb = Closure::wrap(Box::new(move |ev: Event| f(ev)) as Box<dyn FnMut(Event)>);
    let _ = el.add_event_listener_with_callback(event, cb.as_ref().unchecked_ref::<Function>());
    cb.forget();
}

fn create(tag: &str, class: Option<&str>) -> Element {
    let el = document()
        .create_element(tag)
        .unwrap_or_else(|_| panic!("cannot create {tag}"));
    if let Some(class) = class {
        let _ = el.set_attribute("class", class);
    }
    el
}

fn append_text(parent: &Element, tag: &str, class: Option<&str>, text: &str) -> Element {
    let el = create(tag, class);
    el.set_text_content(Some(text));
    let _ = parent.append_child(&el);
    el
}

fn clear(el: &Element) {
    el.set_inner_html("");
}

fn show_toast(message: &str) {
    set_text("toast", message);
    set_hidden(&get_el("toast"), false);
    let owned = message.to_string();
    spawn_local(async move {
        sleep_ms(3800).await;
        let toast = get_el("toast");
        if toast.text_content().as_deref() == Some(owned.as_str()) {
            set_hidden(&toast, true);
        }
    });
}

fn show_banner(message: &str) {
    set_text("banner-text", message);
    set_hidden(&get_el("banner"), false);
}

fn hide_banner() {
    set_hidden(&get_el("banner"), true);
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".to_string();
    }
    let total = secs.floor() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn format_ts(secs: i64) -> String {
    js_sys::Date::new(&JsValue::from_f64((secs as f64) * 1000.0))
        .to_iso_string()
        .as_string()
        .unwrap_or_default()
        .chars()
        .take(16)
        .collect::<String>()
        .replace('T', " ")
}

async fn sleep_ms(ms: i32) {
    let promise = Promise::new(&mut |resolve, _reject| {
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = JsFuture::from(promise).await;
}

// --- HTTP API --------------------------------------------------------------

async fn api(method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    let csrf = STATE.with(|s| s.borrow().csrf.clone());
    let opts = RequestInit::new();
    opts.set_method(method);
    opts.set_credentials(RequestCredentials::SameOrigin);
    let headers = web_sys::Headers::new().map_err(|_| "headers".to_string())?;
    if body.is_some() {
        let _ = headers.set("Content-Type", "application/json");
    }
    if method != "GET" && !csrf.is_empty() {
        let _ = headers.set("X-CSRF-Token", &csrf);
    }
    opts.set_headers_headers(&headers);
    if let Some(body) = &body {
        let text = serde_json::to_string(body).map_err(|_| "request".to_string())?;
        opts.set_body(&JsValue::from_str(&text));
    }
    let request = Request::new_with_str_and_init(path, &opts).map_err(|_| "request".to_string())?;
    let response_value = JsFuture::from(window().fetch_with_request(&request))
        .await
        .map_err(|_| "network".to_string())?;
    let response: Response = response_value
        .dyn_into()
        .map_err(|_| "response".to_string())?;
    let status = response.status();
    let text = JsFuture::from(response.text().map_err(|_| "response".to_string())?)
        .await
        .map_err(|_| "network".to_string())?;
    let text = text.as_string().unwrap_or_default();
    let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if !response.ok() {
        let code = data
            .get("error")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("http_{status}"));
        let auth_path =
            path.starts_with("/api/auth/") || path == "/api/me" || path == "/api/login";
        if status == 401 && !auth_path {
            auth_expired();
        }
        return Err(code);
    }
    Ok(data)
}

fn describe_error(code: &str) -> String {
    match code {
        "network" => "Network error.".to_string(),
        "rate_limited" => "Too many attempts. Wait a minute.".to_string(),
        "bad_token" => "Wrong token.".to_string(),
        "no_passkeys" => "No passkey enrolled yet. Use first-time setup.".to_string(),
        "invalid_code" => "That enrolment code is wrong, used or expired.".to_string(),
        "invalid_recovery_code" => "That recovery code is not valid.".to_string(),
        "step_up_required" => "Confirm with a passkey to continue.".to_string(),
        "last_passkey" => "The last passkey cannot be deleted.".to_string(),
        "assertion_failed" | "registration_failed" => {
            "The passkey check failed. Try again.".to_string()
        }
        "unknown_credential" => "That passkey is not registered anymore. Use another one.".to_string(),
        "wrong_user_handle" => "That passkey belongs to a different installation.".to_string(),
        "session_mismatch" => "That confirmation was for another session. Try again.".to_string(),
        "ambiguous_session_cookie" => "Conflicting session cookies. Clear cookies for this site.".to_string(),
        "unknown_ceremony" => "The passkey ceremony expired. Try again.".to_string(),
        "no_such_session" | "no_such_passkey" | "no_such_hidden" => "Already gone.".to_string(),
        "passkey_cancelled" => "Passkey prompt cancelled.".to_string(),
        "passkey_unsupported" => "This browser does not support passkeys over HTTPS.".to_string(),
        "passkey_failed" => "Passkey request failed.".to_string(),
        "yt_not_signed_in" | "yt_no_cookies" => {
            "Sign in to YouTube in Firefox on the server, then retry.".to_string()
        }
        "yt_upstream" | "yt_parse" => "YouTube Music request failed. Try again later.".to_string(),
        "invalid_query" => "Enter a search query.".to_string(),
        "invalid_name" => "Enter a playlist name (1-80 characters).".to_string(),
        "playlist_exists" => "A playlist with that name already exists.".to_string(),
        "playlist_not_found" => "That playlist no longer exists.".to_string(),
        "playlist_item_not_found" => "That track is no longer in the playlist.".to_string(),
        "invalid_video_id" | "invalid_url" | "invalid_mode" => "Invalid request.".to_string(),
        "cover_failed" => "Cover image failed.".to_string(),
        "not_cached" => "Audio is not cached yet.".to_string(),
        other => format!("Failed ({other})."),
    }
}

// --- WebAuthn (from Rust/WASM) ---------------------------------------------

fn get_prop(obj: &JsValue, key: &str) -> JsValue {
    Reflect::get(obj, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED)
}

fn set_prop(obj: &JsValue, key: &str, value: &JsValue) {
    let _ = Reflect::set(obj, &JsValue::from_str(key), value);
}

fn b64url_decode(raw: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for byte in raw.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buf = (buf << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

fn b64url_char(index: usize) -> char {
    match index {
        0..=25 => (b'A' + index as u8) as char,
        26..=51 => (b'a' + (index - 26) as u8) as char,
        52..=61 => (b'0' + (index - 52) as u8) as char,
        62 => '-',
        63 => '_',
        _ => unreachable!("base64 index is 0..=63"),
    }
}

fn b64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 4 + 2) / 3);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | bytes[i + 2] as u32;
        out.push(b64url_char(((n >> 18) & 63) as usize));
        out.push(b64url_char(((n >> 12) & 63) as usize));
        out.push(b64url_char(((n >> 6) & 63) as usize));
        out.push(b64url_char((n & 63) as usize));
        i += 3;
    }
    let remaining = bytes.len() - i;
    if remaining == 1 {
        let n = (bytes[i] as u32) << 16;
        out.push(b64url_char(((n >> 18) & 63) as usize));
        out.push(b64url_char(((n >> 12) & 63) as usize));
    } else if remaining == 2 {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        out.push(b64url_char(((n >> 18) & 63) as usize));
        out.push(b64url_char(((n >> 12) & 63) as usize));
        out.push(b64url_char(((n >> 6) & 63) as usize));
    }
    out
}

fn array_buffer(bytes: &[u8]) -> JsValue {
    let arr = Uint8Array::from(bytes);
    arr.buffer().into()
}

fn value_to_bytes(value: &JsValue, required: bool) -> Result<Option<Vec<u8>>, String> {
    if value.is_null() || value.is_undefined() {
        if required {
            return Err("passkey_failed".to_string());
        }
        return Ok(None);
    }
    let arr = Uint8Array::new(value);
    Ok(Some(arr.to_vec()))
}

fn value_to_b64(value: &JsValue, required: bool) -> Result<Option<String>, String> {
    Ok(value_to_bytes(value, required)?.map(|b| b64url_encode(&b)))
}

fn json_to_js(value: &Value) -> Result<JsValue, String> {
    let text = serde_json::to_string(value).map_err(|_| "passkey_failed".to_string())?;
    js_sys::JSON::parse(&text).map_err(|_| "passkey_failed".to_string())
}

fn prepare_public_key(options: &Value, request: bool) -> Result<JsValue, String> {
    let root = json_to_js(options)?;
    let public_key = get_prop(&root, "publicKey");
    if public_key.is_undefined() {
        return Err("passkey_failed".to_string());
    }
    let challenge = get_prop(&public_key, "challenge")
        .as_string()
        .ok_or_else(|| "passkey_failed".to_string())?;
    set_prop(&public_key, "challenge", &array_buffer(&b64url_decode(&challenge)));
    if request {
        convert_id_list(&public_key, "allowCredentials");
    } else {
        convert_id_list(&public_key, "excludeCredentials");
        let user = get_prop(&public_key, "user");
        if let Some(id) = get_prop(&user, "id").as_string() {
            set_prop(&user, "id", &array_buffer(&b64url_decode(&id)));
        }
    }
    Ok(public_key)
}

fn convert_id_list(public_key: &JsValue, field: &str) {
    let list = get_prop(public_key, field);
    if !Array::is_array(&list) {
        return;
    }
    let list = Array::from(&list);
    for index in 0..list.length() {
        let entry = list.get(index);
        if let Some(id) = get_prop(&entry, "id").as_string() {
            set_prop(&entry, "id", &array_buffer(&b64url_decode(&id)));
        }
    }
}

fn passkey_supported() -> bool {
    let nav = get_prop(&window().into(), "navigator");
    get_prop(&nav, "credentials").is_object()
}

async fn credentials_call(method: &str, public_key: JsValue) -> Result<JsValue, String> {
    if !passkey_supported() {
        return Err("passkey_unsupported".to_string());
    }
    let window_val: JsValue = window().into();
    let navigator = get_prop(&window_val, "navigator");
    let credentials = get_prop(&navigator, "credentials");
    let function = get_prop(&credentials, method)
        .dyn_into::<Function>()
        .map_err(|_| "passkey_unsupported".to_string())?;
    let arg = js_sys::Object::new();
    set_prop(arg.as_ref(), "publicKey", &public_key);
    let result = function
        .call1(&credentials, arg.as_ref())
        .map_err(|_| "passkey_failed".to_string())?;
    let promise = result
        .dyn_into::<Promise>()
        .map_err(|_| "passkey_failed".to_string())?;
    match JsFuture::from(promise).await {
        Ok(value) => {
            if value.is_null() || value.is_undefined() {
                Err("passkey_cancelled".to_string())
            } else {
                Ok(value)
            }
        }
        Err(err) => {
            let name = get_prop(&err, "name").as_string().unwrap_or_default();
            if name == "NotAllowedError" {
                Err("passkey_cancelled".to_string())
            } else {
                Err("passkey_failed".to_string())
            }
        }
    }
}

fn extension_results(credential: &JsValue) -> Value {
    let f = get_prop(credential, "getClientExtensionResults");
    if f.is_function() {
        if let Ok(func) = f.dyn_into::<Function>() {
            if let Ok(value) = func.call0(credential) {
                if let Ok(text) = js_sys::JSON::stringify(&value) {
                    if let Some(text) = text.as_string() {
                        if let Ok(v) = serde_json::from_str(&text) {
                            return v;
                        }
                    }
                }
            }
        }
    }
    json!({})
}

async fn create_passkey(options: &Value) -> Result<Value, String> {
    let public_key = prepare_public_key(options, false)?;
    let credential = credentials_call("create", public_key).await?;
    let response = get_prop(&credential, "response");
    let id = get_prop(&credential, "id").as_string().unwrap_or_default();
    let raw_id = value_to_b64(&get_prop(&credential, "rawId"), false)?
        .unwrap_or_else(|| id.clone());
    let cred_type = get_prop(&credential, "type").as_string().unwrap_or_default();
    Ok(json!({
        "id": id,
        "rawId": raw_id,
        "type": cred_type,
        "response": {
            "clientDataJSON": value_to_b64(&get_prop(&response, "clientDataJSON"), true)?.unwrap_or_default(),
            "attestationObject": value_to_b64(&get_prop(&response, "attestationObject"), true)?.unwrap_or_default(),
        },
        "clientExtensionResults": extension_results(&credential),
    }))
}

async fn get_assertion(options: &Value) -> Result<Value, String> {
    let public_key = prepare_public_key(options, true)?;
    let credential = credentials_call("get", public_key).await?;
    let response = get_prop(&credential, "response");
    let id = get_prop(&credential, "id").as_string().unwrap_or_default();
    let raw_id = value_to_b64(&get_prop(&credential, "rawId"), false)?
        .unwrap_or_else(|| id.clone());
    let cred_type = get_prop(&credential, "type").as_string().unwrap_or_default();
    Ok(json!({
        "id": id,
        "rawId": raw_id,
        "type": cred_type,
        "response": {
            "clientDataJSON": value_to_b64(&get_prop(&response, "clientDataJSON"), true)?.unwrap_or_default(),
            "authenticatorData": value_to_b64(&get_prop(&response, "authenticatorData"), true)?.unwrap_or_default(),
            "signature": value_to_b64(&get_prop(&response, "signature"), true)?.unwrap_or_default(),
            "userHandle": value_to_b64(&get_prop(&response, "userHandle"), false)?,
        },
        "clientExtensionResults": extension_results(&credential),
    }))
}

// --- auth flows ------------------------------------------------------------

fn auth_expired() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.csrf.clear();
        st.search_items.clear();
        st.queue.clear();
        st.current_index = None;
        st.current_track = None;
        st.play_mode = PlayMode::Normal;
        st.mode_note.clear();
        st.preparing = false;
        st.shuffle_loading = false;
        st.shuffle_prefetching = false;
        st.pending_add = None;
        st.current_playlist = None;
        st.playlists.clear();
        st.play_seq += 1;
    });
    let audio = audio_el();
    let _ = audio.pause();
    audio.set_src("");
    hide_banner();
    show_screen("screen-login");
    configure_login_ui();
}

fn configure_login_ui() {
    let (dev_auth, has_passkeys) = STATE.with(|s| {
        let st = s.borrow();
        (st.dev_auth, st.has_passkeys)
    });
    set_hidden(&get_el("btn-passkey"), !has_passkeys);
    set_hidden(&get_el("setup-block"), has_passkeys);
    set_hidden(&get_el("dev-block"), !dev_auth);
    set_text("login-error", "");
    set_text("setup-error", "");
    set_text("recovery-error", "");
}

async fn load_auth_config() {
    match api("GET", "/api/auth/config", None).await {
        Ok(cfg) => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.dev_auth = cfg.get("dev_auth").and_then(|v| v.as_bool()).unwrap_or(false);
                st.has_passkeys = cfg
                    .get("has_passkeys")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            });
        }
        Err(_) => {}
    }
}

async fn login_with_passkey(step_up: bool) -> Result<(), String> {
    let start = api(
        "POST",
        "/api/auth/login/start",
        Some(json!({ "step_up": step_up })),
    )
    .await?;
    let options = start.get("options").cloned().unwrap_or(Value::Null);
    let credential = get_assertion(&options).await?;
    let ceremony = start
        .get("ceremony")
        .cloned()
        .unwrap_or(Value::Null);
    let finish = api(
        "POST",
        "/api/auth/login/finish",
        Some(json!({ "ceremony": ceremony, "credential": credential })),
    )
    .await?;
    if let Some(csrf) = finish.get("csrf").and_then(|v| v.as_str()) {
        STATE.with(|s| s.borrow_mut().csrf = csrf.to_string());
    }
    Ok(())
}

async fn register_passkey(code: Option<String>, label: String) -> Result<Option<String>, String> {
    let mut body = serde_json::Map::new();
    body.insert("label".into(), Value::String(label));
    if let Some(code) = code {
        body.insert("code".into(), Value::String(code));
    }
    let start = api(
        "POST",
        "/api/auth/register/start",
        Some(Value::Object(body)),
    )
    .await?;
    let options = start.get("options").cloned().unwrap_or(Value::Null);
    let credential = create_passkey(&options).await?;
    let ceremony = start
        .get("ceremony")
        .cloned()
        .unwrap_or(Value::Null);
    let finish = api(
        "POST",
        "/api/auth/register/finish",
        Some(json!({ "ceremony": ceremony, "credential": credential })),
    )
    .await?;
    if let Some(csrf) = finish.get("csrf").and_then(|v| v.as_str()) {
        STATE.with(|s| s.borrow_mut().csrf = csrf.to_string());
    }
    STATE.with(|s| s.borrow_mut().has_passkeys = true);
    Ok(finish
        .get("recovery_code")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string()))
}

fn show_recovery_dialog(code: &str) {
    set_text("recovery-code-value", code);
    set_hidden(&get_el("dialog-recovery"), false);
}

async fn after_login() {
    show_screen("screen-app");
    hide_banner();
    set_hidden(&get_el("view-search"), true);
    set_hidden(&get_el("view-hidden"), true);
    set_hidden(&get_el("view-playlists"), true);
    set_hidden(&get_el("view-home"), false);
    set_tab_active("tab-home");
    load_home(false).await;
}

// --- app: tabs / banner / toast --------------------------------------------

fn set_tab_active(active: &str) {
    for id in ["tab-home", "tab-search", "tab-playlists", "tab-hidden"] {
        let el = get_el(id);
        let class = if id == active {
            "tab active"
        } else {
            "tab"
        };
        let _ = el.set_attribute("class", class);
    }
}

fn switch_tab(tab: &str) {
    set_tab_active(tab);
    set_hidden(&get_el("view-home"), tab != "home");
    set_hidden(&get_el("view-search"), tab != "search");
    set_hidden(&get_el("view-playlists"), tab != "playlists");
    set_hidden(&get_el("view-hidden"), tab != "hidden");
    if tab == "hidden" {
        spawn_local(async {
            load_hidden().await;
        });
    } else if tab == "playlists" {
        spawn_local(async {
            load_playlists().await;
        });
    }
}

// --- app: rendering track rows ---------------------------------------------

fn render_track_rows(container: &Element, tracks: &[Track]) {
    clear(container);
    let shared = Rc::new(tracks.to_vec());
    for (index, track) in tracks.iter().enumerate() {
        let row = create("div", Some("track-row"));
        let _ = row.set_attribute("data-video-id", &track.video_id);

        let cover: Element = match &track.thumbnail {
            Some(url) => {
                let img = create("img", Some("cover"));
                let _ = img.set_attribute("alt", "");
                let _ = img.set_attribute("loading", "lazy");
                let _ = img.set_attribute(
                    "src",
                    &format!("/api/cover?url={}", percent_encode(url)),
                );
                img
            }
            None => create("div", Some("cover")),
        };
        let _ = row.append_child(&cover);

        let meta = create("div", Some("track-meta"));
        append_text(&meta, "div", Some("track-title"), &track.title);
        append_text(&meta, "div", Some("track-sub"), &track.subtitle);
        let _ = row.append_child(&meta);

        let actions = create("div", Some("track-actions"));
        let play = create("button", None);
        let _ = play.set_attribute("type", "button");
        let _ = play.set_attribute("aria-label", "Play");
        play.set_text_content(Some("▶"));
        let play_track = track.clone();
        let play_queue = shared.clone();
        on_click(&play, move || {
            let t = play_track.clone();
            let q = (*play_queue).clone();
            spawn_local(async move {
                play_track_action(t, q, index, PlayMode::Normal, String::new()).await;
            });
        });
        let _ = actions.append_child(&play);

        let add = create("button", None);
        let _ = add.set_attribute("type", "button");
        let _ = add.set_attribute("aria-label", "Add to playlist");
        let _ = add.set_attribute("title", "Add to playlist");
        add.set_text_content(Some("＋"));
        let a_track = track.clone();
        on_click(&add, move || {
            let t = a_track.clone();
            spawn_local(async move {
                open_add_to_playlist(t).await;
            });
        });
        let _ = actions.append_child(&add);

        let dislike = create("button", None);
        let _ = dislike.set_attribute("type", "button");
        let _ = dislike.set_attribute("aria-label", "Dislike");
        let _ = dislike.set_attribute("title", "Dislike on YouTube");
        dislike.set_text_content(Some("👎"));
        let d_track = track.clone();
        on_click(&dislike, move || {
            let t = d_track.clone();
            spawn_local(async move {
                send_feedback(&t, "dislike").await;
            });
        });
        let _ = actions.append_child(&dislike);

        let not_interested = create("button", None);
        let _ = not_interested.set_attribute("type", "button");
        let _ = not_interested.set_attribute("aria-label", "Not interested");
        let _ = not_interested.set_attribute("title", "Tell YouTube: not interested");
        not_interested.set_text_content(Some("⊘"));
        let n_track = track.clone();
        on_click(&not_interested, move || {
            let t = n_track.clone();
            spawn_local(async move {
                send_feedback(&t, "dont_recommend").await;
            });
        });
        let _ = actions.append_child(&not_interested);
        let _ = row.append_child(&actions);
        let _ = container.append_child(&row);
    }
}

fn remove_video_nodes(video_id: &str) {
    let selector = format!(".track-row[data-video-id='{video_id}']");
    if let Ok(nodes) = document().query_selector_all(&selector) {
        for i in 0..nodes.length() {
            if let Some(node) = nodes.item(i) {
                if let Some(parent) = node.parent_node() {
                    let _ = parent.remove_child(&node);
                }
            }
        }
    }
}

fn remove_from_local_state(video_id: &str) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.search_items.retain(|t| t.video_id != video_id);
        let before = st.queue.len();
        st.queue.retain(|t| t.video_id != video_id);
        let removed_before_current = before - st.queue.len();
        if removed_before_current > 0 {
            if let Some(idx) = st.current_index {
                // Recompute the current index from the current track if possible.
                if let Some(current) = &st.current_track {
                    if let Some(new_idx) = st.queue.iter().position(|t| t.video_id == current.video_id) {
                        st.current_index = Some(new_idx);
                    } else if idx >= st.queue.len() {
                        st.current_index = None;
                    }
                }
            }
        }
    });
}

async fn send_feedback(track: &Track, mode: &str) {
    let body = json!({
        "video_id": track.video_id,
        "mode": mode,
        "feedback_token": track.feedback_token,
        "title": track.title,
        "subtitle": track.subtitle,
    });
    match api("POST", "/api/feedback", Some(body)).await {
        Ok(result) => {
            remove_video_nodes(&track.video_id);
            remove_from_local_state(&track.video_id);
            let remote = result.get("remote").and_then(|v| v.as_bool()).unwrap_or(false);
            if remote {
                show_toast(if mode == "dislike" {
                    "Disliked and hidden"
                } else {
                    "Hidden and sent to YouTube"
                });
            } else if let Some(warning) = result.get("warning").and_then(|v| v.as_str()) {
                show_toast(&format!("Hidden locally — {}", describe_error(warning)));
            } else {
                show_toast("Hidden locally");
            }
        }
        Err(code) => show_toast(&format!("Could not hide: {}", describe_error(&code))),
    }
}

// --- app: home / search / hidden -------------------------------------------

async fn load_home(force: bool) {
    let status = get_el("home-status");
    let has_sections = get_el("home-sections").child_element_count() > 0;
    status.set_text_content(Some(if has_sections && force {
        "Refreshing recommendations…"
    } else {
        "Loading recommendations…"
    }));
    set_hidden(&status, false);
    let path = if force {
        "/api/home?refresh=1"
    } else {
        "/api/home"
    };
    match api("GET", path, None).await {
        Ok(data) => {
            let sections = data
                .get("sections")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let container = get_el("home-sections");
            clear(&container);
            let mut count = 0usize;
            for section in sections {
                let title = section
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Recommended")
                    .to_string();
                let items_val = section
                    .get("items")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let items: Vec<Track> = items_val
                    .into_iter()
                    .filter_map(|v| serde_json::from_value::<Track>(v).ok())
                    .collect();
                if items.is_empty() {
                    continue;
                }
                count += items.len();
                append_text(&container, "h2", Some("section-title"), &title);
                let rows = create("div", Some("rows"));
                let _ = container.append_child(&rows);
                render_track_rows(&rows, &items);
            }
            if count == 0 {
                status.set_text_content(Some("No recommendations right now."));
                set_hidden(&status, false);
            } else {
                set_hidden(&status, true);
            }
            if let Some(warning) = data.get("warning").and_then(|v| v.as_str()) {
                show_banner(&format!("Showing cached recommendations — {}", describe_error(&warning)));
            } else {
                hide_banner();
            }
            if force {
                show_toast("Recommendations refreshed");
            }
        }
        Err(code) => {
            if !has_sections {
                status.set_text_content(Some(&describe_error(&code)));
                set_hidden(&status, false);
            }
            show_toast(&describe_error(&code));
        }
    }
}

async fn run_search() {
    let query = input_el("search-input").value();
    let query = query.trim().to_string();
    if query.is_empty() {
        set_text("search-status", "Enter a song or artist.");
        return;
    }
    set_text("search-status", "Searching…");
    let path = format!("/api/search?q={}&refresh=1", percent_encode(&query));
    match api("GET", &path, None).await {
        Ok(data) => {
            let items: Vec<Track> = data
                .get("items")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value::<Track>(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            STATE.with(|s| s.borrow_mut().search_items = items.clone());
            let container = get_el("search-results");
            render_track_rows(&container, &items);
            if items.is_empty() {
                set_text("search-status", "No results.");
            } else if let Some(warning) = data.get("warning").and_then(|v| v.as_str()) {
                set_text(
                    "search-status",
                    &format!("Cached results — {}", describe_error(warning)),
                );
            } else {
                set_text("search-status", &format!("{} results", items.len()));
            }
        }
        Err(code) => {
            set_text("search-status", &describe_error(&code));
        }
    }
}

async fn load_hidden() {
    set_text("hidden-status", "Loading…");
    let container = get_el("hidden-list");
    match api("GET", "/api/hidden", None).await {
        Ok(data) => {
            clear(&container);
            let items: Vec<HiddenItem> = data
                .get("items")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value::<HiddenItem>(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            if items.is_empty() {
                set_text("hidden-status", "Nothing hidden.");
                return;
            }
            set_text("hidden-status", "");
            for item in items {
                let row = create("div", Some("list-row"));
                let meta = create("div", Some("meta"));
                append_text(&meta, "div", Some("track-title"), &item.title);
                let reason = if item.reason == "dislike" {
                    "Disliked"
                } else {
                    "Not interested"
                };
                let sub = if item.artist.is_empty() {
                    reason.to_string()
                } else {
                    format!("{} · {}", item.artist, reason)
                };
                append_text(&meta, "div", Some("track-sub"), &sub);
                let _ = row.append_child(&meta);
                let restore = create("button", None);
                let _ = restore.set_attribute("type", "button");
                restore.set_text_content(Some("Restore"));
                let id = item.video_id.clone();
                on_click(&restore, move || {
                    let id = id.clone();
                    spawn_local(async move {
                        let path = format!("/api/hidden/{id}");
                        match api("DELETE", &path, None).await {
                            Ok(_) => {
                                show_toast("Restored locally");
                                load_hidden().await;
                            }
                            Err(code) => {
                                show_toast(&format!("Restore failed: {}", describe_error(&code)));
                            }
                        }
                    });
                });
                let _ = row.append_child(&restore);
                let _ = container.append_child(&row);
            }
        }
        Err(code) => set_text("hidden-status", &describe_error(&code)),
    }
}

// --- app: playlists --------------------------------------------------------

fn parse_playlists(data: &Value) -> Vec<PlaylistSummary> {
    data.get("playlists")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value::<PlaylistSummary>(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

async fn load_playlists() {
    set_text("playlists-status", "Loading playlists…");
    let list = get_el("playlists-list");
    clear(&list);
    match api("GET", "/api/playlists", None).await {
        Ok(data) => {
            let summaries = parse_playlists(&data);
            STATE.with(|s| s.borrow_mut().playlists = summaries.clone());
            set_hidden(&get_el("playlists-browser"), false);
            set_hidden(&get_el("playlist-detail"), true);
            STATE.with(|s| s.borrow_mut().current_playlist = None);
            if summaries.is_empty() {
                set_text(
                    "playlists-status",
                    "No playlists yet. Create one below or use ＋ on any track.",
                );
                return;
            }
            set_text("playlists-status", "");
            for summary in summaries {
                let row = create("div", Some("list-row"));
                let meta = create("div", Some("meta"));
                append_text(&meta, "div", Some("track-title"), &summary.name);
                let count_label = if summary.track_count == 1 {
                    "1 track".to_string()
                } else {
                    format!("{} tracks", summary.track_count)
                };
                append_text(&meta, "div", Some("track-sub"), &count_label);
                let _ = row.append_child(&meta);

                let actions = create("div", Some("row-actions"));
                let open = create("button", None);
                let _ = open.set_attribute("type", "button");
                open.set_text_content(Some("Open"));
                let open_id = summary.id;
                on_click(&open, move || {
                    spawn_local(async move {
                        open_playlist(open_id).await;
                    });
                });
                let _ = actions.append_child(&open);

                let loop_btn = create("button", None);
                let _ = loop_btn.set_attribute("type", "button");
                let _ = loop_btn.set_attribute("class", "primary");
                loop_btn.set_text_content(Some("▶ Loop"));
                let loop_id = summary.id;
                on_click(&loop_btn, move || {
                    spawn_local(async move {
                        play_playlist_by_id(loop_id).await;
                    });
                });
                let _ = actions.append_child(&loop_btn);
                let _ = row.append_child(&actions);
                let _ = list.append_child(&row);
            }
        }
        Err(code) => set_text("playlists-status", &describe_error(&code)),
    }
}

async fn open_playlist(id: i64) {
    match api("GET", &format!("/api/playlists/{id}"), None).await {
        Ok(data) => {
            if let Ok(detail) = serde_json::from_value::<PlaylistDetail>(data) {
                STATE.with(|s| s.borrow_mut().current_playlist = Some(detail.clone()));
                render_playlist_detail(&detail);
            } else {
                show_toast("Could not read playlist");
            }
        }
        Err(code) => show_toast(&format!("Playlist failed: {}", describe_error(&code))),
    }
}

fn render_playlist_detail(detail: &PlaylistDetail) {
    set_hidden(&get_el("playlists-browser"), true);
    set_hidden(&get_el("playlist-detail"), false);
    set_text("playlist-title", &detail.name);
    let count = detail.items.len();
    set_text(
        "playlist-status",
        &if count == 0 {
            "Empty playlist — add tracks with ＋ in For you or Search.".to_string()
        } else if count == 1 {
            "1 track".to_string()
        } else {
            format!("{count} tracks")
        },
    );
    let container = get_el("playlist-tracks");
    clear(&container);
    if detail.items.is_empty() {
        return;
    }
    let items = Rc::new(detail.items.clone());
    let playlist_name = detail.name.clone();
    for (index, track) in detail.items.iter().enumerate() {
        let row = create("div", Some("track-row"));
        let _ = row.set_attribute("data-video-id", &track.video_id);

        let cover: Element = match &track.thumbnail {
            Some(url) => {
                let img = create("img", Some("cover"));
                let _ = img.set_attribute("alt", "");
                let _ = img.set_attribute("loading", "lazy");
                let _ = img.set_attribute(
                    "src",
                    &format!("/api/cover?url={}", percent_encode(url)),
                );
                img
            }
            None => create("div", Some("cover")),
        };
        let _ = row.append_child(&cover);
        let meta = create("div", Some("track-meta"));
        append_text(&meta, "div", Some("track-title"), &track.title);
        append_text(&meta, "div", Some("track-sub"), &track.subtitle);
        let _ = row.append_child(&meta);

        let actions = create("div", Some("track-actions"));
        let play = create("button", None);
        let _ = play.set_attribute("type", "button");
        let _ = play.set_attribute("aria-label", "Play");
        play.set_text_content(Some("▶"));
        let play_track = track.clone();
        let play_items = items.clone();
        let play_name = playlist_name.clone();
        on_click(&play, move || {
            let t = play_track.clone();
            let q = (*play_items).clone();
            let note = format!("Looping playlist: {}", play_name);
            spawn_local(async move {
                play_track_action(t, q, index, PlayMode::LoopPlaylist, note).await;
            });
        });
        let _ = actions.append_child(&play);

        let remove = create("button", None);
        let _ = remove.set_attribute("type", "button");
        let _ = remove.set_attribute("aria-label", "Remove from playlist");
        let _ = remove.set_attribute("title", "Remove from playlist");
        remove.set_text_content(Some("✕"));
        let remove_id = detail.id;
        let remove_video = track.video_id.clone();
        on_click(&remove, move || {
            let video_id = remove_video.clone();
            spawn_local(async move {
                remove_playlist_item(remove_id, video_id).await;
            });
        });
        let _ = actions.append_child(&remove);
        let _ = row.append_child(&actions);
        let _ = container.append_child(&row);
    }
}

async fn remove_playlist_item(playlist_id: i64, video_id: String) {
    let path = format!("/api/playlists/{playlist_id}/items/{video_id}");
    match api("DELETE", &path, None).await {
        Ok(_) => {
            show_toast("Removed from playlist");
            open_playlist(playlist_id).await;
        }
        Err(code) => show_toast(&format!("Remove failed: {}", describe_error(&code))),
    }
}

async fn play_playlist_by_id(id: i64) {
    match api("GET", &format!("/api/playlists/{id}"), None).await {
        Ok(data) => {
            if let Ok(detail) = serde_json::from_value::<PlaylistDetail>(data) {
                STATE.with(|s| s.borrow_mut().current_playlist = Some(detail.clone()));
                if detail.items.is_empty() {
                    show_toast("Playlist is empty");
                    return;
                }
                let note = format!("Looping playlist: {}", detail.name);
                let first = detail.items[0].clone();
                play_track_action(first, detail.items, 0, PlayMode::LoopPlaylist, note).await;
            }
        }
        Err(code) => show_toast(&format!("Playlist failed: {}", describe_error(&code))),
    }
}

async fn play_current_playlist() {
    let detail = STATE.with(|s| s.borrow().current_playlist.clone());
    let Some(detail) = detail else {
        show_toast("Open a playlist first");
        return;
    };
    if detail.items.is_empty() {
        show_toast("Playlist is empty");
        return;
    }
    let note = format!("Looping playlist: {}", detail.name);
    let first = detail.items[0].clone();
    play_track_action(first, detail.items, 0, PlayMode::LoopPlaylist, note).await;
}

async fn delete_current_playlist() {
    let detail = STATE.with(|s| s.borrow().current_playlist.clone());
    let Some(detail) = detail else {
        return;
    };
    let confirmed = window()
        .confirm_with_message(&format!("Delete playlist \"{}\"?", detail.name))
        .unwrap_or(false);
    if !confirmed {
        return;
    }
    match api("DELETE", &format!("/api/playlists/{}", detail.id), None).await {
        Ok(_) => {
            STATE.with(|s| s.borrow_mut().current_playlist = None);
            show_toast("Playlist deleted");
            load_playlists().await;
        }
        Err(code) => show_toast(&format!("Delete failed: {}", describe_error(&code))),
    }
}

async fn create_playlist_from_form() {
    let raw = input_el("new-playlist-name").value();
    let name = raw.trim().to_string();
    if name.is_empty() {
        set_text("playlists-status", "Enter a playlist name.");
        return;
    }
    match api("POST", "/api/playlists", Some(json!({ "name": name }))).await {
        Ok(_) => {
            input_el("new-playlist-name").set_value("");
            show_toast("Playlist created");
            load_playlists().await;
        }
        Err(code) => set_text("playlists-status", &describe_error(&code)),
    }
}

// --- app: add-to-playlist overlay ------------------------------------------

fn close_add_to_playlist_panel() {
    STATE.with(|s| s.borrow_mut().pending_add = None);
    set_text("playlist-add-error", "");
    set_hidden(&get_el("panel-playlist-add"), true);
}

async fn open_add_to_playlist(track: Track) {
    STATE.with(|s| s.borrow_mut().pending_add = Some(track.clone()));
    set_text("playlist-add-track", &track.title);
    set_text("playlist-add-error", "");
    input_el("new-playlist-name-add").set_value("");
    set_hidden(&get_el("panel-playlist-add"), false);
    let choices = get_el("playlist-choices");
    clear(&choices);
    match api("GET", "/api/playlists", None).await {
        Ok(data) => {
            let summaries = parse_playlists(&data);
            STATE.with(|s| s.borrow_mut().playlists = summaries.clone());
            if summaries.is_empty() {
                append_text(
                    &choices,
                    "p",
                    Some("hint"),
                    "No playlists yet — create one below.",
                );
                return;
            }
            for summary in summaries {
                let button = create("button", Some("playlist-choice"));
                let _ = button.set_attribute("type", "button");
                button.set_text_content(Some(&format!(
                    "{} ({} tracks)",
                    summary.name, summary.track_count
                )));
                let id = summary.id;
                let name = summary.name.clone();
                on_click(&button, move || {
                    let name = name.clone();
                    spawn_local(async move {
                        add_pending_to_playlist(id, name).await;
                    });
                });
                let _ = choices.append_child(&button);
            }
        }
        Err(code) => set_text("playlist-add-error", &describe_error(&code)),
    }
}

async fn add_pending_to_playlist(playlist_id: i64, playlist_name: String) {
    let pending = STATE.with(|s| s.borrow().pending_add.clone());
    let Some(track) = pending else {
        return;
    };
    let body = json!({
        "video_id": track.video_id,
        "title": track.title,
        "subtitle": track.subtitle,
        "thumbnail": track.thumbnail,
        "feedback_token": track.feedback_token,
    });
    match api(
        "POST",
        &format!("/api/playlists/{playlist_id}/items"),
        Some(body),
    )
    .await
    {
        Ok(result) => {
            let added = result.get("added").and_then(|v| v.as_bool()).unwrap_or(true);
            close_add_to_playlist_panel();
            if added {
                show_toast(&format!("Added to {}", playlist_name));
            } else {
                show_toast(&format!("Already in {}", playlist_name));
            }
        }
        Err(code) => set_text(
            "playlist-add-error",
            &format!("Could not add: {}", describe_error(&code)),
        ),
    }
}

async fn create_playlist_for_pending() {
    let raw = input_el("new-playlist-name-add").value();
    let name = raw.trim().to_string();
    if name.is_empty() {
        set_text("playlist-add-error", "Enter a playlist name.");
        return;
    }
    match api("POST", "/api/playlists", Some(json!({ "name": name }))).await {
        Ok(data) => {
            let id = data
                .pointer("/playlist/id")
                .and_then(|v| v.as_i64());
            let Some(id) = id else {
                set_text("playlist-add-error", "Could not create playlist.");
                return;
            };
            add_pending_to_playlist(id, name).await;
        }
        Err(code) => set_text("playlist-add-error", &describe_error(&code)),
    }
}

// --- app: player -----------------------------------------------------------

fn set_player_status(text: &str) {
    set_text("player-status", text);
}

fn update_play_icon(playing: bool) {
    get_el("btn-play").set_text_content(Some(if playing { "⏸" } else { "▶" }));
}

fn highlight_current(video_id: &str) {
    if let Ok(nodes) = document().query_selector_all(".track-row.current") {
        for i in 0..nodes.length() {
            if let Some(node) = nodes.item(i) {
                if let Ok(el) = node.dyn_into::<Element>() {
                    let _ = el.class_list().remove_1("current");
                }
            }
        }
    }
    let selector = format!(".track-row[data-video-id='{video_id}']");
    if let Ok(Some(node)) = document().query_selector(&selector) {
        let _ = node.class_list().add_1("current");
    }
}

async fn play_track_action(
    track: Track,
    queue: Vec<Track>,
    index: usize,
    mode: PlayMode,
    note: String,
) {
    let seq = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.queue = queue;
        st.current_index = Some(index);
        st.current_track = Some(track.clone());
        st.play_mode = mode;
        st.mode_note = note;
        st.preparing = true;
        st.play_seq += 1;
        st.play_seq
    });
    // Keep any currently playing audio running while the next track is
    // prepared; switching the source only happens in start_audio() once ready.
    set_hidden(&get_el("player"), false);
    set_text("player-title", &track.title);
    set_text("player-artist", &track.subtitle);
    set_text("time-cur", "0:00");
    set_text("time-dur", "0:00");
    input_el("seek").set_value("0");
    highlight_current(&track.video_id);
    set_player_status("Preparing next track…");
    prepare_and_play(
        track.video_id.clone(),
        track.title.clone(),
        track.subtitle.clone(),
        seq,
    )
    .await;
}

fn is_current(seq: u64) -> bool {
    STATE.with(|s| s.borrow().play_seq == seq)
}

fn finish_preparing(seq: u64) {
    if is_current(seq) {
        STATE.with(|s| s.borrow_mut().preparing = false);
    }
}

fn fail_preparing(seq: u64) {
    if is_current(seq) {
        STATE.with(|s| s.borrow_mut().preparing = false);
        let audio = audio_el();
        let _ = audio.pause();
        update_play_icon(false);
    }
}

fn current_mode_note() -> String {
    STATE.with(|s| s.borrow().mode_note.clone())
}

async fn prepare_and_play(video_id: String, title: String, artist: String, seq: u64) {
    if !is_current(seq) {
        return;
    }
    let body = json!({ "title": title, "artist": artist });
    let path = format!("/api/tracks/{video_id}/prepare");
    let mut state_value = match api("POST", &path, Some(body)).await {
        Ok(v) => v,
        Err(code) => {
            if is_current(seq) {
                set_player_status(&format!("Prepare failed: {}", describe_error(&code)));
                fail_preparing(seq);
            }
            return;
        }
    };
    for _ in 0..300 {
        if !is_current(seq) {
            return;
        }
        let status = state_value
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("absent")
            .to_string();
        match status.as_str() {
            "ready" => {
                start_audio(&video_id, seq).await;
                return;
            }
            "error" => {
                let message = state_value
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error");
                if is_current(seq) {
                    set_player_status(&format!("Download failed: {message}"));
                    fail_preparing(seq);
                }
                return;
            }
            "absent" | "queued" => {
                if is_current(seq) {
                    set_player_status("Queued for download…");
                }
            }
            "downloading" => {
                if is_current(seq) {
                    set_player_status("Downloading audio…");
                }
            }
            "transcoding" => {
                if is_current(seq) {
                    set_player_status("Converting audio…");
                }
            }
            _ => {}
        }
        sleep_ms(700).await;
        if !is_current(seq) {
            return;
        }
        let status_path = format!("/api/tracks/{video_id}/status");
        state_value = match api("GET", &status_path, None).await {
            Ok(v) => v,
            Err(code) => {
                if is_current(seq) {
                    set_player_status(&format!("Status failed: {}", describe_error(&code)));
                    fail_preparing(seq);
                }
                return;
            }
        };
    }
    if is_current(seq) {
        set_player_status("Still preparing — tap ▶ when ready");
        finish_preparing(seq);
    }
}

fn prefetch_track(video_id: String) {
    spawn_local(async move {
        let path = format!("/api/tracks/{video_id}/prepare");
        let _ = api("POST", &path, Some(json!({}))).await;
    });
}

fn spawn_shuffle_prefetch(seq: u64) {
    let should = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.shuffle_prefetching || st.shuffle_loading {
            return false;
        }
        st.shuffle_prefetching = true;
        true
    });
    if !should {
        return;
    }
    spawn_local(async move {
        let ids = STATE.with(|s| {
            let st = s.borrow();
            if st.play_seq != seq || st.play_mode != PlayMode::Shuffle {
                return None;
            }
            Some(
                st.queue
                    .iter()
                    .map(|t| t.video_id.clone())
                    .take(300)
                    .collect::<Vec<_>>(),
            )
        });
        let Some(ids) = ids else {
            STATE.with(|s| s.borrow_mut().shuffle_prefetching = false);
            return;
        };
        let path = format!(
            "/api/shuffle?count=10&exclude={}",
            percent_encode(&ids.join(","))
        );
        let result = api("GET", &path, None).await;
        let items: Vec<Track> = match &result {
            Ok(data) => data
                .get("items")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value::<Track>(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let appended = STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.shuffle_prefetching = false;
            if st.play_seq != seq || st.play_mode != PlayMode::Shuffle || items.is_empty() {
                return false;
            }
            st.queue.extend(items);
            true
        });
        if appended {
            prefetch_ahead();
        }
    });
}

fn prefetch_ahead() {
    let snapshot = STATE.with(|s| {
        let st = s.borrow();
        let idx = st.current_index?;
        Some((st.play_seq, idx, st.queue.clone(), st.play_mode))
    });
    let Some((seq, idx, queue, mode)) = snapshot else {
        return;
    };
    let len = queue.len();
    if len == 0 {
        return;
    }
    let mut next_ids: Vec<String> = Vec::new();
    match mode {
        PlayMode::Normal => {
            for offset in 1..=2 {
                if idx + offset < len {
                    next_ids.push(queue[idx + offset].video_id.clone());
                }
            }
        }
        PlayMode::LoopPlaylist => {
            let max_offset = if len == 1 { 1 } else { 2 };
            for offset in 1..=max_offset {
                let next_idx = (idx + offset) % len;
                next_ids.push(queue[next_idx].video_id.clone());
            }
        }
        PlayMode::Shuffle => {
            if idx + 2 >= len {
                spawn_shuffle_prefetch(seq);
            }
            for offset in 1..=2 {
                if idx + offset < len {
                    next_ids.push(queue[idx + offset].video_id.clone());
                }
            }
        }
    }
    for id in next_ids {
        prefetch_track(id);
    }
}

async fn start_audio(video_id: &str, seq: u64) {
    if !is_current(seq) {
        return;
    }
    finish_preparing(seq);
    let audio = audio_el();
    audio.set_src(&format!("/api/audio/{video_id}"));
    set_player_status("Loading…");
    prefetch_ahead();
    match audio.play() {
        Ok(promise) => match JsFuture::from(promise).await {
            Ok(_) => {
                if is_current(seq) {
                    update_play_icon(true);
                    let note = current_mode_note();
                    set_player_status(&note);
                }
            }
            Err(err) => {
                // iOS may require a fresh tap after the download wait.
                let name = get_prop(&err, "name").as_string().unwrap_or_default();
                if is_current(seq) {
                    update_play_icon(false);
                    set_player_status(if name == "NotAllowedError" {
                        "Ready — tap ▶ to play"
                    } else {
                        "Tap ▶ to try again"
                    });
                }
            }
        },
        Err(_) => {
            if is_current(seq) {
                set_player_status("Ready — tap ▶ to play");
            }
        }
    }
}

async fn start_shuffle() {
    let already_loading = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.shuffle_loading {
            return true;
        }
        st.shuffle_loading = true;
        false
    });
    if already_loading {
        return;
    }
    let before_seq = STATE.with(|s| s.borrow().play_seq);
    let exclude_ids: Vec<String> = STATE.with(|s| {
        s.borrow()
            .queue
            .iter()
            .map(|t| t.video_id.clone())
            .take(100)
            .collect()
    });
    let mut path = "/api/shuffle?count=12&refresh=1".to_string();
    if !exclude_ids.is_empty() {
        path.push_str(&format!("&exclude={}", percent_encode(&exclude_ids.join(","))));
    }
    set_player_status("Loading shuffle suggestions…");
    let result = api("GET", &path, None).await;
    STATE.with(|s| s.borrow_mut().shuffle_loading = false);
    match result {
        Ok(data) => {
            if !is_current(before_seq) {
                return;
            }
            let items: Vec<Track> = data
                .get("items")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value::<Track>(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            if items.is_empty() {
                show_toast("No shuffle suggestions available");
                set_player_status("No shuffle suggestions");
                return;
            }
            if let Some(warning) = data.get("warning").and_then(|v| v.as_str()) {
                show_toast(&format!(
                    "Using cached suggestions — {}",
                    describe_error(warning)
                ));
            }
            let first = items[0].clone();
            play_track_action(
                first,
                items,
                0,
                PlayMode::Shuffle,
                "Shuffle suggestions".to_string(),
            )
            .await;
        }
        Err(code) => {
            set_player_status(&format!("Shuffle failed: {}", describe_error(&code)));
            show_toast(&format!("Shuffle failed: {}", describe_error(&code)));
        }
    }
}

async fn shuffle_extend_and_play(
    old_idx: usize,
    old_queue: Vec<Track>,
    seq: u64,
    note: String,
) {
    let already_loading = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.shuffle_loading {
            return true;
        }
        st.shuffle_loading = true;
        false
    });
    if already_loading {
        return;
    }
    set_player_status("Shuffle • loading more suggestions…");
    let exclude_ids: Vec<String> = old_queue
        .iter()
        .map(|t| t.video_id.clone())
        .take(300)
        .collect();
    let path = format!(
        "/api/shuffle?count=10&exclude={}",
        percent_encode(&exclude_ids.join(","))
    );
    let mut items_opt: Option<Vec<Track>> = None;
    let mut last_err: Option<String> = None;
    for attempt in 0..3 {
        match api("GET", &path, None).await {
            Ok(data) => {
                let items: Vec<Track> = data
                    .get("items")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| serde_json::from_value::<Track>(v.clone()).ok())
                            .collect()
                    })
                    .unwrap_or_default();
                if !items.is_empty() {
                    items_opt = Some(items);
                    break;
                }
                last_err = Some("yt_upstream".to_string());
            }
            Err(code) => last_err = Some(code),
        }
        if attempt < 2 {
            sleep_ms(1200).await;
        }
    }
    STATE.with(|s| s.borrow_mut().shuffle_loading = false);
    if !is_current(seq) {
        return;
    }
    if let Some(items) = items_opt {
        let plan = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.play_seq != seq
                || st.play_mode != PlayMode::Shuffle
                || st.current_index != Some(old_idx)
            {
                return None;
            }
            let start = st.queue.len();
            st.queue.extend(items);
            let new_idx = start;
            if new_idx >= st.queue.len() {
                return None;
            }
            Some((st.queue[new_idx].clone(), st.queue.clone(), new_idx))
        });
        if let Some((track, queue, new_idx)) = plan {
            play_track_action(track, queue, new_idx, PlayMode::Shuffle, note).await;
        }
    } else {
        let code = last_err.unwrap_or_else(|| "network".to_string());
        let message = format!("Shuffle failed: {} — tap next to retry", describe_error(&code));
        set_player_status(&message);
        show_toast(&message);
    }
}

async fn play_relative(delta: i32) {
    let snapshot = STATE.with(|s| {
        let st = s.borrow();
        let queue = st.queue.clone();
        if queue.is_empty() {
            return None;
        }
        let idx = st.current_index?;
        Some((st.play_mode, idx, queue, st.mode_note.clone(), st.play_seq))
    });
    let Some((mode, idx, queue, note, seq)) = snapshot else {
        set_player_status("Queue is empty");
        return;
    };
    let len = queue.len();
    match mode {
        PlayMode::Normal => {
            let next = idx as i32 + delta;
            if next < 0 || next as usize >= len {
                set_player_status(if delta < 0 { "Start of queue" } else { "End of queue" });
                return;
            }
            let next_idx = next as usize;
            play_track_action(
                queue[next_idx].clone(),
                queue,
                next_idx,
                PlayMode::Normal,
                note,
            )
            .await;
        }
        PlayMode::LoopPlaylist => {
            let next_idx = (idx as i32 + delta).rem_euclid(len as i32) as usize;
            play_track_action(
                queue[next_idx].clone(),
                queue,
                next_idx,
                PlayMode::LoopPlaylist,
                note,
            )
            .await;
        }
        PlayMode::Shuffle => {
            let next = idx as i32 + delta;
            if delta >= 0 {
                if next >= 0 && (next as usize) < len {
                    let next_idx = next as usize;
                    play_track_action(
                        queue[next_idx].clone(),
                        queue,
                        next_idx,
                        PlayMode::Shuffle,
                        note,
                    )
                    .await;
                } else {
                    shuffle_extend_and_play(idx, queue, seq, note).await;
                }
            } else if next >= 0 {
                let next_idx = next as usize;
                play_track_action(
                    queue[next_idx].clone(),
                    queue,
                    next_idx,
                    PlayMode::Shuffle,
                    note,
                )
                .await;
            } else {
                set_player_status("Start of shuffle queue");
            }
        }
    }
}

fn current_track_view() -> Option<(Track, Vec<Track>, usize, PlayMode, String)> {
    STATE.with(|s| {
        let st = s.borrow();
        let track = st.current_track.clone()?;
        Some((
            track,
            st.queue.clone(),
            st.current_index.unwrap_or(0),
            st.play_mode,
            st.mode_note.clone(),
        ))
    })
}

// --- settings --------------------------------------------------------------

async fn open_settings() {
    set_hidden(&get_el("panel-settings"), false);
    set_text("settings-error", "");
    let _ = refresh_settings().await;
}

async fn refresh_settings() {
    let cache = api("GET", "/api/cache", None).await;
    let passkeys = api("GET", "/api/auth/passkeys", None).await;
    let sessions = api("GET", "/api/auth/sessions", None).await;

    if let Ok(data) = &cache {
        let count = data.get("audio_count").and_then(|v| v.as_u64()).unwrap_or(0);
        let bytes = data.get("audio_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
        let limit = data
            .get("cache_limit_bytes")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let covers = data.get("cover_count").and_then(|v| v.as_u64()).unwrap_or(0);
        let hidden = data.get("hidden_count").and_then(|v| v.as_u64()).unwrap_or(0);
        set_text(
            "cache-stats",
            &format!(
                "{} tracks · {} of {} · {} covers · {} hidden",
                count,
                format_bytes(bytes),
                format_bytes(limit),
                covers,
                hidden
            ),
        );
    }

    if let Ok(data) = &passkeys {
        let list = get_el("passkey-list");
        clear(&list);
        let items: Vec<PasskeyItem> = data
            .get("passkeys")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| serde_json::from_value::<PasskeyItem>(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        let can_delete = items.len() > 1;
        for item in items {
            let row = create("div", Some("list-row"));
            let meta = create("div", Some("meta"));
            append_text(&meta, "div", Some("track-title"), &item.label);
            let used = item
                .last_used
                .map(|t| format!("last used {}", format_ts(t)))
                .unwrap_or_else(|| "never used".to_string());
            let sub = format!("created {} · {}", format_ts(item.created), used);
            append_text(&meta, "div", Some("track-sub"), &sub);
            let _ = row.append_child(&meta);
            if can_delete {
                let del = create("button", None);
                let _ = del.set_attribute("type", "button");
                let _ = del.set_attribute("class", "danger");
                del.set_text_content(Some("Remove"));
                let id = item.id.clone();
                on_click(&del, move || {
                    let id = id.clone();
                    spawn_local(async move {
                        let path = format!("/api/auth/passkeys/{id}");
                        let mut result = api("DELETE", &path, None).await;
                        if result.as_ref().err().map(|c| c == "step_up_required").unwrap_or(false) {
                            match login_with_passkey(true).await {
                                Ok(()) => result = api("DELETE", &path, None).await,
                                Err(err) => result = Err(err),
                            }
                        }
                        match result {
                            Ok(_) => {
                                show_toast("Passkey removed");
                                let _ = refresh_settings().await;
                            }
                            Err(code) => set_text("settings-error", &describe_error(&code)),
                        }
                    });
                });
                let _ = row.append_child(&del);
            }
            let _ = list.append_child(&row);
        }
    }

    if let Ok(data) = &sessions {
        let list = get_el("browser-sessions");
        clear(&list);
        let items: Vec<BrowserSessionItem> = data
            .get("sessions")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| serde_json::from_value::<BrowserSessionItem>(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        for item in items {
            let row = create("div", Some("list-row"));
            let meta = create("div", Some("meta"));
            let title = if item.current {
                "This browser".to_string()
            } else {
                item.user_agent.clone()
            };
            append_text(&meta, "div", Some("track-title"), &title);
            append_text(
                &meta,
                "div",
                Some("track-sub"),
                &format!("last seen {}", format_ts(item.last_seen)),
            );
            let _ = row.append_child(&meta);
            if !item.current {
                let revoke = create("button", None);
                let _ = revoke.set_attribute("type", "button");
                let _ = revoke.set_attribute("class", "danger");
                revoke.set_text_content(Some("Revoke"));
                let id = item.id.clone();
                on_click(&revoke, move || {
                    let id = id.clone();
                    spawn_local(async move {
                        let path = format!("/api/auth/sessions/{id}");
                        let mut result = api("DELETE", &path, None).await;
                        if result.as_ref().err().map(|c| c == "step_up_required").unwrap_or(false) {
                            match login_with_passkey(true).await {
                                Ok(()) => result = api("DELETE", &path, None).await,
                                Err(err) => result = Err(err),
                            }
                        }
                        match result {
                            Ok(_) => {
                                show_toast("Session revoked");
                                let _ = refresh_settings().await;
                            }
                            Err(code) => set_text("settings-error", &describe_error(&code)),
                        }
                    });
                });
                let _ = row.append_child(&revoke);
            }
            let _ = list.append_child(&row);
        }
    }
}

// --- init ------------------------------------------------------------------

#[wasm_bindgen(start)]
pub fn start() {
    // Wire audio events and static controls once.
    let audio = audio_el();
    on_event(&audio, "timeupdate", |_| {
        let audio = audio_el();
        let current = audio.current_time();
        let duration = audio.duration();
        set_text("time-cur", &format_time(current));
        if duration.is_finite() && duration > 0.0 {
            set_text("time-dur", &format_time(duration));
            input_el("seek").set_value(&format!("{:.2}", (current / duration) * 100.0));
        }
    });
    on_event(&audio, "loadedmetadata", |_| {
        let duration = audio_el().duration();
        if duration.is_finite() {
            set_text("time-dur", &format_time(duration));
        }
    });
    on_event(&audio, "ended", |_| {
        let audio_src = audio_el().src();
        let should_advance = STATE.with(|s| {
            let st = s.borrow();
            if st.preparing {
                return false;
            }
            let Some(current) = &st.current_track else {
                return false;
            };
            audio_src.contains(&format!("/api/audio/{}", current.video_id))
        });
        if should_advance {
            update_play_icon(false);
            spawn_local(async {
                play_relative(1).await;
            });
        }
    });
    on_event(&audio, "error", |_| {
        set_player_status("Playback error — check the track or retry");
    });
    on_event(&audio, "play", |_| update_play_icon(true));
    on_event(&audio, "pause", |_| update_play_icon(false));

    on_event(&input_el("seek"), "input", |_| {
        let audio = audio_el();
        let duration = audio.duration();
        if duration.is_finite() && duration > 0.0 {
            let value: f64 = input_el("seek").value().parse().unwrap_or(0.0);
            audio.set_current_time(duration * value / 100.0);
        }
    });

    // login screen
    on_click(&get_el("btn-passkey"), || {
        set_text("login-error", "");
        spawn_local(async {
            match login_with_passkey(false).await {
                Ok(()) => after_login().await,
                Err(code) => set_text("login-error", &describe_error(&code)),
            }
        });
    });
    on_click(&get_el("btn-setup-toggle"), || {
        let block = get_el("setup-block");
        let hidden = block.class_list().contains("hidden");
        set_hidden(&block, !hidden);
    });
    on_click(&get_el("btn-recovery-toggle"), || {
        let block = get_el("recovery-block");
        let hidden = block.class_list().contains("hidden");
        set_hidden(&block, !hidden);
    });
    on_click(&get_el("btn-setup"), || {
        set_text("setup-error", "");
        let label = input_el("device-label").value();
        let label = if label.trim().is_empty() {
            "Passkey".to_string()
        } else {
            label.trim().to_string()
        };
        let grant = STATE.with(|s| s.borrow().register_grant.clone());
        let code = grant.or_else(|| {
            let value = input_el("enrol-code").value();
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        let Some(code) = code else {
            set_text("setup-error", "Enter the enrolment code from the server.");
            return;
        };
        spawn_local(async move {
            match register_passkey(Some(code), label).await {
                Ok(recovery) => {
                    STATE.with(|s| s.borrow_mut().register_grant = None);
                    input_el("enrol-code").set_value("");
                    if let Some(code) = recovery {
                        show_recovery_dialog(&code);
                    }
                    after_login().await;
                }
                Err(err) => set_text("setup-error", &describe_error(&err)),
            }
        });
    });
    on_click(&get_el("btn-recovery"), || {
        set_text("recovery-error", "");
        let code = input_el("recovery-code").value();
        spawn_local(async move {
            match api(
                "POST",
                "/api/auth/recover",
                Some(json!({ "recovery_code": code })),
            )
            .await
            {
                Ok(result) => {
                    if let Some(grant) = result.get("grant").and_then(|v| v.as_str()) {
                        STATE.with(|s| s.borrow_mut().register_grant = Some(grant.to_string()));
                    }
                    input_el("recovery-code").set_value("");
                    set_hidden(&get_el("recovery-block"), true);
                    set_hidden(&get_el("setup-block"), false);
                    set_hidden(&get_el("btn-passkey"), true);
                    set_text(
                        "setup-error",
                        "Recovery code accepted. Create a new passkey for this device.",
                    );
                }
                Err(err) => set_text("recovery-error", &describe_error(&err)),
            }
        });
    });
    on_click(&get_el("btn-dev"), || {
        set_text("login-error", "");
        let token = input_el("dev-token").value();
        spawn_local(async move {
            match api("POST", "/api/login", Some(json!({ "token": token }))).await {
                Ok(result) => {
                    if let Some(csrf) = result.get("csrf").and_then(|v| v.as_str()) {
                        STATE.with(|s| s.borrow_mut().csrf = csrf.to_string());
                    }
                    input_el("dev-token").set_value("");
                    after_login().await;
                }
                Err(code) => set_text("login-error", &describe_error(&code)),
            }
        });
    });
    on_click(&get_el("btn-saved-recovery"), || {
        set_hidden(&get_el("dialog-recovery"), true);
    });

    // app controls
    on_click(&get_el("tab-home"), || switch_tab("home"));
    on_click(&get_el("tab-search"), || switch_tab("search"));
    on_click(&get_el("tab-playlists"), || switch_tab("playlists"));
    on_click(&get_el("tab-hidden"), || switch_tab("hidden"));
    on_click(&get_el("btn-shuffle"), || {
        spawn_local(async {
            start_shuffle().await;
        });
    });
    on_click(&get_el("btn-refresh"), || {
        spawn_local(async {
            load_home(true).await;
        });
    });
    on_click(&get_el("btn-settings"), || {
        spawn_local(async {
            open_settings().await;
        });
    });
    on_click(&get_el("banner-dismiss"), || hide_banner());
    on_event(&get_el("search-form"), "submit", |ev| {
        ev.prevent_default();
        spawn_local(async {
            run_search().await;
        });
    });

    on_click(&get_el("btn-play"), || {
        let audio = audio_el();
        if audio.src().is_empty() || audio.src().ends_with("/") {
            if let Some((track, queue, index, mode, note)) = current_track_view() {
                spawn_local(async move {
                    play_track_action(track, queue, index, mode, note).await;
                });
            }
            return;
        }
        if audio.paused() {
            if let Ok(promise) = audio.play() {
                if let Ok(promise) = promise.dyn_into::<Promise>() {
                    spawn_local(async move {
                        match JsFuture::from(promise).await {
                            Ok(_) => {
                                update_play_icon(true);
                                let note = current_mode_note();
                                set_player_status(&note);
                            }
                            Err(err) => {
                                let name = get_prop(&err, "name").as_string().unwrap_or_default();
                                if name != "AbortError" {
                                    set_player_status("Tap ▶ to try again");
                                }
                            }
                        }
                    });
                }
            }
        } else {
            let _ = audio.pause();
            update_play_icon(false);
        }
    });
    on_click(&get_el("btn-prev"), || {
        spawn_local(async {
            play_relative(-1).await;
        });
    });
    on_click(&get_el("btn-next"), || {
        spawn_local(async {
            play_relative(1).await;
        });
    });

    // playlist controls
    on_event(&get_el("new-playlist-form"), "submit", |ev| {
        ev.prevent_default();
        spawn_local(async {
            create_playlist_from_form().await;
        });
    });
    on_click(&get_el("playlist-back"), || {
        STATE.with(|s| s.borrow_mut().current_playlist = None);
        set_hidden(&get_el("playlist-detail"), true);
        spawn_local(async {
            load_playlists().await;
        });
    });
    on_click(&get_el("btn-playlist-play"), || {
        spawn_local(async {
            play_current_playlist().await;
        });
    });
    on_click(&get_el("btn-playlist-delete"), || {
        spawn_local(async {
            delete_current_playlist().await;
        });
    });
    on_click(&get_el("btn-playlist-add-close"), || {
        close_add_to_playlist_panel();
    });
    on_click(&get_el("btn-create-playlist-add"), || {
        spawn_local(async {
            create_playlist_for_pending().await;
        });
    });

    // settings controls
    on_click(&get_el("btn-settings-close"), || {
        set_hidden(&get_el("panel-settings"), true);
    });
    on_click(&get_el("btn-clear-cache"), || {
        let confirmed = window()
            .confirm_with_message("Delete all cached audio files? Hidden tracks and passkeys stay.")
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        spawn_local(async {
            match api("DELETE", "/api/cache/audio", None).await {
                Ok(result) => {
                    let freed = result.get("bytes_freed").and_then(|v| v.as_u64()).unwrap_or(0);
                    show_toast(&format!("Cleared {} of audio", format_bytes(freed)));
                    let _ = refresh_settings().await;
                }
                Err(code) => set_text("settings-error", &describe_error(&code)),
            }
        });
    });
    on_click(&get_el("btn-add-passkey"), || {
        set_text("settings-error", "");
        let label = input_el("add-passkey-label").value();
        let label = if label.trim().is_empty() {
            "Passkey".to_string()
        } else {
            label.trim().to_string()
        };
        spawn_local(async move {
            let mut result = register_passkey(None, label.clone()).await;
            if result.as_ref().err().map(|c| c == "step_up_required").unwrap_or(false) {
                match login_with_passkey(true).await {
                    Ok(()) => result = register_passkey(None, label).await,
                    Err(err) => result = Err(err),
                }
            }
            match result {
                Ok(recovery) => {
                    input_el("add-passkey-label").set_value("");
                    if let Some(code) = recovery {
                        show_recovery_dialog(&code);
                    }
                    show_toast("Passkey added");
                    let _ = refresh_settings().await;
                }
                Err(code) => set_text("settings-error", &describe_error(&code)),
            }
        });
    });
    on_click(&get_el("btn-logout-all"), || {
        spawn_local(async {
            match api("POST", "/api/auth/logout-all", None).await {
                Ok(_) => auth_expired(),
                Err(code) => set_text("settings-error", &describe_error(&code)),
            }
        });
    });
    on_click(&get_el("btn-logout"), || {
        spawn_local(async {
            let _ = api("POST", "/api/auth/logout", None).await;
            auth_expired();
        });
    });

    if let Some(body) = document().body() {
        let _ = body.set_attribute("data-ready", "1");
    }

    spawn_local(async {
        load_auth_config().await;
        match api("GET", "/api/me", None).await {
            Ok(me) => {
                if let Some(csrf) = me.get("csrf").and_then(|v| v.as_str()) {
                    STATE.with(|s| s.borrow_mut().csrf = csrf.to_string());
                }
                after_login().await;
            }
            Err(_) => {
                show_screen("screen-login");
                configure_login_ui();
            }
        }
    });
}
