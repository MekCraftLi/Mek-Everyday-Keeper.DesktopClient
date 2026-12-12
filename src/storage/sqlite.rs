use crate::core::model::{Asset, CapturedFrame, Entity, MetricSample, Session, WindowEvent};
use chrono::{TimeZone, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageFormat, RgbaImage};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct OutboxItem {
    pub id: i64,
    pub entity_type: String,
    pub entity_id: String,
    pub retry_count: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LocalCounts {
    pub window_events: i64,
    pub assets: i64,
    pub metric_samples: i64,
    pub sessions: i64,
    pub pending_outbox: i64,
    pub failed_outbox: i64,
}

pub struct LocalStore {
    conn: Mutex<Connection>,
    assets_dir: PathBuf,
}

impl LocalStore {
    pub fn open<P: AsRef<Path>, Q: AsRef<Path>>(db_path: P, assets_dir: Q) -> Result<Self, String> {
        if let Some(parent) = db_path.as_ref().parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create db dir: {}", e))?;
        }
        fs::create_dir_all(assets_dir.as_ref()).map_err(|e| format!("create assets dir: {}", e))?;

        let conn = Connection::open(db_path.as_ref()).map_err(|e| format!("open sqlite: {}", e))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;
            ",
        )
        .map_err(|e| format!("sqlite pragmas: {}", e))?;

        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS window_events (
                id           TEXT PRIMARY KEY,
                device_id    TEXT NOT NULL,
                start_at     INTEGER NOT NULL,
                end_at       INTEGER NOT NULL,
                duration_ms  INTEGER NOT NULL,
                process_name TEXT NOT NULL,
                exe_path     TEXT,
                window_title TEXT,
                domain       TEXT,
                url          TEXT,
                document     TEXT,
                is_idle      INTEGER NOT NULL DEFAULT 0,
                in_meeting   INTEGER NOT NULL DEFAULT 0,
                activity_pct INTEGER,
                auto_tags    TEXT,
                metadata     TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_local_we_time ON window_events(start_at, end_at);

            CREATE TABLE IF NOT EXISTS assets (
                id              TEXT PRIMARY KEY,
                kind            TEXT NOT NULL,
                device_id       TEXT NOT NULL,
                sha256          TEXT NOT NULL,
                mime_type       TEXT NOT NULL,
                size_bytes      INTEGER NOT NULL,
                width           INTEGER,
                height          INTEGER,
                duration_ms     INTEGER,
                file_path       TEXT NOT NULL,
                phash           TEXT,
                window_event_id TEXT,
                captured_at     INTEGER NOT NULL,
                metadata        TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_local_assets_sha ON assets(sha256);

            CREATE TABLE IF NOT EXISTS metric_samples (
                device_id TEXT    NOT NULL,
                metric    TEXT    NOT NULL,
                ts        INTEGER NOT NULL,
                value     REAL    NOT NULL,
                labels    TEXT,
                PRIMARY KEY (device_id, metric, ts)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS sessions (
                id       TEXT PRIMARY KEY,
                project  TEXT,
                title    TEXT NOT NULL,
                tags     TEXT,
                start_at INTEGER NOT NULL,
                end_at   INTEGER,
                note     TEXT,
                source   TEXT NOT NULL DEFAULT 'manual'
            );

            CREATE TABLE IF NOT EXISTS sync_outbox (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                entity_type TEXT NOT NULL,
                entity_id   TEXT NOT NULL UNIQUE,
                status      INTEGER NOT NULL DEFAULT 0,
                retry_count INTEGER NOT NULL DEFAULT 0,
                last_error  TEXT,
                updated_at  INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_outbox_status ON sync_outbox(status, id);

            CREATE TABLE IF NOT EXISTS entities (
                id           TEXT PRIMARY KEY,
                kind         TEXT NOT NULL,
                device_id    TEXT NOT NULL,
                external_key TEXT NOT NULL,
                data_hash    TEXT NOT NULL,
                data_json    TEXT NOT NULL,
                updated_at   INTEGER NOT NULL,
                UNIQUE (kind, device_id, external_key)
            );

            CREATE TABLE IF NOT EXISTS sync_cursors (
                key   TEXT PRIMARY KEY,
                value INTEGER NOT NULL
            );
            ",
        )
        .map_err(|e| format!("init schema: {}", e))?;

        Ok(Self {
            conn: Mutex::new(conn),
            assets_dir: assets_dir.as_ref().to_path_buf(),
        })
    }

    pub fn assets_dir(&self) -> &Path {
        &self.assets_dir
    }

    pub fn asset_full_path(&self, rel_path: &str) -> PathBuf {
        self.assets_dir.join(rel_path)
    }

    /// Saves a WindowEvent and atomically enqueues it into sync_outbox.
    pub fn record_window_event(&self, ev: &WindowEvent) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let auto_tags = if ev.auto_tags.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&ev.auto_tags).map_err(|e| e.to_string())?)
        };
        let meta = ev
            .metadata
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT OR IGNORE INTO window_events (
                id, device_id, start_at, end_at, duration_ms, process_name,
                exe_path, window_title, domain, url, document,
                is_idle, in_meeting, activity_pct, auto_tags, metadata
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                ev.id,
                ev.device_id,
                ev.start_at,
                ev.end_at,
                ev.duration_ms,
                ev.process_name,
                ev.exe_path,
                ev.window_title,
                ev.domain,
                ev.url,
                ev.document,
                if ev.is_idle { 1 } else { 0 },
                if ev.in_meeting { 1 } else { 0 },
                ev.activity_pct,
                auto_tags,
                meta,
            ],
        )
        .map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT OR IGNORE INTO sync_outbox (entity_type, entity_id, status, retry_count, updated_at)
             VALUES ('window_event', ?1, 0, 0, ?2)",
            params![ev.id, ev.end_at],
        )
        .map_err(|e| e.to_string())?;

        tx.commit().map_err(|e| e.to_string())
    }

    /// Encodes CapturedFrame to native-resolution lossless WebP on disk (never BLOB in SQLite),
    /// deduplicates physically by sha256, and enqueues the Asset into sync_outbox.
    pub fn save_screenshot_frame(
        &self,
        asset_id: &str,
        device_id: &str,
        frame: &CapturedFrame,
        phash: Option<String>,
        window_event_id: Option<String>,
        captured_at: i64,
    ) -> Result<Asset, String> {
        let img = RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())
            .ok_or_else(|| "invalid RGBA frame dimensions".to_string())?;
        let mut encoded = Cursor::new(Vec::new());
        img.write_to(&mut encoded, ImageFormat::WebP)
            .map_err(|e| format!("encode lossless webp: {}", e))?;
        let bytes = encoded.into_inner();
        self.save_asset_bytes_with_meta(
            asset_id,
            "screenshot",
            device_id,
            "image/webp",
            "webp",
            &bytes,
            Some(frame.width),
            Some(frame.height),
            phash,
            window_event_id,
            captured_at,
            None,
        )
    }

    /// Encodes a camera RGBA frame to JPEG (quality 88), saves it on disk with kind="photo"
    /// and camera metadata, and enqueues it into sync_outbox.
    #[allow(clippy::too_many_arguments)]
    pub fn save_camera_photo_frame(
        &self,
        asset_id: &str,
        device_id: &str,
        frame: &CapturedFrame,
        phash: Option<String>,
        window_event_id: Option<String>,
        captured_at: i64,
        metadata: Option<serde_json::Value>,
    ) -> Result<Asset, String> {
        let img = RgbaImage::from_raw(frame.width, frame.height, frame.rgba.clone())
            .ok_or_else(|| "invalid RGBA camera frame dimensions".to_string())?;
        let rgb = DynamicImage::ImageRgba8(img).to_rgb8();
        let mut bytes = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut bytes, 88);
        enc.encode_image(&rgb)
            .map_err(|e| format!("encode camera jpeg: {}", e))?;
        self.save_asset_bytes_with_meta(
            asset_id,
            "photo",
            device_id,
            "image/jpeg",
            "jpg",
            &bytes,
            Some(frame.width),
            Some(frame.height),
            phash,
            window_event_id,
            captured_at,
            metadata,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_asset_bytes(
        &self,
        asset_id: &str,
        kind: &str,
        device_id: &str,
        mime_type: &str,
        ext: &str,
        bytes: &[u8],
        width: Option<u32>,
        height: Option<u32>,
        phash: Option<String>,
        window_event_id: Option<String>,
        captured_at: i64,
    ) -> Result<Asset, String> {
        self.save_asset_bytes_with_meta(
            asset_id,
            kind,
            device_id,
            mime_type,
            ext,
            bytes,
            width,
            height,
            phash,
            window_event_id,
            captured_at,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_asset_bytes_with_meta(
        &self,
        asset_id: &str,
        kind: &str,
        device_id: &str,
        mime_type: &str,
        ext: &str,
        bytes: &[u8],
        width: Option<u32>,
        height: Option<u32>,
        phash: Option<String>,
        window_event_id: Option<String>,
        captured_at: i64,
        metadata: Option<serde_json::Value>,
    ) -> Result<Asset, String> {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha_hex = hex::encode(hasher.finalize());

        // Check local CAS deduplication first.
        let existing_path: Option<String> = {
            let conn = self.conn.lock().map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT file_path FROM assets WHERE sha256 = ?1 LIMIT 1",
                params![sha_hex],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
        };

        let rel_path = if let Some(p) = existing_path.filter(|p| self.asset_full_path(p).exists()) {
            p
        } else {
            let dt = Utc
                .timestamp_millis_opt(captured_at)
                .single()
                .unwrap_or_else(Utc::now);
            let rel = format!(
                "{}/{}/{}/{}.{}",
                dt.format("%Y"),
                dt.format("%m"),
                &sha_hex[..2],
                asset_id,
                ext
            );
            let full = self.asset_full_path(&rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("create asset shard dir: {}", e))?;
            }
            let tmp = full.with_extension(format!("{}.tmp", ext));
            fs::write(&tmp, bytes).map_err(|e| format!("write temp asset: {}", e))?;
            fs::rename(&tmp, &full).map_err(|e| format!("rename asset: {}", e))?;
            rel
        };

        let asset = Asset {
            id: asset_id.to_string(),
            kind: kind.to_string(),
            device_id: device_id.to_string(),
            sha256: sha_hex,
            mime_type: mime_type.to_string(),
            size_bytes: bytes.len() as i64,
            width,
            height,
            duration_ms: None,
            file_path: rel_path,
            phash,
            window_event_id,
            captured_at,
            metadata,
        };

        let meta_str = asset
            .metadata
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| e.to_string())?;

        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO assets (
                id, kind, device_id, sha256, mime_type, size_bytes,
                width, height, duration_ms, file_path, phash,
                window_event_id, captured_at, metadata
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                asset.id,
                asset.kind,
                asset.device_id,
                asset.sha256,
                asset.mime_type,
                asset.size_bytes,
                asset.width,
                asset.height,
                asset.duration_ms,
                asset.file_path,
                asset.phash,
                asset.window_event_id,
                asset.captured_at,
                meta_str,
            ],
        )
        .map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT OR IGNORE INTO sync_outbox (entity_type, entity_id, status, retry_count, updated_at)
             VALUES ('asset', ?1, 0, 0, ?2)",
            params![asset.id, captured_at],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;

        Ok(asset)
    }

    pub fn record_session(&self, s: &Session) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let tags = if s.tags.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&s.tags).map_err(|e| e.to_string())?)
        };
        tx.execute(
            "INSERT OR REPLACE INTO sessions (id, project, title, tags, start_at, end_at, note, source)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![s.id, s.project, s.title, tags, s.start_at, s.end_at, s.note, s.source],
        )
        .map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT INTO sync_outbox (entity_type, entity_id, status, retry_count, updated_at)
             VALUES ('session', ?1, 0, 0, ?2)
             ON CONFLICT(entity_id) DO UPDATE SET status = 0, updated_at = excluded.updated_at",
            params![s.id, s.end_at.unwrap_or(s.start_at)],
        )
        .map_err(|e| e.to_string())?;

        tx.commit().map_err(|e| e.to_string())
    }

    pub fn record_metrics(&self, samples: &[MetricSample]) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO metric_samples (device_id, metric, ts, value, labels)
                     VALUES (?1,?2,?3,?4,?5)",
                )
                .map_err(|e| e.to_string())?;
            for s in samples {
                let labels = s
                    .labels
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| e.to_string())?;
                stmt.execute(params![s.device_id, s.metric, s.ts, s.value, labels])
                    .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn fetch_pending_outbox(&self, entity_type: &str, limit: i64) -> Result<Vec<OutboxItem>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT id, entity_type, entity_id, retry_count
                 FROM sync_outbox
                 WHERE entity_type = ?1 AND status != 1
                 ORDER BY id ASC
                 LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![entity_type, limit], |r| {
                Ok(OutboxItem {
                    id: r.get(0)?,
                    entity_type: r.get(1)?,
                    entity_id: r.get(2)?,
                    retry_count: r.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn mark_outbox_synced(&self, entity_ids: &[String], now_ms: i64) -> Result<(), String> {
        if entity_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare("UPDATE sync_outbox SET status = 1, last_error = NULL, updated_at = ?1 WHERE entity_id = ?2")
                .map_err(|e| e.to_string())?;
            for id in entity_ids {
                stmt.execute(params![now_ms, id]).map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn mark_outbox_failed(&self, entity_ids: &[String], err_msg: &str, now_ms: i64) -> Result<(), String> {
        if entity_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE sync_outbox
                     SET status = 2, retry_count = retry_count + 1, last_error = ?1, updated_at = ?2
                     WHERE entity_id = ?3",
                )
                .map_err(|e| e.to_string())?;
            for id in entity_ids {
                stmt.execute(params![err_msg, now_ms, id])
                    .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn load_window_events(&self, ids: &[String]) -> Result<Vec<WindowEvent>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(ids.len());
        let mut stmt = conn
            .prepare(
                "SELECT id, device_id, start_at, end_at, duration_ms, process_name,
                        exe_path, window_title, domain, url, document,
                        is_idle, in_meeting, activity_pct, auto_tags, metadata
                 FROM window_events WHERE id = ?1",
            )
            .map_err(|e| e.to_string())?;
        for id in ids {
            let opt = stmt
                .query_row(params![id], |r| {
                    let is_idle: i64 = r.get(11)?;
                    let in_meeting: i64 = r.get(12)?;
                    let tags_str: Option<String> = r.get(14)?;
                    let meta_str: Option<String> = r.get(15)?;
                    Ok(WindowEvent {
                        id: r.get(0)?,
                        device_id: r.get(1)?,
                        start_at: r.get(2)?,
                        end_at: r.get(3)?,
                        duration_ms: r.get(4)?,
                        process_name: r.get(5)?,
                        exe_path: r.get(6)?,
                        window_title: r.get(7)?,
                        domain: r.get(8)?,
                        url: r.get(9)?,
                        document: r.get(10)?,
                        is_idle: is_idle != 0,
                        in_meeting: in_meeting != 0,
                        activity_pct: r.get(13)?,
                        auto_tags: tags_str
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default(),
                        metadata: meta_str.and_then(|s| serde_json::from_str(&s).ok()),
                    })
                })
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(ev) = opt {
                out.push(ev);
            }
        }
        Ok(out)
    }

    pub fn load_sessions(&self, ids: &[String]) -> Result<Vec<Session>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(ids.len());
        let mut stmt = conn
            .prepare("SELECT id, project, title, tags, start_at, end_at, note, source FROM sessions WHERE id = ?1")
            .map_err(|e| e.to_string())?;
        for id in ids {
            let opt = stmt
                .query_row(params![id], |r| {
                    let tags_str: Option<String> = r.get(3)?;
                    Ok(Session {
                        id: r.get(0)?,
                        project: r.get(1)?,
                        title: r.get(2)?,
                        tags: tags_str
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default(),
                        start_at: r.get(4)?,
                        end_at: r.get(5)?,
                        note: r.get(6)?,
                        source: r.get(7)?,
                    })
                })
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(s) = opt {
                out.push(s);
            }
        }
        Ok(out)
    }

    pub fn load_asset(&self, id: &str) -> Result<Option<Asset>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT id, kind, device_id, sha256, mime_type, size_bytes,
                    width, height, duration_ms, file_path, phash,
                    window_event_id, captured_at, metadata
             FROM assets WHERE id = ?1",
            params![id],
            |r| {
                let meta_str: Option<String> = r.get(13)?;
                Ok(Asset {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    device_id: r.get(2)?,
                    sha256: r.get(3)?,
                    mime_type: r.get(4)?,
                    size_bytes: r.get(5)?,
                    width: r.get(6)?,
                    height: r.get(7)?,
                    duration_ms: r.get(8)?,
                    file_path: r.get(9)?,
                    phash: r.get(10)?,
                    window_event_id: r.get(11)?,
                    captured_at: r.get(12)?,
                    metadata: meta_str.and_then(|s| serde_json::from_str(&s).ok()),
                })
            },
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn fetch_unsynced_metrics(&self, limit: i64) -> Result<(Vec<MetricSample>, i64), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let cursor: i64 = conn
            .query_row(
                "SELECT value FROM sync_cursors WHERE key = 'last_synced_metric_ts'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .unwrap_or(0);

        let mut stmt = conn
            .prepare(
                "SELECT device_id, metric, ts, value, labels
                 FROM metric_samples
                 WHERE ts > ?1
                 ORDER BY ts ASC
                 LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![cursor, limit], |r| {
                let labels_str: Option<String> = r.get(4)?;
                Ok(MetricSample {
                    device_id: r.get(0)?,
                    metric: r.get(1)?,
                    ts: r.get(2)?,
                    value: r.get(3)?,
                    labels: labels_str.and_then(|s| serde_json::from_str(&s).ok()),
                })
            })
            .map_err(|e| e.to_string())?;

        let mut samples = Vec::new();
        let mut max_ts = cursor;
        for row in rows {
            let s = row.map_err(|e| e.to_string())?;
            if s.ts > max_ts {
                max_ts = s.ts;
            }
            samples.push(s);
        }
        Ok((samples, max_ts))
    }

    pub fn advance_metric_cursor(&self, ts: i64) -> Result<(), String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO sync_cursors (key, value) VALUES ('last_synced_metric_ts', ?1)
             ON CONFLICT(key) DO UPDATE SET value = MAX(sync_cursors.value, excluded.value)",
            params![ts],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Upserts a slow-changing entity snapshot (e.g. app_info with icon) and enqueues sync
    /// only when data_hash actually changes.
    pub fn record_entity(&self, ent: &Entity) -> Result<bool, String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;

        let existing_hash: Option<(String, String)> = tx
            .query_row(
                "SELECT id, data_hash FROM entities WHERE kind = ?1 AND device_id = ?2 AND external_key = ?3",
                params![ent.kind, ent.device_id, ent.external_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        if let Some((_, ref h)) = existing_hash {
            if h == &ent.data_hash {
                return Ok(false);
            }
        }

        let target_id = existing_hash
            .as_ref()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| ent.id.clone());
        let data_json = serde_json::to_string(&ent.data_json).map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT INTO entities (id, kind, device_id, external_key, data_hash, data_json, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(kind, device_id, external_key) DO UPDATE SET
                 data_hash = excluded.data_hash,
                 data_json = excluded.data_json,
                 updated_at = excluded.updated_at",
            params![
                target_id,
                ent.kind,
                ent.device_id,
                ent.external_key,
                ent.data_hash,
                data_json,
                ent.updated_at
            ],
        )
        .map_err(|e| e.to_string())?;

        tx.execute(
            "INSERT INTO sync_outbox (entity_type, entity_id, status, retry_count, updated_at)
             VALUES ('entity', ?1, 0, 0, ?2)
             ON CONFLICT(entity_id) DO UPDATE SET status = 0, updated_at = excluded.updated_at",
            params![target_id, ent.updated_at],
        )
        .map_err(|e| e.to_string())?;

        tx.commit().map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn list_entity_keys(&self, kind: &str, device_id: &str) -> Result<Vec<String>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare("SELECT external_key FROM entities WHERE kind = ?1 AND device_id = ?2")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![kind, device_id], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut keys = Vec::new();
        for r in rows {
            keys.push(r.map_err(|e| e.to_string())?);
        }
        Ok(keys)
    }

    pub fn list_distinct_window_exes(&self) -> Result<Vec<(String, String)>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT process_name, MIN(exe_path)
                 FROM window_events
                 WHERE exe_path IS NOT NULL AND exe_path != ''
                 GROUP BY LOWER(process_name)",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn load_entities(&self, ids: &[String]) -> Result<Vec<Entity>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        let mut out = Vec::with_capacity(ids.len());
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, device_id, external_key, data_hash, data_json, updated_at
                 FROM entities WHERE id = ?1",
            )
            .map_err(|e| e.to_string())?;
        for id in ids {
            let opt = stmt
                .query_row(params![id], |r| {
                    let raw: String = r.get(5)?;
                    Ok(Entity {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        device_id: r.get(2)?,
                        external_key: r.get(3)?,
                        data_hash: r.get(4)?,
                        data_json: serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null),
                        updated_at: r.get(6)?,
                    })
                })
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(ent) = opt {
                out.push(ent);
            }
        }
        Ok(out)
    }

    pub fn counts(&self) -> Result<LocalCounts, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;
        conn.query_row(
            "SELECT
                (SELECT COUNT(1) FROM window_events),
                (SELECT COUNT(1) FROM assets),
                (SELECT COUNT(1) FROM metric_samples),
                (SELECT COUNT(1) FROM sessions),
                (SELECT COUNT(1) FROM sync_outbox WHERE status = 0),
                (SELECT COUNT(1) FROM sync_outbox WHERE status = 2)",
            [],
            |r| {
                Ok(LocalCounts {
                    window_events: r.get(0)?,
                    assets: r.get(1)?,
                    metric_samples: r.get(2)?,
                    sessions: r.get(3)?,
                    pending_outbox: r.get(4)?,
                    failed_outbox: r.get(5)?,
                })
            },
        )
        .map_err(|e| e.to_string())
    }
}
