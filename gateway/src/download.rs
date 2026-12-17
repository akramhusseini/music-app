//! Audio download manager: yt-dlp (with Firefox cookies and the pinned Deno
//! runtime for EJS) -> optional ffmpeg transcode -> atomic M4A publish.
//!
//! Two downloads run at once. Every argument is passed as an argv element; no
//! shell is involved. Only exit status, video id and short sanitised error
//! summaries are logged.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::db::{AudioRow, Db};
use crate::ytmusic::validate_video_id;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_CONCURRENT_DOWNLOADS: usize = 2;

#[derive(Clone)]
pub struct DownloadConfig {
    pub data_dir: PathBuf,
    pub yt_dlp: String,
    pub ffmpeg: String,
    pub deno: String,
    pub cookies_file: Option<PathBuf>,
    pub cache_max_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackStatus {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

impl TrackStatus {
    fn new(status: &str) -> Self {
        Self {
            status: status.to_string(),
            error: None,
            size_bytes: None,
        }
    }
}

struct Inner {
    db: Db,
    cfg: DownloadConfig,
    semaphore: Arc<Semaphore>,
    states: Mutex<HashMap<String, TrackStatus>>,
}

#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<Inner>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sanitise_error(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let last: String = collapsed.chars().rev().take(300).collect::<String>().chars().rev().collect();
    if last.is_empty() {
        "download failed".to_string()
    } else {
        last
    }
}

impl DownloadManager {
    pub fn new(db: Db, cfg: DownloadConfig) -> Self {
        let states = Mutex::new(HashMap::new());
        Self {
            inner: Arc::new(Inner {
                db,
                cfg,
                semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
                states,
            }),
        }
    }

    fn audio_dir(&self) -> PathBuf {
        self.inner.cfg.data_dir.join("audio")
    }

    fn tmp_root(&self) -> PathBuf {
        self.inner.cfg.data_dir.join("tmp")
    }

    fn cache_dir(&self) -> PathBuf {
        self.inner.cfg.data_dir.join("yt-dlp-cache")
    }

    pub fn audio_path(&self, video_id: &str) -> PathBuf {
        self.audio_dir().join(format!("{video_id}.m4a"))
    }

    pub fn audio_file(&self, video_id: &str) -> Option<PathBuf> {
        if validate_video_id(video_id).is_err() {
            return None;
        }
        let path = self.audio_path(video_id);
        if path.is_file() {
            Some(path)
        } else {
            None
        }
    }

    fn lock_states(&self) -> std::sync::MutexGuard<'_, HashMap<String, TrackStatus>> {
        match self.inner.states.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn set_state(&self, video_id: &str, status: TrackStatus) {
        self.lock_states()
            .insert(video_id.to_string(), status);
    }

    pub fn status(&self, video_id: &str) -> TrackStatus {
        if validate_video_id(video_id).is_err() {
            return TrackStatus {
                status: "error".into(),
                error: Some("invalid video id".into()),
                size_bytes: None,
            };
        }
        if let Some(state) = self.lock_states().get(video_id).cloned() {
            if state.status == "ready" && !self.audio_path(video_id).is_file() {
                // File was cleared or evicted behind our back.
            } else {
                return state;
            }
        }
        if let Some(path) = self.audio_file(video_id) {
            let size = fs::metadata(&path).ok().map(|m| m.len());
            return TrackStatus {
                status: "ready".into(),
                error: None,
                size_bytes: size,
            };
        }
        TrackStatus::new("absent")
    }

    /// Start a download if needed and return the current state.
    pub fn prepare(&self, video_id: &str, title: &str, artist: &str) -> TrackStatus {
        if validate_video_id(video_id).is_err() {
            return TrackStatus {
                status: "error".into(),
                error: Some("invalid video id".into()),
                size_bytes: None,
            };
        }
        let current = self.status(video_id);
        if matches!(
            current.status.as_str(),
            "queued" | "downloading" | "transcoding" | "ready"
        ) {
            return current;
        }
        self.set_state(video_id, TrackStatus::new("queued"));
        let mgr = self.clone();
        let id = video_id.to_string();
        let title = if title.trim().is_empty() {
            video_id.to_string()
        } else {
            title.trim().chars().take(300).collect()
        };
        let artist = artist.trim().chars().take(300).collect::<String>();
        tokio::spawn(async move {
            mgr.download_task(id, title, artist).await;
        });
        TrackStatus::new("queued")
    }

