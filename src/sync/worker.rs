use crate::config::{DeviceConfig, ServerConfig};
use crate::core::model::{now_utc_ms, Device};
use crate::storage::sqlite::LocalStore;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Default, Clone, Serialize)]
pub struct SyncReport {
    pub events_synced: usize,
    pub sessions_synced: usize,
    pub assets_synced: usize,
    pub assets_deduplicated: usize,
    pub metrics_synced: usize,
    pub entities_synced: usize,
    pub errors: Vec<String>,
}

pub struct SyncWorker {
    device: DeviceConfig,
    server: ServerConfig,
    store: Arc<LocalStore>,
    agent: ureq::Agent,
}

impl SyncWorker {
    pub fn new(device: DeviceConfig, server: ServerConfig, store: Arc<LocalStore>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(server.connect_timeout_sec.max(1)))
            .timeout_read(Duration::from_secs(server.request_timeout_sec.max(5)))
            .timeout_write(Duration::from_secs(server.request_timeout_sec.max(5)))
            .build();
        Self {
            device,
            server,
            store,
            agent,
        }
    }

    fn base_url(&self) -> &str {
        self.server.base_url.trim_end_matches('/')
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.server.auth_token)
    }

    /// Executes one complete offline-first sync cycle (events/sessions, assets with HEAD dedup, metrics watermark).
    pub fn sync_once(&self) -> SyncReport {
        let mut report = SyncReport::default();

        // 1. Sync pending window_events and sessions in gzipped batch.
        if let Err(e) = self.sync_events_and_sessions(&mut report) {
            report.errors.push(e);
        }

        // 2. Sync pending assets (screenshots/files) with HEAD sha256 instant-dedup + streaming PUT.
        if let Err(e) = self.sync_assets(&mut report) {
            report.errors.push(e);
        }

        // 3. Sync metric_samples via watermark cursor (never stored in sync_outbox).
        if let Err(e) = self.sync_metrics(&mut report) {
            report.errors.push(e);
        }

        // 4. Sync slow-changing entities (app_info + icons, contacts).
        if let Err(e) = self.sync_entities(&mut report) {
            report.errors.push(e);
        }

        report
    }

    fn sync_events_and_sessions(&self, report: &mut SyncReport) -> Result<(), String> {
        let ev_items = self.store.fetch_pending_outbox("window_event", 200)?;
        let sess_items = self.store.fetch_pending_outbox("session", 100)?;
        if ev_items.is_empty() && sess_items.is_empty() {
            return Ok(());
        }

        let ev_ids: Vec<String> = ev_items.iter().map(|i| i.entity_id.clone()).collect();
        let sess_ids: Vec<String> = sess_items.iter().map(|i| i.entity_id.clone()).collect();
        let window_events = self.store.load_window_events(&ev_ids)?;
        let sessions = self.store.load_sessions(&sess_ids)?;

        let payload = serde_json::json!({
            "device": Device {
                id: self.device.id.clone(),
                name: self.device.name.clone(),
                os: std::env::consts::OS.to_string(),
                last_seen_at: now_utc_ms(),
            },
            "window_events": window_events,
            "sessions": sessions,
        });

        let gz_bytes = gzip_json(&payload)?;
        let url = format!("{}/api/v1/ingest/events", self.base_url());
        let res = self
            .agent
            .post(&url)
            .set("Authorization", &self.auth_header())
            .set("Content-Type", "application/json")
            .set("Content-Encoding", "gzip")
            .send_bytes(&gz_bytes);

        let now = now_utc_ms();
        match res {
            Ok(resp) if resp.status() < 300 => {
                self.store.mark_outbox_synced(&ev_ids, now)?;
                self.store.mark_outbox_synced(&sess_ids, now)?;
                report.events_synced += ev_ids.len();
                report.sessions_synced += sess_ids.len();
                Ok(())
            }
            Ok(resp) => {
                let msg = format!("ingest events HTTP {}", resp.status());
                let _ = self.store.mark_outbox_failed(&ev_ids, &msg, now);
                let _ = self.store.mark_outbox_failed(&sess_ids, &msg, now);
                Err(msg)
            }
            Err(e) => {
                let msg = format!("ingest events request error: {}", e);
                let _ = self.store.mark_outbox_failed(&ev_ids, &msg, now);
                let _ = self.store.mark_outbox_failed(&sess_ids, &msg, now);
                Err(msg)
            }
        }
    }

    fn sync_assets(&self, report: &mut SyncReport) -> Result<(), String> {
        let items = self.store.fetch_pending_outbox("asset", 20)?;
        for item in items {
            let asset = match self.store.load_asset(&item.entity_id)? {
                Some(a) => a,
                None => {
                    self.store.mark_outbox_synced(&[item.entity_id], now_utc_ms())?;
                    continue;
                }
            };

            let head_url = format!("{}/api/v1/ingest/assets?sha256={}", self.base_url(), asset.sha256);
            let exists_on_server = match self
                .agent
                .head(&head_url)
                .set("Authorization", &self.auth_header())
                .call()
            {
                Ok(resp) => resp.status() == 200,
                Err(ureq::Error::Status(404, _)) => false,
                Err(e) => {
                    let msg = format!("asset HEAD {} failed: {}", asset.id, e);
                    let _ = self.store.mark_outbox_failed(&[asset.id.clone()], &msg, now_utc_ms());
                    report.errors.push(msg);
                    continue;
                }
            };

            let put_url = format!("{}/api/v1/ingest/assets/{}", self.base_url(), asset.id);
            let mut req = self
                .agent
                .put(&put_url)
                .set("Authorization", &self.auth_header())
                .set("Content-Type", &asset.mime_type)
                .set("X-Device-Id", &asset.device_id)
                .set("X-Asset-Kind", &asset.kind)
                .set("X-Captured-At", &asset.captured_at.to_string())
                .set("X-Sha256", &asset.sha256);

            if let Some(w) = asset.width {
                req = req.set("X-Width", &w.to_string());
            }
            if let Some(h) = asset.height {
                req = req.set("X-Height", &h.to_string());
            }
            if let Some(ph) = &asset.phash {
                req = req.set("X-Phash", ph);
            }
            if let Some(we_id) = &asset.window_event_id {
                req = req.set("X-Window-Event-Id", we_id);
            }
            if let Some(meta) = &asset.metadata {
                if let Ok(raw) = serde_json::to_string(meta) {
                    let ascii_meta = escape_json_ascii(&raw);
                    req = req.set("X-Metadata", &ascii_meta);
                }
            }

            let put_result = if exists_on_server {
                req.set("X-Instant-Dedup", "true").send_bytes(&[])
            } else {
                let full_path = self.store.asset_full_path(&asset.file_path);
                match File::open(&full_path) {
                    Ok(f) => req.send(f),
                    Err(e) => {
                        let msg = format!("open asset file {:?}: {}", full_path, e);
                        let _ = self.store.mark_outbox_failed(&[asset.id.clone()], &msg, now_utc_ms());
                        report.errors.push(msg);
                        continue;
                    }
                }
            };

            let now = now_utc_ms();
            match put_result {
                Ok(resp) if resp.status() < 300 => {
                    self.store.mark_outbox_synced(&[asset.id.clone()], now)?;
                    report.assets_synced += 1;
                    if exists_on_server {
                        report.assets_deduplicated += 1;
                    }
                }
                Ok(resp) => {
                    let msg = format!("asset PUT {} HTTP {}", asset.id, resp.status());
                    let _ = self.store.mark_outbox_failed(&[asset.id.clone()], &msg, now);
                    report.errors.push(msg);
                }
                Err(e) => {
                    let msg = format!("asset PUT {} error: {}", asset.id, e);
                    let _ = self.store.mark_outbox_failed(&[asset.id.clone()], &msg, now);
                    report.errors.push(msg);
                }
            }
        }
        Ok(())
    }

    fn sync_metrics(&self, report: &mut SyncReport) -> Result<(), String> {
        let (samples, max_ts) = self.store.fetch_unsynced_metrics(500)?;
        if samples.is_empty() {
            return Ok(());
        }
        let count = samples.len();
        let payload = serde_json::json!({
            "device_id": self.device.id,
            "samples": samples,
        });
        let gz_bytes = gzip_json(&payload)?;
        let url = format!("{}/api/v1/ingest/metrics", self.base_url());
        match self
            .agent
            .post(&url)
            .set("Authorization", &self.auth_header())
            .set("Content-Type", "application/json")
            .set("Content-Encoding", "gzip")
            .send_bytes(&gz_bytes)
        {
            Ok(resp) if resp.status() < 300 => {
                self.store.advance_metric_cursor(max_ts)?;
                report.metrics_synced += count;
                Ok(())
            }
            Ok(resp) => Err(format!("ingest metrics HTTP {}", resp.status())),
            Err(e) => Err(format!("ingest metrics request error: {}", e)),
        }
    }

    fn sync_entities(&self, report: &mut SyncReport) -> Result<(), String> {
        let items = self.store.fetch_pending_outbox("entity", 100)?;
        if items.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = items.iter().map(|i| i.entity_id.clone()).collect();
        let entities = self.store.load_entities(&ids)?;
        if entities.is_empty() {
            self.store.mark_outbox_synced(&ids, now_utc_ms())?;
            return Ok(());
        }

        let payload = serde_json::json!({
            "device_id": self.device.id,
            "entities": entities,
        });
        let gz_bytes = gzip_json(&payload)?;
        let url = format!("{}/api/v1/ingest/entities", self.base_url());
        let now = now_utc_ms();
        match self
            .agent
            .post(&url)
            .set("Authorization", &self.auth_header())
            .set("Content-Type", "application/json")
            .set("Content-Encoding", "gzip")
            .send_bytes(&gz_bytes)
        {
            Ok(resp) if resp.status() < 300 => {
                self.store.mark_outbox_synced(&ids, now)?;
                report.entities_synced += ids.len();
                Ok(())
            }
            Ok(resp) => {
                let msg = format!("ingest entities HTTP {}", resp.status());
                let _ = self.store.mark_outbox_failed(&ids, &msg, now);
                Err(msg)
            }
            Err(e) => {
                let msg = format!("ingest entities request error: {}", e);
                let _ = self.store.mark_outbox_failed(&ids, &msg, now);
                Err(msg)
            }
        }
    }
}

