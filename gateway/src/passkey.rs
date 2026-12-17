//! On-disk state: passkey credentials, enrolment/recovery codes and the audit log.
//!
//! Everything here is written atomically (temp file with `O_EXCL` in the same
//! directory, `fsync`, `rename`) and mode 0600. Nothing in this module logs or
//! returns secret material except the one-time codes, which are printed once by
//! the caller.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use webauthn_rs::prelude::Passkey;

use crate::auth;
use crate::auth::ct_eq;

pub const CREDENTIALS_FILE: &str = "credentials.json";
pub const RECOVERY_FILE: &str = "recovery.json";
pub const ENROLL_FILE: &str = "enroll.json";
pub const AUDIT_FILE: &str = "audit.log";
pub const EPOCH_FILE: &str = "epoch.json";

const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
/// Characters per group in a human-typed code.
const GROUP_LEN: usize = 5;
/// Enrolment code: 4 groups = 20 chars = 100 bits.
const ENROLL_GROUPS: usize = 4;
/// Recovery code: 6 groups = 30 chars = 150 bits (spec asks for >= 128).
const RECOVERY_GROUPS: usize = 6;
pub const ENROLL_CODE_LEN: usize = ENROLL_GROUPS * GROUP_LEN;
pub const RECOVERY_CODE_LEN: usize = RECOVERY_GROUPS * GROUP_LEN;

// --- atomic files ----------------------------------------------------------

/// Write `data` to `path` atomically with `mode`, in the same directory.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy()
        .to_string();

    let mut created: Option<(File, PathBuf)> = None;
    // `create_new` is `O_CREAT|O_EXCL`: never reuse somebody else's temp file.
    for _ in 0..8 {
        let candidate = parent.join(format!(".{name}.{}.tmp", auth::random_hex(8)));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(handle) => {
                created = Some((handle, candidate));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (mut file, tmp_path) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "cannot create a temporary file in the state directory",
        )
    })?;

    let result = (|| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp_path, path)?;
        // Persist the rename itself.
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| io::Error::new(io::ErrorKind::Other, err.to_string()))?;
    write_atomic(path, &bytes, 0o600)
}

// --- one-time codes --------------------------------------------------------

/// `groups` groups of five base32 characters, joined with `-`.
pub fn generate_code(groups: usize) -> String {
    let bytes = auth::random_bytes(groups * GROUP_LEN);
    let mut out = String::with_capacity(groups * (GROUP_LEN + 1));
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 && index % GROUP_LEN == 0 {
            out.push('-');
        }
        out.push(CODE_ALPHABET[(byte & 0x1f) as usize] as char);
    }
    out
}

pub fn generate_enroll_code() -> String {
    generate_code(ENROLL_GROUPS)
}

pub fn generate_recovery_code() -> String {
    generate_code(RECOVERY_GROUPS)
}