    async fn download_task(&self, video_id: String, title: String, artist: String) {
        let Ok(_permit) = self.inner.semaphore.clone().acquire_owned().await else {
            return;
        };
        let result = self.download_inner(&video_id).await;
        match result {
            Ok((path, size)) => {
                let now = now_secs();
                let row = AudioRow {
                    video_id: video_id.clone(),
                    filename: format!("audio/{video_id}.m4a"),
                    size_bytes: size as i64,
                    title,
                    artist,
                    added_at: now,
                    last_played_at: now,
                };
                if let Err(err) = self.inner.db.cache_audio(&row) {
                    tracing::warn!(video_id = %video_id, error = %err, "cannot record cached audio");
                    let _ = fs::remove_file(&path);
                    self.set_state(
                        &video_id,
                        TrackStatus {
                            status: "error".into(),
                            error: Some("cannot record cached audio".into()),
                            size_bytes: None,
                        },
                    );
                    return;
                }
                self.evict_if_needed(&video_id);
                self.set_state(
                    &video_id,
                    TrackStatus {
                        status: "ready".into(),
                        error: None,
                        size_bytes: Some(size),
                    },
                );
                tracing::info!(video_id = %video_id, size_bytes = size, "audio cached");
            }
            Err(message) => {
                tracing::warn!(video_id = %video_id, error = %message, "audio download failed");
                self.set_state(
                    &video_id,
                    TrackStatus {
                        status: "error".into(),
                        error: Some(message),
                        size_bytes: None,
                    },
                );
            }
        }
    }

    async fn download_inner(&self, video_id: &str) -> Result<(PathBuf, u64), String> {
        self.set_state(video_id, TrackStatus::new("downloading"));
        let tmp_dir = self
            .tmp_root()
            .join(format!("dl-{video_id}-{}", crate::auth::random_hex(6)));
        tokio::fs::create_dir_all(&tmp_dir)
            .await
            .map_err(|e| format!("cannot create temp dir: {e}"))?;
        let result = self.download_into(video_id, &tmp_dir).await;
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
        result
    }

    async fn download_into(
        &self,
        video_id: &str,
        tmp_dir: &Path,
    ) -> Result<(PathBuf, u64), String> {
        let out_template = tmp_dir.join("track.%(ext)s");
        let out_template_str = out_template.to_string_lossy().into_owned();
        let watch_url = format!("https://music.youtube.com/watch?v={video_id}");
        let deno_runtime = format!("deno:{}", self.inner.cfg.deno);
        let cache_dir = self.cache_dir();
        let cache_dir_str = cache_dir.to_string_lossy().into_owned();
        let _ = tokio::fs::create_dir_all(&cache_dir).await;

        let mut args: Vec<String> = vec![
            "--ignore-config",
            "--no-playlist",
            "--no-progress",
            "--newline",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if let Some(file) = &self.inner.cfg.cookies_file {
            args.push("--cookies".to_string());
            args.push(file.to_string_lossy().into_owned());
        } else {
            args.push("--cookies-from-browser".to_string());
            args.push("firefox".to_string());
        }
        args.extend(
            [
                "--js-runtimes",
                &deno_runtime,
                "--remote-components",
                "ejs:github",
                "--cache-dir",
                &cache_dir_str,
                "-f",
                "bestaudio[ext=m4a]/bestaudio",
                "-o",
                &out_template_str,
                &watch_url,
            ]
            .into_iter()
            .map(String::from),
        );

        let mut cmd = Command::new(&self.inner.cfg.yt_dlp);
        cmd.args(&args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Some(parent) = cache_dir.parent() {
            cmd.env("XDG_CACHE_HOME", parent.join("cache"));
            cmd.env("DENO_DIR", parent.join("deno-cache"));
        }

        let output = match tokio::time::timeout(DOWNLOAD_TIMEOUT, cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                return Err(sanitise_error(&format!("cannot run yt-dlp: {err}")));
            }
            Err(_) => return Err("download timed out".to_string()),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let combined = format!("{stderr} {stdout}");
            return Err(sanitise_error(&combined));
        }

        // Find the produced media file (`track.*`, ignoring `.part` leftovers).
        let mut media: Option<PathBuf> = None;
        let mut media_size = 0u64;
        if let Ok(mut entries) = tokio::fs::read_dir(tmp_dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !name.starts_with("track.") || name.ends_with(".part") {
                    continue;
                }
                if let Ok(meta) = entry.metadata().await {
                    if meta.is_file() && meta.len() >= media_size {
                        media_size = meta.len();
                        media = Some(path);
                    }
                }
            }
        }
        let Some(source) = media else {
            return Err("yt-dlp finished but produced no audio file".to_string());
        };
        if media_size == 0 {
            return Err("downloaded audio file is empty".to_string());
        }

        let final_tmp = tmp_dir.join("final.m4a");
        let source_ext = source
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if source_ext == "m4a" {
            tokio::fs::rename(&source, &final_tmp)
                .await
                .map_err(|e| format!("cannot stage audio: {e}"))?;
        } else {
            self.set_state(video_id, TrackStatus::new("transcoding"));
            let mut ffmpeg = Command::new(&self.inner.cfg.ffmpeg);
            ffmpeg
                .args(["-y", "-loglevel", "error", "-i"])
                .arg(&source)
                .args([
                    "-vn",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "160k",
                    "-movflags",
                    "+faststart",
                ])
                .arg(&final_tmp)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let out = match tokio::time::timeout(TRANSCODE_TIMEOUT, ffmpeg.output()).await {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => return Err(sanitise_error(&format!("cannot run ffmpeg: {err}"))),
                Err(_) => return Err("transcode timed out".to_string()),
            };
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(sanitise_error(&format!("ffmpeg failed: {stderr}")));
            }
        }