fn gzip_json(value: &serde_json::Value) -> Result<Vec<u8>, String> {
    let raw = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&raw).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

/// Escapes non-ASCII Unicode characters in a JSON string using `\uXXXX` so it is safe
/// to transmit inside an HTTP header (e.g. `X-Metadata`) even when camera names contain CJK.
fn escape_json_ascii(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii() && !ch.is_ascii_control() {
            out.push(ch);
        } else if ch.is_ascii() {
            // Preserve valid JSON escapes already emitted by serde_json; strip raw control chars.
            out.push(' ');
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{:04x}", unit));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{new_ulid, CapturedFrame, MetricSample, Session, WindowEvent};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use tempfile::tempdir;

    #[test]
    fn offline_outage_then_recovery_syncs_events_sessions_assets_and_metrics_losslessly() {
        let dir = tempdir().unwrap();
        let store = Arc::new(
            LocalStore::open(dir.path().join("local.db"), dir.path().join("assets")).unwrap(),
        );

        // Record window event, session, two identical screenshot frames (CAS dedup), and metrics while offline.
        let ev = WindowEvent {
            id: new_ulid(),
            device_id: "win-main".into(),
            start_at: 1700000000000,
            end_at: 1700000060000,
            duration_ms: 60000,
            process_name: "Code.exe".into(),
            exe_path: None,
            window_title: Some("worker.rs".into()),
            domain: None,
            url: None,
            document: Some("everyday-keeper".into()),
            is_idle: false,
            in_meeting: false,
            activity_pct: Some(90),
            auto_tags: vec!["dev".into()],
            metadata: None,
        };
        store.record_window_event(&ev).unwrap();

        let sess = Session {
            id: new_ulid(),
            project: Some("keeper".into()),
            title: "Offline Coding".into(),
            tags: vec!["rust".into()],
            start_at: 1700000000000,
            end_at: Some(1700000060000),
            note: None,
            source: "cli".into(),
        };
        store.record_session(&sess).unwrap();

        let frame = CapturedFrame {
            width: 4,
            height: 4,
            rgba: vec![128u8; 4 * 4 * 4],
        };
        let a1 = store
            .save_screenshot_frame(&new_ulid(), "win-main", &frame, Some("0000".into()), Some(ev.id.clone()), 1700000030000)
            .unwrap();
        let a2 = store
            .save_screenshot_frame(&new_ulid(), "win-main", &frame, Some("0000".into()), Some(ev.id.clone()), 1700000060000)
            .unwrap();
        // Verify local CAS dedup reused the same file path on disk.
        assert_eq!(a1.file_path, a2.file_path);

        store
            .record_metrics(&[
                MetricSample {
                    device_id: "win-main".into(),
                    metric: "cpu.usage_pct".into(),
                    ts: 1700000010000,
                    value: 15.5,
                    labels: None,
                },
                MetricSample {
                    device_id: "win-main".into(),
                    metric: "net.rx_bps".into(),
                    ts: 1700000020000,
                    value: 51200.0,
                    labels: None,
                },
            ])
            .unwrap();

        // 1. Start mock server in "down / 503" mode to simulate offline outage.
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = server.server_addr().to_ip().unwrap();
        let online = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let known_shas = Arc::new(Mutex::new(HashSet::<String>::new()));
        let uploaded_asset_bodies = Arc::new(AtomicUsize::new(0));
        let instant_dedup_puts = Arc::new(AtomicUsize::new(0));

        let srv_clone = server.clone();
        let online_c = online.clone();
        let stop_c = stop.clone();
        let shas_c = known_shas.clone();
        let bodies_c = uploaded_asset_bodies.clone();
        let dedups_c = instant_dedup_puts.clone();

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                let Ok(Some(mut req)) = srv_clone.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                if !online_c.load(Ordering::Relaxed) {
                    let _ = req.respond(tiny_http::Response::from_string("offline").with_status_code(503));
                    continue;
                }
                let url = req.url().to_string();
                let method = req.method().as_str().to_string();
                if method == "HEAD" && url.starts_with("/api/v1/ingest/assets?sha256=") {
                    let sha = url.trim_start_matches("/api/v1/ingest/assets?sha256=").to_string();
                    let exists = shas_c.lock().unwrap().contains(&sha);
                    let code = if exists { 200 } else { 404 };
                    let _ = req.respond(tiny_http::Response::empty(code));
                } else if method == "PUT" && url.starts_with("/api/v1/ingest/assets/") {
                    let mut body = Vec::new();
                    let _ = req.as_reader().read_to_end(&mut body);
                    let sha = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("X-Sha256"))
                        .map(|h| h.value.as_str().to_string())
                        .unwrap_or_default();
                    let is_dedup = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("X-Instant-Dedup"))
                        .map(|h| h.value.as_str() == "true")
                        .unwrap_or(false);
                    if is_dedup {
                        dedups_c.fetch_add(1, Ordering::SeqCst);
                    } else {
                        assert!(!body.is_empty(), "non-dedup screenshot upload MUST carry image bytes");
                        bodies_c.fetch_add(1, Ordering::SeqCst);
                        shas_c.lock().unwrap().insert(sha);
                    }
                    let _ = req.respond(tiny_http::Response::from_string(r#"{"status":"ok"}"#).with_status_code(200));
                } else {
                    let _ = req.respond(tiny_http::Response::from_string(r#"{"status":"ok"}"#).with_status_code(200));
                }
            }
        });

        let worker = SyncWorker::new(
            DeviceConfig { id: "win-main".into(), name: "Mek-Host".into() },
            ServerConfig {
                base_url: format!("http://{}", addr),
                auth_token: "tok".into(),
                connect_timeout_sec: 2,
                request_timeout_sec: 5,
                sync_interval_sec: 30,
            },
            store.clone(),
        );

        // First sync while offline -> fails cleanly and marks failed_outbox without losing anything.
        let r_offline = worker.sync_once();
        assert!(!r_offline.errors.is_empty());
        assert_eq!(r_offline.events_synced, 0);
        assert_eq!(r_offline.assets_synced, 0);
        assert_eq!(store.counts().unwrap().failed_outbox, 4); // 1 event + 1 session + 2 assets

        // Bring server online -> recovery sync must flush ALL events, sessions, BOTH assets (1 upload + 1 instant dedup), and metrics!
        online.store(true, Ordering::SeqCst);
        let r_online = worker.sync_once();
        assert!(r_online.errors.is_empty(), "unexpected errors: {:?}", r_online.errors);
        assert_eq!(r_online.events_synced, 1);
        assert_eq!(r_online.sessions_synced, 1);
        assert_eq!(r_online.assets_synced, 2);
        assert_eq!(r_online.assets_deduplicated, 1);
        assert_eq!(r_online.metrics_synced, 2);
        assert_eq!(uploaded_asset_bodies.load(Ordering::SeqCst), 1);
        assert_eq!(instant_dedup_puts.load(Ordering::SeqCst), 1);

        // Third sync is a pure idempotent no-op.
        let r_again = worker.sync_once();
        assert_eq!(r_again.events_synced, 0);
        assert_eq!(r_again.assets_synced, 0);
        assert_eq!(r_again.metrics_synced, 0);

        stop.store(true, Ordering::SeqCst);
        let _ = handle.join();
    }
}