/// Uppercase, strip separators, validate the alphabet and length.
pub fn normalise_code(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '-' || ch == ' ' || ch == '_' || ch == '\t' {
            continue;
        }
        let upper = ch.to_ascii_uppercase();
        if !CODE_ALPHABET.contains(&(upper as u8)) {
            return None;
        }
        out.push(upper);
    }
    if out.len() == ENROLL_CODE_LEN || out.len() == RECOVERY_CODE_LEN {
        Some(out)
    } else {
        None
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EnrollRecord {
    pub hash: String,
    pub created: i64,
    pub expires: i64,
}

/// Store a new enrolment code, replacing any previous unused one.
pub fn write_enroll(state_dir: &Path, code: &str, now: i64) -> io::Result<()> {
    let record = EnrollRecord {
        hash: auth::sha256_hex(&normalise_code(code).unwrap_or_else(|| code.to_string())),
        created: now,
        expires: now + auth::ENROLL_TTL.as_secs() as i64,
    };
    write_json(&state_dir.join(ENROLL_FILE), &record)
}

/// Verify and consume the enrolment code. Single use: the file is removed on
/// success (and when it has expired).
pub fn consume_enroll(state_dir: &Path, code: &str, now: i64) -> io::Result<bool> {
    let path = state_dir.join(ENROLL_FILE);
    let Some(record) = read_json::<EnrollRecord>(&path)? else {
        return Ok(false);
    };
    if record.expires <= now {
        let _ = fs::remove_file(&path);
        return Ok(false);
    }
    let Some(normalised) = normalise_code(code) else {
        return Ok(false);
    };
    if !ct_eq(&record.hash, &auth::sha256_hex(&normalised)) {
        return Ok(false);
    }
    fs::remove_file(&path)?;
    Ok(true)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RecoveryRecord {
    pub hash: String,
    pub created: i64,
}

pub fn write_recovery(state_dir: &Path, code: &str, now: i64) -> io::Result<()> {
    let record = RecoveryRecord {
        hash: auth::sha256_hex(&normalise_code(code).unwrap_or_else(|| code.to_string())),
        created: now,
    };
    write_json(&state_dir.join(RECOVERY_FILE), &record)
}

/// Verify and consume the recovery code. Single use: the file is removed.
pub fn consume_recovery(state_dir: &Path, code: &str, _now: i64) -> io::Result<bool> {
    let path = state_dir.join(RECOVERY_FILE);
    let Some(record) = read_json::<RecoveryRecord>(&path)? else {
        return Ok(false);
    };
    let Some(normalised) = normalise_code(code) else {
        return Ok(false);
    };
    if !ct_eq(&record.hash, &auth::sha256_hex(&normalised)) {
        return Ok(false);
    }
    fs::remove_file(&path)?;
    Ok(true)
}

// --- credential store ------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credential {
    /// Server-side id (uuid); never the WebAuthn credential id.
    pub id: String,
    /// User-visible label, already sanitised.
    pub label: String,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds of the last successful assertion.
    pub last_used: Option<i64>,
    /// The serialised `webauthn-rs` passkey (contains the public key only).
    pub passkey: Passkey,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Store {
    pub version: u32,
    /// Fixed per installation; the WebAuthn user handle (hex of 16 random bytes).
    pub user_handle: String,
    pub credentials: Vec<Credential>,
}

impl Store {
    pub fn new() -> Self {
        Self {
            version: 1,
            user_handle: auth::hex(&auth::random_bytes(16)),
            credentials: Vec::new(),
        }
    }

    pub fn user_handle_bytes(&self) -> Result<Vec<u8>, String> {
        let bytes = auth::hex_decode(&self.user_handle)
            .ok_or_else(|| "user handle is not valid hex".to_string())?;
        if bytes.len() != 16 {
            return Err("user handle must be 16 bytes".to_string());
        }
        Ok(bytes)
    }

    pub fn passkeys(&self) -> Vec<Passkey> {
        self.credentials
            .iter()
            .map(|entry| entry.passkey.clone())
            .collect()
    }

    pub fn find_by_cred_id(&self, cred_id: &[u8]) -> Option<usize> {
        self.credentials
            .iter()
            .position(|entry| entry.passkey.cred_id().as_slice() == cred_id)
    }

    pub fn find_by_id(&self, id: &str) -> Option<usize> {
        self.credentials.iter().position(|entry| entry.id == id)
    }

    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        write_json(&state_dir.join(CREDENTIALS_FILE), self)
    }
}

/// Load the credential store, creating it (with a fresh user handle) if absent.
pub fn load_or_create_store(state_dir: &Path) -> io::Result<Store> {
    let path = state_dir.join(CREDENTIALS_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let store = Store::new();
            store.save(state_dir)?;
            Ok(store)
        }
        Err(err) => Err(err),
    }
}

// --- revocation epoch ------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct EpochRecord {
    pub epoch: u64,
}

/// Current revocation epoch (0 when no epoch file exists yet).
pub fn read_epoch(state_dir: &Path) -> u64 {
    read_json::<EpochRecord>(&state_dir.join(EPOCH_FILE))
        .ok()
        .flatten()
        .map(|record| record.epoch)
        .unwrap_or(0)
}

/// Increment the revocation epoch on disk and return the new value.
pub fn bump_epoch(state_dir: &Path) -> io::Result<u64> {
    let next = read_epoch(state_dir) + 1;
    write_json(&state_dir.join(EPOCH_FILE), &EpochRecord { epoch: next })?;
    Ok(next)
}

// --- audit log -------------------------------------------------------------

/// Append one line to `audit.log` (0600). Never pass codes, cookies or content.
///
/// Line format: `<ISO8601> event=<event> session=<prefix8|-> tmux=<id|->`.
pub fn audit(
    state_dir: &Path,
    event: &str,
    session_prefix: Option<&str>,
    tmux_session: Option<&str>,
) -> io::Result<()> {
    let path = state_dir.join(AUDIT_FILE);
    let line = format!(
        "{} event={} session={} tmux={}\n",
        auth::format_ts(auth::unix_secs(std::time::SystemTime::now())),
        event,
        session_prefix.unwrap_or("-"),
        tmux_session.unwrap_or("-"),
    );
    match OpenOptions::new().append(true).create_new(true).mode(0o600).open(&path) {
        Ok(mut file) => {
            file.write_all(line.as_bytes())?;
            file.sync_data()
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let mut file = OpenOptions::new().append(true).open(&path)?;
            file.write_all(line.as_bytes())?;
            file.sync_data()
        }
        Err(err) => Err(err),
    }
}