        let size = tokio::fs::metadata(&final_tmp)
            .await
            .map_err(|e| format!("cannot read staged audio: {e}"))?
            .len();
        if size == 0 {
            return Err("transcoded audio file is empty".to_string());
        }
        let audio_dir = self.audio_dir();
        tokio::fs::create_dir_all(&audio_dir)
            .await
            .map_err(|e| format!("cannot create audio dir: {e}"))?;
        let final_path = audio_dir.join(format!("{video_id}.m4a"));
        tokio::fs::rename(&final_tmp, &final_path)
            .await
            .map_err(|e| format!("cannot publish audio: {e}"))?;
        Ok((final_path, size))
    }

    fn evict_if_needed(&self, keep: &str) {
        let cap = self.inner.cfg.cache_max_bytes;
        let Ok(rows) = self.inner.db.audio_for_eviction() else {
            return;
        };
        let mut total: u64 = rows.iter().map(|r| r.size_bytes.max(0) as u64).sum();
        if total <= cap {
            return;
        }
        let active_count = rows.len();
        let mut removed = 0;
        for row in rows {
            if total <= cap || active_count - removed <= 1 {
                break;
            }
            if row.video_id == keep {
                continue;
            }
            let path = self.audio_path(&row.video_id);
            let _ = fs::remove_file(&path);
            if self.inner.db.delete_audio(&row.video_id).is_ok() {
                total = total.saturating_sub(row.size_bytes.max(0) as u64);
                removed += 1;
                let mut states = self.lock_states();
                if states
                    .get(&row.video_id)
                    .map(|s| s.status == "ready")
                    .unwrap_or(false)
                {
                    states.remove(&row.video_id);
                }
            }
        }
        if removed > 0 {
            tracing::info!(removed, "evicted cached audio over cap");
        }
    }

    /// Remove every cached audio file and clear the audio index. In-flight
    /// downloads finish into an empty cache. Returns bytes removed.
    pub fn clear_audio(&self) -> Result<u64, String> {
        let dir = self.audio_dir();
        let mut removed_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    if let Ok(meta) = entry.metadata() {
                        removed_bytes += meta.len();
                    }
                    let _ = fs::remove_file(path);
                }
            }
        }
        self.inner
            .db
            .clear_audio()
            .map_err(|e| format!("cannot clear cache index: {e}"))?;
        let mut states = self.lock_states();
        states.retain(|_, s| {
            matches!(s.status.as_str(), "queued" | "downloading" | "transcoding")
        });
        Ok(removed_bytes)
    }
}
