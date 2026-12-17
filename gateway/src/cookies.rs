//! Read YouTube cookies from Firefox's cookie database or a Netscape
//! `cookies.txt` file without ever logging values.
//!
//! Firefox profiles are found under the native, Snap and Flatpak roots below;
//! the newest `cookies.sqlite` by mtime wins. The database (plus WAL/SHM) is
//! copied to a private temp directory, queried, and the copy is deleted.
//! Values never leave this module except as an HTTP Cookie header to YouTube
//! Music or as yt-dlp's `--cookies` file argument.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

const SEARCH_ROOTS: [&str; 3] = [
    "snap/firefox/common/.mozilla/firefox",
    ".mozilla/firefox",
    ".var/app/org.mozilla.firefox/.mozilla/firefox",
];

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Cookie {
    pub host: String,
    pub path: String,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Default, Clone)]
pub struct CookieJar {
    pub cookies: Vec<Cookie>,
}

impl CookieJar {
    pub fn header(&self) -> String {
        self.cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.value.as_str())
    }

    /// The value used for SAPISIDHASH (ytmusicapi uses `__Secure-3PAPISID`).
    pub fn auth_cookie(&self) -> Option<&str> {
        self.get("__Secure-3PAPISID")
            .or_else(|| self.get("SAPISID"))
    }
}

/// Newest `cookies.sqlite` under the known Firefox roots.
pub fn find_cookie_db(home: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in SEARCH_ROOTS {
        let base = home.join(root);
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path().join("cookies.sqlite");
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if best.as_ref().map(|(t, _)| modified > *t).unwrap_or(true) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

/// Hosts whose cookies are sent to `music.youtube.com`.
fn host_matches(host: &str) -> bool {
    host == ".youtube.com" || host == "youtube.com" || host == "music.youtube.com"
}

/// Load valid, unpartitioned YouTube cookies from the newest Firefox profile.
pub fn load_from_home(home: &Path) -> Result<CookieJar, String> {
    let db = find_cookie_db(home)
        .ok_or_else(|| "No Firefox cookies.sqlite found (is Firefox set up on this host?)".to_string())?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    load_from_db(&db, now)
}

/// Load YouTube cookies from a Netscape-format `cookies.txt` file (the format
/// exported by browser cookie extensions and accepted by yt-dlp).
pub fn load_from_file(path: &Path, now_secs: i64) -> Result<CookieJar, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read cookies file: {e}"))?;
    let mut chosen: HashMap<String, (u8, Cookie)> = HashMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        // Some exporters prefix HttpOnly cookies with `#HttpOnly_`.
        let line = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            rest
        } else if line.starts_with('#') {
            continue;
        } else {
            line
        };
        let fields: Vec<&str> = line.splitn(7, '\t').collect();
        if fields.len() != 7 {
            continue;
        }
        let host = fields[0].trim();
        let path = fields[2].trim();
        let expiry_raw = fields[4].trim();
        let name = fields[5].trim();
        let value = fields[6].trim_end_matches('\r');
        if host.is_empty() || name.is_empty() || !host_matches(host) {
            continue;
        }
        let expiry: i64 = expiry_raw.parse().unwrap_or(0);
        if expiry != 0 {
            let exp_secs = if expiry > 100_000_000_000 {
                expiry / 1000
            } else {
                expiry
            };
            if exp_secs < now_secs {
                continue;
            }
        }
        let priority = if path == "/" { 1 } else { 0 };
        let cookie = Cookie {
            host: host.to_string(),
            path: path.to_string(),
            name: name.to_string(),
            value: value.to_string(),
        };
        match chosen.get(name) {
            Some((existing_priority, _)) if *existing_priority >= priority => {}
            _ => {
                chosen.insert(name.to_string(), (priority, cookie));
            }
        }
    }
    let mut cookies: Vec<Cookie> = chosen.into_values().map(|(_, c)| c).collect();
    cookies.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(CookieJar { cookies })
}