/// Strip control characters, collapse whitespace, cap at 40 characters.
pub fn sanitise_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let capped: String = cleaned.chars().take(40).collect();
    if capped.is_empty() {
        "Passkey".to_string()
    } else {
        capped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_state() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("music-app-state-{}", auth::random_hex(8)));
        let state = auth::ensure_state_dir(&dir).unwrap();
        (dir, state)
    }

    fn now() -> i64 {
        auth::unix_secs(std::time::SystemTime::now())
    }

    #[test]
    fn atomic_write_sets_mode_and_leaves_no_temp_files() {
        let (dir, state) = temp_state();
        let path = state.join("credentials.json");
        write_atomic(&path, b"{\"a\":1}", 0o600).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "file must be 0600");
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":1}");
        // Overwrite works and stays 0600.
        write_atomic(&path, b"{\"a\":2}", 0o600).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":2}");
        let leftovers: Vec<String> = fs::read_dir(&state)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn code_format_length_and_bits() {
        let code = generate_enroll_code();
        assert_eq!(code.len(), ENROLL_CODE_LEN + ENROLL_GROUPS - 1);
        assert_eq!(code.matches('-').count(), ENROLL_GROUPS - 1);
        assert_eq!(normalise_code(&code).unwrap().len(), ENROLL_CODE_LEN);
        let recovery = generate_recovery_code();
        assert_eq!(normalise_code(&recovery).unwrap().len(), RECOVERY_CODE_LEN);
        // 5 bits per character.
        assert!(ENROLL_CODE_LEN * 5 >= 100);
        assert!(RECOVERY_CODE_LEN * 5 >= 128);
        // Two draws differ.
        assert_ne!(generate_enroll_code(), generate_enroll_code());
        // The alphabet has no ambiguous 0/1/8/9.
        for ch in code.chars().filter(|c| *c != '-') {
            assert!(CODE_ALPHABET.contains(&(ch as u8)), "{ch} not in alphabet");
        }
    }

    #[test]
    fn code_normalisation() {
        let code = generate_recovery_code();
        let quiet = code.replace('-', " ").to_lowercase();
        assert_eq!(normalise_code(&quiet), normalise_code(&code));
        assert_eq!(normalise_code("nope!"), None);
        assert_eq!(normalise_code("AAAA"), None);
        assert_eq!(normalise_code(""), None);
        // 0/1/8/9 are not in the alphabet.
        assert_eq!(normalise_code("00000000000000000000"), None);
        assert_eq!(normalise_code("11111111111111111111"), None);
    }

    #[test]
    fn enroll_code_is_single_use_and_expires() {
        let (dir, state) = temp_state();
        let code = generate_enroll_code();
        write_enroll(&state, &code, now()).unwrap();
        assert!(consume_enroll(&state, &code, now()).unwrap());
        assert!(
            !consume_enroll(&state, &code, now()).unwrap(),
            "single use"
        );

        // A fresh code is valid until its TTL.
        let code = generate_enroll_code();
        let t0 = now();
        write_enroll(&state, &code, t0).unwrap();
        let expired = t0 + auth::ENROLL_TTL.as_secs() as i64 + 1;
        assert!(!consume_enroll(&state, &code, expired).unwrap());
        assert!(
            !state.join(ENROLL_FILE).exists(),
            "expired code should be dropped"
        );

        // Wrong code does not consume anything.
        let code = generate_enroll_code();
        write_enroll(&state, &code, now()).unwrap();
        assert!(!consume_enroll(&state, &generate_enroll_code(), now()).unwrap());
        assert!(consume_enroll(&state, &code, now()).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovery_code_is_single_use() {
        let (dir, state) = temp_state();
        let code = generate_recovery_code();
        write_recovery(&state, &code, now()).unwrap();
        assert!(!consume_recovery(&state, &generate_recovery_code(), now()).unwrap());
        assert!(consume_recovery(&state, &code, now()).unwrap());
        assert!(!consume_recovery(&state, &code, now()).unwrap());
        assert_eq!(
            fs::metadata(state.join(RECOVERY_FILE)).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_starts_empty_with_a_fixed_handle() {
        let (dir, state) = temp_state();
        let store = load_or_create_store(&state).unwrap();
        assert!(store.credentials.is_empty());
        assert_eq!(store.user_handle_bytes().unwrap().len(), 16);
        let mode = fs::metadata(state.join(CREDENTIALS_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = load_or_create_store(&state).unwrap();
        assert_eq!(store.user_handle, again.user_handle);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn epoch_increases_monotonically() {
        let (dir, state) = temp_state();
        assert_eq!(read_epoch(&state), 0);
        assert_eq!(bump_epoch(&state).unwrap(), 1);
        assert_eq!(bump_epoch(&state).unwrap(), 2);
        assert_eq!(read_epoch(&state), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audit_lines_carry_only_metadata() {
        let (dir, state) = temp_state();
        audit(&state, "ws_attach", Some("deadbeef"), Some("$3")).unwrap();
        audit(&state, "login_ok", Some("deadbeef"), None).unwrap();
        let text = fs::read_to_string(state.join(AUDIT_FILE)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("20"));
        assert!(lines[0].contains("event=ws_attach"));
        assert!(lines[0].contains("session=deadbeef"));
        assert!(lines[0].contains("tmux=$3"));
        assert!(lines[1].contains("tmux=-"));
        let mode = fs::metadata(state.join(AUDIT_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn labels_are_sanitised() {
        assert_eq!(sanitise_label("  iPhone  "), "iPhone");
        assert_eq!(sanitise_label("a\nb\tc"), "a b c");
        assert_eq!(sanitise_label(""), "Passkey");
        assert_eq!(sanitise_label("   "), "Passkey");
        assert_eq!(sanitise_label("\u{1b}[31mred"), "[31mred");
        assert_eq!(sanitise_label(&"x".repeat(100)).len(), 40);
    }
}
