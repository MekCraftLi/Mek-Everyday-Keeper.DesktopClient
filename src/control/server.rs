use crate::core::model::{new_ulid, now_utc_ms, Session};
use crate::storage::sqlite::LocalStore;
use crate::sync::worker::SyncWorker;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub struct CollectorControlState {
    pub paused_until_ms: AtomicI64,
    pub capture_requested: AtomicBool,
    pub webcam_requested: AtomicBool,
    pub stop_flag: AtomicBool,
}

impl Default for CollectorControlState {
    fn default() -> Self {
        Self {
            paused_until_ms: AtomicI64::new(0),
            capture_requested: AtomicBool::new(false),
            webcam_requested: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
        }
    }
}

impl CollectorControlState {
    pub fn is_paused(&self) -> bool {
        let until = self.paused_until_ms.load(Ordering::Relaxed);
        until < 0 || (until > 0 && now_utc_ms() < until)
    }

    pub fn pause_for_sec(&self, secs: Option<u64>) {
        match secs {
            Some(s) if s > 0 => {
                self.paused_until_ms
                    .store(now_utc_ms() + (s as i64) * 1000, Ordering::SeqCst);
            }
            _ => {
                self.paused_until_ms.store(-1, Ordering::SeqCst);
            }
        }
    }

    pub fn resume(&self) {
        self.paused_until_ms.store(0, Ordering::SeqCst);
    }
}

pub fn spawn_local_control_server(
    listen_addr: String,
    store: Arc<LocalStore>,
    sync_worker: Arc<SyncWorker>,
    control: Arc<CollectorControlState>,
) -> Result<thread::JoinHandle<()>, String> {
    let server = tiny_http::Server::http(&listen_addr)
        .map_err(|e| format!("bind local control {}: {}", listen_addr, e))?;

    let handle = thread::spawn(move || {
        while !control.stop_flag.load(Ordering::Relaxed) {
            let Ok(Some(mut req)) = server.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let method = req.method().as_str().to_string();
            let path = req.url().split('?').next().unwrap_or("").to_string();

            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);

            let (status, json_body) = match (method.as_str(), path.as_str()) {
                ("GET", "/api/v1/status") => match store.counts() {
                    Ok(counts) => (
                        200,
                        serde_json::json!({
                            "status": "ok",
                            "paused": control.is_paused(),
                            "paused_until_ms": control.paused_until_ms.load(Ordering::Relaxed),
                            "counts": counts,
                        })
                        .to_string(),
                    ),
                    Err(e) => (500, serde_json::json!({"error": e}).to_string()),
                },
                ("POST", "/api/v1/collector/pause") => {
                    let secs = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v.get("seconds").and_then(|s| s.as_u64()));
                    control.pause_for_sec(secs);
                    (
                        200,
                        serde_json::json!({
                            "status": "ok",
                            "paused": true,
                            "paused_until_ms": control.paused_until_ms.load(Ordering::Relaxed),
                        })
                        .to_string(),
                    )
                }
                ("POST", "/api/v1/collector/resume") => {
                    control.resume();
                    (200, serde_json::json!({"status": "ok", "paused": false}).to_string())
                }
                ("POST", "/api/v1/collector/capture") => {
                    control.capture_requested.store(true, Ordering::SeqCst);
                    (200, serde_json::json!({"status": "queued"}).to_string())
                }
                ("POST", "/api/v1/collector/webcam") => {
                    control.webcam_requested.store(true, Ordering::SeqCst);
                    (200, serde_json::json!({"status": "queued"}).to_string())
                }
                ("POST", "/api/v1/sync/now") => {
                    let report = sync_worker.sync_once();
                    (200, serde_json::json!({"status": "ok", "report": report}).to_string())
                }
                ("POST", "/api/v1/sessions/backfill") => {
                    match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(v) => {
                            let s = Session {
                                id: new_ulid(),
                                project: v.get("project").and_then(|x| x.as_str()).map(String::from),
                                title: v
                                    .get("title")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("Offline Activity")
                                    .to_string(),
                                tags: vec![],
                                start_at: v.get("start_at").and_then(|x| x.as_i64()).unwrap_or(0),
                                end_at: v.get("end_at").and_then(|x| x.as_i64()),
                                note: v.get("note").and_then(|x| x.as_str()).map(String::from),
                                source: "away_prompt".to_string(),
                            };
                            match store.record_session(&s) {
                                Ok(()) => (200, serde_json::json!({"status": "ok", "session": s}).to_string()),
                                Err(e) => (500, serde_json::json!({"error": e}).to_string()),
                            }
                        }
                        Err(e) => (400, serde_json::json!({"error": e.to_string()}).to_string()),
                    }
                }
                _ => (404, serde_json::json!({"error": "not_found"}).to_string()),
            };

            let resp = tiny_http::Response::from_string(json_body)
                .with_status_code(status)
                .with_header(
                    tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap(),
                );
            let _ = req.respond(resp);
        }
    });

    Ok(handle)
}