pub fn load_from_db(db_path: &Path, now_secs: i64) -> Result<CookieJar, String> {
    let temp_dir = std::env::temp_dir().join(format!(
        "music-app-cookies-{}",
        crate::auth::random_hex(8)
    ));
    fs::create_dir_all(&temp_dir).map_err(|e| format!("cannot create temp dir: {e}"))?;
    let _ = fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700));
    let result = (|| -> Result<CookieJar, String> {
        let copy = temp_dir.join("cookies.sqlite");
        fs::copy(db_path, &copy).map_err(|e| format!("cannot copy cookies.sqlite: {e}"))?;
        for suffix in ["-wal", "-shm"] {
            let src = PathBuf::from(format!("{}{}", db_path.display(), suffix));
            if src.exists() {
                let dst = PathBuf::from(format!("{}{}", copy.display(), suffix));
                fs::copy(&src, &dst).map_err(|e| format!("cannot copy cookie sidecar: {e}"))?;
            }
        }
        let _ = fs::set_permissions(&copy, fs::Permissions::from_mode(0o600));
        let conn = Connection::open(&copy).map_err(|e| format!("cannot open cookie copy: {e}"))?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);
        let mut stmt = conn
            .prepare(
                "SELECT host, path, name, value, expiry, originAttributes
                 FROM moz_cookies
                 WHERE host LIKE '%youtube.com'",
            )
            .map_err(|e| format!("cannot read cookie table: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|e| format!("cannot query cookies: {e}"))?;

        // name -> best cookie (prefer path "/", then later rows)
        let mut chosen: HashMap<String, (u8, Cookie)> = HashMap::new();
        for row in rows {
            let (host, path, name, value, expiry, attrs) =
                row.map_err(|e| format!("cookie row error: {e}"))?;
            if !host_matches(&host) || name.is_empty() {
                continue;
            }
            let attrs = attrs.unwrap_or_default();
            if attrs.contains("partitionKey") || attrs.contains("userContextId=") {
                continue;
            }
            if expiry != 0 {
                // Firefox schema >= 16 stores milliseconds; also detect by magnitude.
                let exp_secs = if version >= 16 || expiry > 100_000_000_000 {
                    expiry / 1000
                } else {
                    expiry
                };
                if exp_secs < now_secs {
                    continue;
                }
            }
            let priority = if path == "/" { 1 } else { 0 };
            let cookie = Cookie {
                host,
                path,
                name: name.clone(),
                value,
            };
            match chosen.get(&name) {
                Some((existing_priority, _)) if *existing_priority >= priority => {}
                _ => {
                    chosen.insert(name, (priority, cookie));
                }
            }
        }
        let mut cookies: Vec<Cookie> = chosen.into_values().map(|(_, c)| c).collect();
        cookies.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(CookieJar { cookies })
    })();
    let _ = fs::remove_dir_all(&temp_dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_cookie_db(path: &Path, version: i64, rows: &[(&str, &str, &str, &str, i64, &str)]) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE moz_cookies (
                id INTEGER PRIMARY KEY,
                host TEXT, path TEXT, name TEXT, value TEXT,
                expiry INTEGER, isSecure INTEGER, originAttributes TEXT
            );",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        for (host, path, name, value, expiry, attrs) in rows {
            conn.execute(
                "INSERT INTO moz_cookies(host, path, name, value, expiry, isSecure, originAttributes)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                rusqlite::params![host, path, name, value, expiry, attrs],
            )
            .unwrap();
        }
    }

    #[test]
    fn filters_expired_partitioned_and_other_hosts() {
        let dir = std::env::temp_dir().join(format!(
            "music-app-cookies-test-{}",
            crate::auth::random_hex(6)
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cookies.sqlite");
        let now = 1_800_000_000i64;
        make_cookie_db(
            &db,
            17,
            &[
                (".youtube.com", "/", "SAPISID", "keep", now * 1000 + 1000, ""),
                (".youtube.com", "/", "OLD", "drop", now * 1000 - 1000, ""),
                (".youtube.com", "/", "PART", "drop", now * 1000 + 1000, "^partitionKey=(https,google.com)"),
                (".youtube.com", "/", "CONT", "drop", now * 1000 + 1000, "^userContextId=1"),
                ("www.youtube.com", "/", "WWW", "drop", now * 1000 + 1000, ""),
                (".google.com", "/", "GOOG", "drop", now * 1000 + 1000, ""),
                ("music.youtube.com", "/", "__Secure-3PAPISID", "pap", 0, ""),
            ],
        );
        let jar = load_from_db(&db, now).unwrap();
        let names: Vec<&str> = jar.cookies.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["SAPISID", "__Secure-3PAPISID"]);
        assert_eq!(jar.auth_cookie(), Some("pap"));
        assert!(jar.header().contains("SAPISID=keep"));
        // No temp copies left behind.
        let leftovers: Vec<_> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("music-app-cookies-")
                    && e.path() != dir
            })
            .collect();
        assert!(leftovers.is_empty(), "temp cookie copies left behind");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn netscape_cookies_file_filters_and_reads_httponly() {
        let dir = std::env::temp_dir().join(format!(
            "music-app-cookies-file-test-{}",
            crate::auth::random_hex(6)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cookies.txt");
        let now = 1_800_000_000i64;
        let far = now + 10_000;
        let past = now - 10;
        let content = format!(
            "# Netscape HTTP Cookie File\n\
             #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t{far}\t__Secure-3PAPISID\ttest-auth\n\
             .youtube.com\tTRUE\t/x\tTRUE\t{far}\t__Secure-3PAPISID\tignored-subpath\n\
             .youtube.com\tTRUE\t/\tTRUE\t{past}\tOLD\tignored-expired\n\
             www.youtube.com\tFALSE\t/\tTRUE\t{far}\tWWW\tignored-www\n\
             .example.com\tFALSE\t/\tTRUE\t{far}\tOTHER\tignored-other\n\
             .youtube.com\tTRUE\t/\tTRUE\t0\tSESSION\tvalid-session\n\
             broken line without tabs\n"
        );
        fs::write(&file, content).unwrap();
        let jar = load_from_file(&file, now).unwrap();
        let names: Vec<&str> = jar.cookies.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["SESSION", "__Secure-3PAPISID"]);
        assert_eq!(jar.auth_cookie(), Some("test-auth"));
        assert!(jar.header().contains("SESSION=valid-session"));
        assert!(!jar.header().contains("ignored"));
        // Missing file is a clean error, never a panic.
        assert!(load_from_file(&dir.join("missing.txt"), now).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prefers_root_path_and_newest_profile() {
        let dir = std::env::temp_dir().join(format!(
            "music-app-cookies-home-{}",
            crate::auth::random_hex(6)
        ));
        let snap = dir.join("snap/firefox/common/.mozilla/firefox/abc.default-release");
        let native = dir.join(".mozilla/firefox/old.default");
        fs::create_dir_all(&snap).unwrap();
        fs::create_dir_all(&native).unwrap();
        let now = 1_800_000_000i64;
        make_cookie_db(
            &snap.join("cookies.sqlite"),
            17,
            &[
                (".youtube.com", "/", "SAPISID", "rootval", now * 1000 + 1000, ""),
                (".youtube.com", "/x", "SAPISID", "subval", now * 1000 + 1000, ""),
            ],
        );
        make_cookie_db(&native.join("cookies.sqlite"), 17, &[]);
        // Make snap DB newer.
        let t = SystemTime::now() + std::time::Duration::from_secs(5);
        let f = fs::File::options()
            .write(true)
            .open(snap.join("cookies.sqlite"))
            .unwrap();
        f.set_modified(t).unwrap();
        let found = find_cookie_db(&dir).unwrap();
        assert_eq!(found, snap.join("cookies.sqlite"));
        let jar = load_from_db(&found, now).unwrap();
        assert_eq!(jar.get("SAPISID"), Some("rootval"));
        fs::remove_dir_all(dir).unwrap();
    }
}
