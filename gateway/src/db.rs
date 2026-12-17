//! SQLite cache and local state (WAL, single connection behind a mutex).
//!
//! Tables: kv (home feed), search_cache, hidden (local blocklist),
//! audio_cache, covers, history. All rows are per-installation; no account
//! tokens or cookies are stored here.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HiddenRow {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub reason: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioRow {
    pub video_id: String,
    pub filename: String,
    pub size_bytes: i64,
    pub title: String,
    pub artist: String,
    pub added_at: i64,
    pub last_played_at: i64,
}

#[derive(Debug, Clone)]
pub struct CacheStats {
    pub audio_count: i64,
    pub audio_bytes: i64,
    pub cover_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistSummary {
    pub id: i64,
    pub name: String,
    pub track_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub video_id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: Option<String>,
    pub feedback_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistDetail {
    pub id: i64,
    pub name: String,
    pub items: Vec<PlaylistItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddItemResult {
    Added,
    AlreadyPresent,
    NoPlaylist,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS kv (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS search_cache (
                query TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tracks (
                video_id TEXT PRIMARY KEY,
                title TEXT,
                artist TEXT,
                duration TEXT,
                thumbnail TEXT,
                updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS hidden (
                video_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                artist TEXT NOT NULL,
                reason TEXT NOT NULL,
                created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS audio_cache (
                video_id TEXT PRIMARY KEY,
                filename TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                title TEXT NOT NULL,
                artist TEXT NOT NULL,
                added_at INTEGER NOT NULL,
                last_played_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS covers (
                url_hash TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                content_type TEXT NOT NULL,
                fetched_at INTEGER NOT NULL,
                size_bytes INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                video_id TEXT NOT NULL,
                title TEXT NOT NULL,
                artist TEXT NOT NULL,
                played_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS history_played ON history(played_at DESC);
             CREATE TABLE IF NOT EXISTS playlists (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE COLLATE NOCASE,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS playlist_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL,
                title TEXT NOT NULL,
                subtitle TEXT NOT NULL,
                thumbnail TEXT,
                feedback_token TEXT,
                position INTEGER NOT NULL,
                added_at INTEGER NOT NULL,
                UNIQUE(playlist_id, video_id)
             );
             CREATE INDEX IF NOT EXISTS playlist_items_order
               ON playlist_items(playlist_id, position, id);",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        match self.conn.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn kv_get(&self, key: &str) -> Result<Option<(String, i64)>, rusqlite::Error> {
        let conn = self.lock();
        conn.query_row(
            "SELECT value, updated_at FROM kv WHERE key = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    }

    pub fn kv_set(&self, key: &str, value: &str, now: i64) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, value, now],
        )?;
        Ok(())
    }

    pub fn search_get(&self, query: &str) -> Result<Option<(String, i64)>, rusqlite::Error> {
        let conn = self.lock();
        conn.query_row(
            "SELECT value, updated_at FROM search_cache WHERE query = ?1",
            params![query],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    }

    pub fn search_set(&self, query: &str, value: &str, now: i64) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO search_cache(query, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(query) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![query, value, now],
        )?;
        Ok(())
    }

    pub fn hidden_ids(&self) -> Result<HashSet<String>, rusqlite::Error> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT video_id FROM hidden")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn add_hidden(&self, row: &HiddenRow) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hidden(video_id, title, artist, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(video_id) DO UPDATE SET
               title = excluded.title, artist = excluded.artist,
               reason = excluded.reason, created_at = excluded.created_at",
            params![
                row.video_id,
                row.title,
                row.artist,
                row.reason,
                row.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_hidden(&self) -> Result<Vec<HiddenRow>, rusqlite::Error> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT video_id, title, artist, reason, created_at FROM hidden
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(HiddenRow {
                video_id: row.get(0)?,
                title: row.get(1)?,
                artist: row.get(2)?,
                reason: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    pub fn remove_hidden(&self, video_id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.lock();
        Ok(conn.execute("DELETE FROM hidden WHERE video_id = ?1", params![video_id])? > 0)
    }

    pub fn cache_audio(&self, row: &AudioRow) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO audio_cache(video_id, filename, size_bytes, title, artist, added_at, last_played_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(video_id) DO UPDATE SET
               filename = excluded.filename, size_bytes = excluded.size_bytes,
               title = excluded.title, artist = excluded.artist,
               added_at = excluded.added_at",
            params![
                row.video_id,
                row.filename,
                row.size_bytes,
                row.title,
                row.artist,
                row.added_at,
                row.last_played_at
            ],
        )?;
        conn.execute(
            "INSERT INTO tracks(video_id, title, artist, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(video_id) DO UPDATE SET
               title = excluded.title, artist = excluded.artist, updated_at = excluded.updated_at",
            params![row.video_id, row.title, row.artist, row.added_at],
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_audio(&self, video_id: &str) -> Result<Option<AudioRow>, rusqlite::Error> {
        let conn = self.lock();
        conn.query_row(
            "SELECT video_id, filename, size_bytes, title, artist, added_at, last_played_at
             FROM audio_cache WHERE video_id = ?1",
            params![video_id],
            |row| {
                Ok(AudioRow {
                    video_id: row.get(0)?,
                    filename: row.get(1)?,
                    size_bytes: row.get(2)?,
                    title: row.get(3)?,
                    artist: row.get(4)?,
                    added_at: row.get(5)?,
                    last_played_at: row.get(6)?,
                })
            },
        )
        .optional()
    }

    pub fn touch_played(&self, video_id: &str, now: i64) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE audio_cache SET last_played_at = ?2 WHERE video_id = ?1",
            params![video_id, now],
        )?;
        if changed > 0 {
            if let Some((title, artist)) = conn
                .query_row(
                    "SELECT title, artist FROM audio_cache WHERE video_id = ?1",
                    params![video_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
            {
                conn.execute(
                    "INSERT INTO history(video_id, title, artist, played_at) VALUES (?1, ?2, ?3, ?4)",
                    params![video_id, title, artist, now],
                )?;
            }
        }
        Ok(())
    }

    pub fn audio_stats(&self) -> Result<CacheStats, rusqlite::Error> {
        let conn = self.lock();
        let (audio_count, audio_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM audio_cache",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let cover_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM covers", [], |row| row.get(0))?;
        Ok(CacheStats {
            audio_count,
            audio_bytes,
            cover_count,
        })
    }

    /// Rows ordered least-recently-played first, for LRU eviction.
    pub fn audio_for_eviction(&self) -> Result<Vec<AudioRow>, rusqlite::Error> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT video_id, filename, size_bytes, title, artist, added_at, last_played_at
             FROM audio_cache ORDER BY last_played_at ASC, added_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(AudioRow {
                video_id: row.get(0)?,
                filename: row.get(1)?,
                size_bytes: row.get(2)?,
                title: row.get(3)?,
                artist: row.get(4)?,
                added_at: row.get(5)?,
                last_played_at: row.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn delete_audio(&self, video_id: &str) -> Result<bool, rusqlite::Error> {
        let conn = self.lock();
        Ok(conn.execute(
            "DELETE FROM audio_cache WHERE video_id = ?1",
            params![video_id],
        )? > 0)
    }

    pub fn clear_audio(&self) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute("DELETE FROM audio_cache", [])?;
        Ok(())
    }

    // --- playlists ---------------------------------------------------------

    pub fn list_playlists(&self) -> Result<Vec<PlaylistSummary>, rusqlite::Error> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT p.id, p.name, COUNT(i.id), p.created_at, p.updated_at
             FROM playlists p
             LEFT JOIN playlist_items i ON i.playlist_id = p.id
             GROUP BY p.id
             ORDER BY p.updated_at DESC, p.id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PlaylistSummary {
                id: row.get(0)?,
                name: row.get(1)?,
                track_count: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Create a playlist. Returns `Ok(None)` when the name already exists
    /// (case-insensitive).
    pub fn create_playlist(
        &self,
        name: &str,
        now: i64,
    ) -> Result<Option<i64>, rusqlite::Error> {
        let conn = self.lock();
        let exists: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlists WHERE name = ?1 COLLATE NOCASE",
                params![name],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(None);
        }
        conn.execute(
            "INSERT INTO playlists(name, created_at, updated_at) VALUES (?1, ?2, ?3)",
            params![name, now, now],
        )?;
        Ok(Some(conn.last_insert_rowid()))
    }

    pub fn get_playlist(&self, id: i64) -> Result<Option<PlaylistDetail>, rusqlite::Error> {
        let conn = self.lock();
        let name: Option<String> = conn
            .query_row(
                "SELECT name FROM playlists WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(name) = name else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(
            "SELECT video_id, title, subtitle, thumbnail, feedback_token
             FROM playlist_items
             WHERE playlist_id = ?1
             ORDER BY position ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![id], |row| {
            Ok(PlaylistItem {
                video_id: row.get(0)?,
                title: row.get(1)?,
                subtitle: row.get(2)?,
                thumbnail: row.get(3)?,
                feedback_token: row.get(4)?,
            })
        })?;
        let items = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(Some(PlaylistDetail { id, name, items }))
    }

    pub fn add_playlist_item(
        &self,
        playlist_id: i64,
        item: &PlaylistItem,
        now: i64,
    ) -> Result<AddItemResult, rusqlite::Error> {
        let conn = self.lock();
        let playlist_exists: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlists WHERE id = ?1",
                params![playlist_id],
                |row| row.get(0),
            )
            .optional()?;
        if playlist_exists.is_none() {
            return Ok(AddItemResult::NoPlaylist);
        }
        let already: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlist_items WHERE playlist_id = ?1 AND video_id = ?2",
                params![playlist_id, item.video_id],
                |row| row.get(0),
            )
            .optional()?;
        if already.is_some() {
            return Ok(AddItemResult::AlreadyPresent);
        }
        let position: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(position), 0) + 1 FROM playlist_items WHERE playlist_id = ?1",
                params![playlist_id],
                |row| row.get(0),
            )
            .unwrap_or(1);
        conn.execute(
            "INSERT INTO playlist_items(
                playlist_id, video_id, title, subtitle, thumbnail, feedback_token, position, added_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                playlist_id,
                item.video_id,
                item.title,
                item.subtitle,
                item.thumbnail,
                item.feedback_token,
                position,
                now
            ],
        )?;
        conn.execute(
            "UPDATE playlists SET updated_at = ?2 WHERE id = ?1",
            params![playlist_id, now],
        )?;
        Ok(AddItemResult::Added)
    }

    pub fn remove_playlist_item(
        &self,
        playlist_id: i64,
        video_id: &str,
        now: i64,
    ) -> Result<bool, rusqlite::Error> {
        let conn = self.lock();
        let removed = conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1 AND video_id = ?2",
            params![playlist_id, video_id],
        )?;
        if removed > 0 {
            conn.execute(
                "UPDATE playlists SET updated_at = ?2 WHERE id = ?1",
                params![playlist_id, now],
            )?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn delete_playlist(&self, id: i64) -> Result<bool, rusqlite::Error> {
        let conn = self.lock();
        let exists: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlists WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(false);
        }
        conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1",
            params![id],
        )?;
        conn.execute("DELETE FROM playlists WHERE id = ?1", params![id])?;
        Ok(true)
    }

    pub fn cover_get(
        &self,
        url_hash: &str,
    ) -> Result<Option<(String, String, i64)>, rusqlite::Error> {
        let conn = self.lock();
        conn.query_row(
            "SELECT url, content_type, fetched_at FROM covers WHERE url_hash = ?1",
            params![url_hash],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
    }

    pub fn cover_set(
        &self,
        url_hash: &str,
        url: &str,
        content_type: &str,
        fetched_at: i64,
        size_bytes: i64,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO covers(url_hash, url, content_type, fetched_at, size_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(url_hash) DO UPDATE SET
               url = excluded.url, content_type = excluded.content_type,
               fetched_at = excluded.fetched_at, size_bytes = excluded.size_bytes",
            params![url_hash, url, content_type, fetched_at, size_bytes],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (std::path::PathBuf, Db) {
        let dir = std::env::temp_dir().join(format!(
            "music-app-db-{}",
            crate::auth::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("music.db")).unwrap();
        (dir, db)
    }

    #[test]
    fn hidden_roundtrip() {
        let (dir, db) = temp_db();
        assert!(db.hidden_ids().unwrap().is_empty());
        let row = HiddenRow {
            video_id: "dQw4w9WgXcQ".into(),
            title: "T".into(),
            artist: "A".into(),
            reason: "dislike".into(),
            created_at: 10,
        };
        db.add_hidden(&row).unwrap();
        assert!(db.hidden_ids().unwrap().contains("dQw4w9WgXcQ"));
        assert_eq!(db.list_hidden().unwrap().len(), 1);
        assert!(db.remove_hidden("dQw4w9WgXcQ").unwrap());
        assert!(!db.remove_hidden("dQw4w9WgXcQ").unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn kv_and_search_cache() {
        let (dir, db) = temp_db();
        assert!(db.kv_get("home").unwrap().is_none());
        db.kv_set("home", "{}", 5).unwrap();
        assert_eq!(db.kv_get("home").unwrap(), Some(("{}".into(), 5)));
        db.search_set("fairuz", "[]", 7).unwrap();
        assert_eq!(db.search_get("fairuz").unwrap(), Some(("[]".into(), 7)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audio_cache_and_lru_order() {
        let (dir, db) = temp_db();
        let a = AudioRow {
            video_id: "aaaaaaaaaaa".into(),
            filename: "audio/aaaaaaaaaaa.m4a".into(),
            size_bytes: 100,
            title: "A".into(),
            artist: "X".into(),
            added_at: 1,
            last_played_at: 10,
        };
        let b = AudioRow {
            video_id: "bbbbbbbbbbb".into(),
            filename: "audio/bbbbbbbbbbb.m4a".into(),
            size_bytes: 200,
            title: "B".into(),
            artist: "Y".into(),
            added_at: 2,
            last_played_at: 5,
        };
        db.cache_audio(&a).unwrap();
        db.cache_audio(&b).unwrap();
        let stats = db.audio_stats().unwrap();
        assert_eq!((stats.audio_count, stats.audio_bytes), (2, 300));
        assert_eq!(db.audio_for_eviction().unwrap()[0].video_id, b.video_id);
        db.touch_played(&a.video_id, 20).unwrap();
        assert_eq!(db.audio_for_eviction().unwrap()[1].video_id, a.video_id);
        assert_eq!(db.get_audio(&a.video_id).unwrap().unwrap().last_played_at, 20);
        db.delete_audio(&a.video_id).unwrap();
        assert_eq!(db.audio_stats().unwrap().audio_count, 1);
        db.clear_audio().unwrap();
        assert_eq!(db.audio_stats().unwrap().audio_count, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cover_cache_roundtrip() {
        let (dir, db) = temp_db();
        assert!(db.cover_get("h").unwrap().is_none());
        db.cover_set("h", "https://lh3.googleusercontent.com/x", "image/webp", 9, 12)
            .unwrap();
        assert_eq!(
            db.cover_get("h").unwrap(),
            Some(("https://lh3.googleusercontent.com/x".into(), "image/webp".into(), 9))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn playlists_crud_and_ordering() {
        let (dir, db) = temp_db();
        let id = db.create_playlist("Favorites", 10).unwrap().unwrap();
        assert!(db.create_playlist("favorites", 11).unwrap().is_none());
        assert_eq!(db.list_playlists().unwrap()[0].track_count, 0);
        let item = |vid: &str, title: &str| PlaylistItem {
            video_id: vid.into(),
            title: title.into(),
            subtitle: "Artist".into(),
            thumbnail: None,
            feedback_token: None,
        };
        assert_eq!(
            db.add_playlist_item(id, &item("AAAAAAAAAAA", "Alpha"), 12).unwrap(),
            AddItemResult::Added
        );
        assert_eq!(
            db.add_playlist_item(id, &item("AAAAAAAAAAA", "Alpha"), 13).unwrap(),
            AddItemResult::AlreadyPresent
        );
        assert_eq!(
            db.add_playlist_item(id, &item("BBBBBBBBBBB", "Beta"), 14).unwrap(),
            AddItemResult::Added
        );
        assert_eq!(
            db.add_playlist_item(999, &item("CCCCCCCCCCC", "Gamma"), 15).unwrap(),
            AddItemResult::NoPlaylist
        );
        let detail = db.get_playlist(id).unwrap().unwrap();
        assert_eq!(detail.name, "Favorites");
        assert_eq!(detail.items.len(), 2);
        assert_eq!(detail.items[0].video_id, "AAAAAAAAAAA");
        assert_eq!(detail.items[1].video_id, "BBBBBBBBBBB");
        assert_eq!(db.list_playlists().unwrap()[0].track_count, 2);
        assert!(db.remove_playlist_item(id, "AAAAAAAAAAA", 16).unwrap());
        assert!(!db.remove_playlist_item(id, "AAAAAAAAAAA", 17).unwrap());
        assert_eq!(db.get_playlist(id).unwrap().unwrap().items.len(), 1);
        assert!(db.delete_playlist(id).unwrap());
        assert!(db.get_playlist(id).unwrap().is_none());
        assert!(!db.delete_playlist(id).unwrap());
        assert!(db.add_playlist_item(id, &item("CCCCCCCCCCC", "Gamma"), 18)
            .unwrap()
            == AddItemResult::NoPlaylist);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
