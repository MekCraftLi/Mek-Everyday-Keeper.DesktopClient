use crate::config::Config;
use crate::control::server::CollectorControlState;
use crate::core::autotag::AutoTagEngine;
use crate::core::context::enrich_context;
use crate::core::dhash::{compute_rgba_dhash, format_dhash, hamming_distance};
use crate::core::model::{new_ulid, Entity, ForegroundSnapshot, WindowEvent};
use crate::core::ports::{
    AppIconExtractor, IdleAudioDetector, MetricSampler, ScreenCapturer, WebcamCapturer,
    WindowProvider,
};
use crate::core::privacy::PrivacyFilter;
use crate::storage::sqlite::LocalStore;
use base64::Engine as _;
use chrono::{Local, TimeZone, Timelike};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

struct ActiveSegment {
    id: String,
    snapshot: ForegroundSnapshot,
    start_at: i64,
    is_idle: bool,
    in_meeting: bool,
    total_ticks: u32,
    active_ticks: u32,
}

pub struct AwayEvent {
    pub start_at: i64,
    pub end_at: i64,
    pub duration_sec: i64,
}

pub struct CollectorEngine {
    cfg: Config,
    store: Arc<LocalStore>,
    control: Arc<CollectorControlState>,
    privacy: PrivacyFilter,
    autotag: AutoTagEngine,
    window_provider: Box<dyn WindowProvider>,
    idle_detector: Box<dyn IdleAudioDetector>,
    capturer: Option<Box<dyn ScreenCapturer>>,
    webcam_capturer: Option<Arc<dyn WebcamCapturer>>,
    webcam_in_progress: Arc<AtomicBool>,
    last_webcam_hour: Option<i64>,
    metric_sampler: Option<Box<dyn MetricSampler>>,
    icon_extractor: Option<Box<dyn AppIconExtractor>>,
    seen_icons: HashSet<String>,
    icon_failures: HashMap<String, u8>,
    away_tx: Option<std::sync::mpsc::Sender<AwayEvent>>,
    current: Option<ActiveSegment>,
    last_dhash: Option<u64>,
    last_screenshot_ms: i64,
    last_metrics_ms: i64,
    away_started_ms: Option<i64>,
}

impl CollectorEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        store: Arc<LocalStore>,
        control: Arc<CollectorControlState>,
        window_provider: Box<dyn WindowProvider>,
        idle_detector: Box<dyn IdleAudioDetector>,
        capturer: Option<Box<dyn ScreenCapturer>>,
        metric_sampler: Option<Box<dyn MetricSampler>>,
    ) -> Result<Self, String> {
        let privacy = PrivacyFilter::new(&cfg.privacy)?;
        let autotag = AutoTagEngine::new(&cfg.rules)?;
        Ok(Self {
            cfg,
            store,
            control,
            privacy,
            autotag,
            window_provider,
            idle_detector,
            capturer,
            webcam_capturer: None,
            webcam_in_progress: Arc::new(AtomicBool::new(false)),
            last_webcam_hour: None,
            metric_sampler,
            icon_extractor: None,
            seen_icons: HashSet::new(),
            icon_failures: HashMap::new(),
            away_tx: None,
            current: None,
            last_dhash: None,
            last_screenshot_ms: 0,
            last_metrics_ms: 0,
            away_started_ms: None,
        })
    }

    pub fn set_icon_extractor(&mut self, extractor: Box<dyn AppIconExtractor>) {
        self.icon_extractor = Some(extractor);
        if let Ok(keys) = self.store.list_entity_keys("app_info", &self.cfg.device.id) {
            for k in keys {
                self.seen_icons.insert(k.to_lowercase());
            }
        }
    }

    /// Extracts icons for any historical processes recorded in local SQLite that
    /// have not yet been collected as `app_info` entities.
    pub fn backfill_missing_app_icons(&mut self, now_ms: i64) -> usize {
        if self.icon_extractor.is_none() {
            return 0;
        }
        let Ok(exes) = self.store.list_distinct_window_exes() else {
            return 0;
        };
        let mut count = 0usize;
        for (process_name, exe_path) in exes {
            let key = process_name.to_lowercase();
            if self.seen_icons.contains(&key) {
                continue;
            }
            if self.collect_icon_for(&process_name, &exe_path, now_ms) {
                count += 1;
            }
        }
        count
    }

    pub fn set_away_sender(&mut self, tx: std::sync::mpsc::Sender<AwayEvent>) {
        self.away_tx = Some(tx);
    }

    pub fn set_webcam_capturer(&mut self, capturer: Arc<dyn WebcamCapturer>) {
        self.webcam_capturer = Some(capturer);
    }

    /// Processes any queued push window events from OS hooks, then executes one 1Hz tick
    /// (idle/meeting detection, segment accounting, periodic screenshot capture & system metrics).
    pub fn step(&mut self, hook_rx: Option<&Receiver<ForegroundSnapshot>>, now_ms: i64) {
        if self.control.is_paused() {
            self.flush_current(now_ms);
            return;
        }

        // 1. Drain event-driven foreground updates pushed by SetWinEventHook.
        let mut latest_hook_snap: Option<ForegroundSnapshot> = None;
        if let Some(rx) = hook_rx {
            while let Ok(mut snap) = rx.try_recv() {
                enrich_context(&mut snap);
                latest_hook_snap = Some(snap);
            }
        }

        // Fallback query if no current segment yet (e.g. startup before first window switch).
        if latest_hook_snap.is_none() && self.current.is_none() {
            if let Ok(Some(mut snap)) = self.window_provider.current_foreground() {
                enrich_context(&mut snap);
                latest_hook_snap = Some(snap);
            }
        }

        // 2. Single 1Hz idle, lock-screen, and audio/meeting check.
        let idle_sec = self.idle_detector.system_idle_sec().unwrap_or(0);
        let locked = self.idle_detector.is_session_locked().unwrap_or(false);
        let in_meeting = !locked && self.idle_detector.is_in_meeting_or_media().unwrap_or(false);
        let is_idle = locked || (!in_meeting && idle_sec >= self.cfg.collector.idle_threshold_sec);

        // Track away return transitions for interactive Away Time backfill prompts.
        if is_idle {
            if self.away_started_ms.is_none() {
                self.away_started_ms = Some(now_ms - (idle_sec as i64) * 1000);
            }
        } else if let Some(away_start) = self.away_started_ms.take() {
            let away_dur_sec = (now_ms - away_start) / 1000;
            if away_dur_sec >= self.cfg.collector.idle_threshold_sec as i64 {
                eprintln!(
                    "away_returned: start_at={} end_at={} duration_sec={}",
                    away_start, now_ms, away_dur_sec
                );
                if let Some(tx) = &self.away_tx {
                    let _ = tx.send(AwayEvent {
                        start_at: away_start,
                        end_at: now_ms,
                        duration_sec: away_dur_sec,
                    });
                }
            }
        }

        // 3. Detect context / idle / meeting transition.
        let needs_switch = match (&self.current, &latest_hook_snap) {
            (None, Some(_)) => true,
            (Some(cur), Some(next)) => {
                cur.snapshot != *next || cur.is_idle != is_idle || cur.in_meeting != in_meeting
            }
            (Some(cur), None) => cur.is_idle != is_idle || cur.in_meeting != in_meeting,
            (None, None) => false,
        };

        if needs_switch {
            let next_snap = latest_hook_snap.or_else(|| self.current.as_ref().map(|c| c.snapshot.clone()));
            self.flush_current(now_ms);
            if let Some(snap) = next_snap {
                self.maybe_collect_app_icon(&snap, now_ms);
                self.current = Some(ActiveSegment {
                    id: new_ulid(),
                    snapshot: snap,
                    start_at: now_ms,
                    is_idle,
                    in_meeting,
                    total_ticks: 0,
                    active_ticks: 0,
                });
            }
        }

        if let Some(cur) = &mut self.current {
            cur.total_ticks = cur.total_ticks.saturating_add(1);
            if idle_sec == 0 || in_meeting {
                cur.active_ticks = cur.active_ticks.saturating_add(1);
            }
        }

        // 4. Periodic or on-demand native screenshot capture (skipped when locked/idle or blacklisted).
        let force_capture = self.control.capture_requested.swap(false, Ordering::SeqCst);
        let due_capture = self.cfg.collector.enable_screenshots
            && !is_idle
            && !locked
            && (now_ms - self.last_screenshot_ms
                >= (self.cfg.collector.screenshot_interval_sec as i64) * 1000);

        if (force_capture || due_capture) && !locked {
            self.maybe_capture_screenshot(now_ms, force_capture);
        }

        // 4b. Top-of-the-hour (or manual) multi-camera photo capture across all available cameras.
        let force_webcam = self.control.webcam_requested.swap(false, Ordering::SeqCst);
        let due_hourly_webcam = if self.cfg.collector.enable_hourly_webcam && self.webcam_capturer.is_some() {
            let (hour_bucket, minute) = local_hour_bucket(now_ms);
            match self.last_webcam_hour {
                None => {
                    self.last_webcam_hour = Some(hour_bucket);
                    false
                }
                Some(prev_hour) if hour_bucket != prev_hour => {
                    self.last_webcam_hour = Some(hour_bucket);
                    // Fire at top of the hour (0..=2 min tolerance for brief wake/lag);
                    // skip missed hours if the machine slept past the hour boundary and woke mid-hour.
                    minute <= 2
                }
                Some(_) => false,
            }
        } else {
            false
        };

        if force_webcam || due_hourly_webcam {
            self.trigger_webcam_capture(now_ms, if force_webcam { "manual" } else { "hourly" });
        }

        // 5. Periodic system metrics sampling (CPU, RAM, network Rx/Tx).
        if self.cfg.collector.enable_metrics
            && (now_ms - self.last_metrics_ms >= (self.cfg.collector.metrics_interval_sec as i64) * 1000)
        {
            if let Some(sampler) = &self.metric_sampler {
                match sampler.sample(&self.cfg.device.id, now_ms) {
                    Ok(samples) if !samples.is_empty() => {
                        if let Err(e) = self.store.record_metrics(&samples) {
                            eprintln!("record metrics error: {}", e);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("sample metrics error: {}", e),
                }
            }
            self.last_metrics_ms = now_ms;
        }
    }

    /// Finalizes the active window segment on switch or shutdown.
    pub fn flush_current(&mut self, end_at: i64) {
        let Some(seg) = self.current.take() else {
            return;
        };
        let duration_ms = end_at - seg.start_at;
        if duration_ms < self.cfg.collector.min_window_duration_ms && !seg.in_meeting {
            return;
        }
        let activity_pct = if seg.total_ticks > 0 {
            Some(((seg.active_ticks as f64 / seg.total_ticks as f64) * 100.0).round() as i32)
        } else {
            None
        };

        let mut ev = WindowEvent {
            id: seg.id,
            device_id: self.cfg.device.id.clone(),
            start_at: seg.start_at,
            end_at,
            duration_ms,
            process_name: seg.snapshot.process_name,
            exe_path: seg.snapshot.exe_path,
            window_title: seg.snapshot.window_title,
            domain: seg.snapshot.domain,
            url: seg.snapshot.url,
            document: seg.snapshot.document,
            is_idle: seg.is_idle,
            in_meeting: seg.in_meeting,
            activity_pct,
            auto_tags: vec![],
            metadata: None,
        };

        self.privacy.apply(&mut ev);
        ev.auto_tags = self.autotag.evaluate(&ev);

        if let Err(e) = self.store.record_window_event(&ev) {
            eprintln!("record window_event error: {}", e);
        }
    }

    fn maybe_collect_app_icon(&mut self, snap: &ForegroundSnapshot, now_ms: i64) {
        let Some(exe_path) = &snap.exe_path else {
            return;
        };
        self.collect_icon_for(&snap.process_name, exe_path, now_ms);
    }

    fn collect_icon_for(&mut self, process_name: &str, exe_path: &str, now_ms: i64) -> bool {
        let Some(extractor) = &self.icon_extractor else {
            return false;
        };
        let key = process_name.to_lowercase();
        if self.seen_icons.contains(&key) {
            return false;
        }
        if self.icon_failures.get(&key).copied().unwrap_or(0) >= 3 {
            return false;
        }

        let Some(png_bytes) = extractor.extract_png(exe_path) else {
            let n = self.icon_failures.entry(key).or_insert(0);
            *n = n.saturating_add(1);
            return false;
        };

        let mut hasher = Sha256::new();
        hasher.update(&png_bytes);
        let data_hash = hex::encode(hasher.finalize());
        let icon_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);

        let ent = Entity {
            id: new_ulid(),
            kind: "app_info".to_string(),
            device_id: self.cfg.device.id.clone(),
            external_key: key.clone(),
            data_hash,
            data_json: serde_json::json!({
                "process_name": process_name,
                "exe_path": exe_path,
                "icon_data_url": format!("data:image/png;base64,{}", icon_b64),
            }),
            updated_at: now_ms,
        };
        match self.store.record_entity(&ent) {
            Ok(_) => {
                self.seen_icons.insert(key.clone());
                self.icon_failures.remove(&key);
                true
            }
            Err(e) => {
                eprintln!("record app icon entity error: {}", e);
                false
            }
        }
    }

    fn maybe_capture_screenshot(&mut self, now_ms: i64, force: bool) {
        if let Some(cur) = &self.current {
            if !force
                && self
                    .privacy
                    .should_skip_screenshot(&cur.snapshot.process_name, cur.snapshot.window_title.as_deref())
            {
                self.last_screenshot_ms = now_ms;
                return;
            }
        }

        let Some(capturer) = &self.capturer else {
            return;
        };
        match capturer.capture_primary() {
            Ok(frame) => {
                let dhash = compute_rgba_dhash(frame.width, frame.height, &frame.rgba);
                if !force {
                    if let Some(prev) = self.last_dhash {
                        if hamming_distance(prev, dhash) <= self.cfg.collector.dhash_dedup_threshold {
                            // Screen unchanged: skip encoding and disk write!
                            self.last_screenshot_ms = now_ms;
                            return;
                        }
                    }
                }
                let asset_id = new_ulid();
                let cur_ev_id = self.current.as_ref().map(|c| c.id.clone());
                match self.store.save_screenshot_frame(
                    &asset_id,
                    &self.cfg.device.id,
                    &frame,
                    Some(format_dhash(dhash)),
                    cur_ev_id,
                    now_ms,
                ) {
                    Ok(_) => {
                        self.last_dhash = Some(dhash);
                        self.last_screenshot_ms = now_ms;
                    }
                    Err(e) => eprintln!("save screenshot error: {}", e),
                }
            }
            Err(e) => {
                eprintln!("capture screenshot error: {}", e);
                self.last_screenshot_ms = now_ms;
            }
        }
    }

    fn trigger_webcam_capture(&self, now_ms: i64, trigger: &'static str) {
        let Some(capturer) = self.webcam_capturer.clone() else {
            return;
        };
        if self
            .webcam_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let in_progress = self.webcam_in_progress.clone();
        let store = self.store.clone();
        let device_id = self.cfg.device.id.clone();
        let cur_ev_id = self.current.as_ref().map(|c| c.id.clone());

        std::thread::spawn(move || {
            struct ResetGuard(Arc<AtomicBool>);
            impl Drop for ResetGuard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = ResetGuard(in_progress);

            let results = capturer.capture_all();
            if results.is_empty() {
                eprintln!("webcam capture ({}): no available cameras found", trigger);
                return;
            }
            let mut saved = 0usize;
            for res in results {
                match res {
                    Ok(cam) => {
                        let dhash = compute_rgba_dhash(
                            cam.frame.width,
                            cam.frame.height,
                            &cam.frame.rgba,
                        );
                        let asset_id = new_ulid();
                        let meta = serde_json::json!({
                            "source": "webcam",
                            "trigger": trigger,
                            "camera_name": cam.camera_name,
                            "camera_id": cam.camera_id,
                        });
                        match store.save_camera_photo_frame(
                            &asset_id,
                            &device_id,
                            &cam.frame,
                            Some(format_dhash(dhash)),
                            cur_ev_id.clone(),
                            now_ms,
                            Some(meta),
                        ) {
                            Ok(_) => saved += 1,
                            Err(e) => eprintln!(
                                "save webcam photo error ({}): {}",
                                cam.camera_name, e
                            ),
                        }
                    }
                    Err(e) => eprintln!("webcam capture ({}) skip/error: {}", trigger, e),
                }
            }
            eprintln!("webcam capture ({}): saved {} photo(s)", trigger, saved);
        });
    }
}

fn local_hour_bucket(now_ms: i64) -> (i64, u32) {
    let dt = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Local::now);
    let offset_ms = (dt.offset().local_minus_utc() as i64) * 1000;
    let local_hour = (now_ms + offset_ms).div_euclid(3_600_000);
    (local_hour, dt.minute())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::*;
    use crate::core::model::{CapturedFrame, MetricSample};
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::mpsc;
    use tempfile::tempdir;

    struct MockWin;
    impl WindowProvider for MockWin {
        fn current_foreground(&self) -> Result<Option<ForegroundSnapshot>, String> {
            Ok(None)
        }
    }

    struct MockIdle {
        idle: Arc<AtomicU64>,
        meeting: Arc<AtomicBool>,
    }
    impl IdleAudioDetector for MockIdle {
        fn system_idle_sec(&self) -> Result<u64, String> {
            Ok(self.idle.load(Ordering::Relaxed))
        }
        fn is_in_meeting_or_media(&self) -> Result<bool, String> {
            Ok(self.meeting.load(Ordering::Relaxed))
        }
        fn is_session_locked(&self) -> Result<bool, String> {
            Ok(false)
        }
    }

    struct MockCap {
        val: Arc<AtomicU64>,
    }
    impl ScreenCapturer for MockCap {
        fn capture_primary(&self) -> Result<CapturedFrame, String> {
            let v = self.val.load(Ordering::Relaxed) as u8;
            let mut rgba = vec![0u8; 18 * 16 * 4];
            for y in 0..16usize {
                for x in 0..18usize {
                    let idx = (y * 18 + x) * 4;
                    let c = ((x as u8).wrapping_mul(v.max(1))) % 255;
                    rgba[idx] = c;
                    rgba[idx + 1] = c;
                    rgba[idx + 2] = c;
                    rgba[idx + 3] = 255;
                }
            }
            Ok(CapturedFrame { width: 18, height: 16, rgba })
        }
    }

    struct MockMetrics;
    impl MetricSampler for MockMetrics {
        fn sample(&self, device_id: &str, ts_ms: i64) -> Result<Vec<MetricSample>, String> {
            Ok(vec![MetricSample {
                device_id: device_id.into(),
                metric: "cpu.usage_pct".into(),
                ts: ts_ms,
                value: 22.5,
                labels: None,
            }])
        }
    }

    struct MockIconExtractor;
    impl AppIconExtractor for MockIconExtractor {
        fn extract_png(&self, _exe_path: &str) -> Option<Vec<u8>> {
            Some(vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4])
        }
    }

    #[test]
    fn engine_handles_meeting_anti_false_idle_dhash_dedup_and_flash_filtering() {
        let dir = tempdir().unwrap();
        let store = Arc::new(LocalStore::open(dir.path().join("c.db"), dir.path().join("assets")).unwrap());
        let control = Arc::new(CollectorControlState::default());
        let idle = Arc::new(AtomicU64::new(0));
        let meeting = Arc::new(AtomicBool::new(false));
        let frame_seed = Arc::new(AtomicU64::new(10));

        let cfg = Config {
            device: DeviceConfig { id: "win-main".into(), name: "Mek-Host".into() },
            server: ServerConfig {
                base_url: "http://127.0.0.1:8780".into(),
                auth_token: "t".into(),
                connect_timeout_sec: 2,
                request_timeout_sec: 5,
                sync_interval_sec: 30,
            },
            local_control: LocalControlConfig { listen: "127.0.0.1:0".into() },
            storage: StorageConfig {
                data_dir: dir.path().to_string_lossy().into(),
                db_path: dir.path().join("c.db").to_string_lossy().into(),
                assets_dir: dir.path().join("assets").to_string_lossy().into(),
            },
            collector: CollectorConfig {
                min_window_duration_ms: 500,
                idle_threshold_sec: 60,
                screenshot_interval_sec: 10,
                metrics_interval_sec: 10,
                enable_screenshots: true,
                enable_hourly_webcam: true,
                enable_metrics: true,
                dhash_dedup_threshold: 3,
                enable_tray: false,
                enable_away_prompt: true,
            },
            privacy: PrivacyConfig::default(),
            rules: vec![],
        };

        let mut engine = CollectorEngine::new(
            cfg,
            store.clone(),
            control,
            Box::new(MockWin),
            Box::new(MockIdle { idle: idle.clone(), meeting: meeting.clone() }),
            Some(Box::new(MockCap { val: frame_seed.clone() })),
            Some(Box::new(MockMetrics)),
        )
        .unwrap();

        let (away_tx, away_rx) = mpsc::channel();
        engine.set_away_sender(away_tx);
        engine.set_icon_extractor(Box::new(MockIconExtractor));

        let (tx, rx) = mpsc::channel();
        let t0 = 1700000000000i64;

        // Window 1: Code.exe for 20s -> triggers 1 screenshot (second at +10s skipped by dHash dedup!).
        tx.send(ForegroundSnapshot {
            process_name: "Code.exe".into(),
            exe_path: Some("C:\\Program Files\\Microsoft VS Code\\Code.exe".into()),
            window_title: Some("engine.rs - everyday-keeper - Visual Studio Code".into()),
            domain: None,
            url: None,
            document: None,
        })
        .unwrap();
        engine.step(Some(&rx), t0);
        engine.step(Some(&rx), t0 + 11_000); // static screen -> skipped by dHash!

        // Flash window (< 500ms) -> should be discarded.
        tx.send(ForegroundSnapshot {
            process_name: "explorer.exe".into(),
            exe_path: None,
            window_title: Some("Task Switcher".into()),
            domain: None,
            url: None,
            document: None,
        })
        .unwrap();
        engine.step(Some(&rx), t0 + 20_000);

        // Meeting active with idle_sec = 120 (> 60s threshold) -> must NOT be marked is_idle!
        idle.store(120, Ordering::Relaxed);
        meeting.store(true, Ordering::Relaxed);
        tx.send(ForegroundSnapshot {
            process_name: "Teams.exe".into(),
            exe_path: None,
            window_title: Some("Weekly Sync".into()),
            domain: None,
            url: None,
            document: None,
        })
        .unwrap();
        engine.step(Some(&rx), t0 + 20_200); // explorer.exe only lasted 200ms -> filtered!
        engine.flush_current(t0 + 40_200);

        let counts = store.counts().unwrap();
        assert_eq!(counts.window_events, 2, "expected Code.exe + Teams.exe (explorer flash filtered)");
        assert_eq!(counts.assets, 1, "expected 1 screenshot (second static frame skipped by dHash)");
        assert!(counts.metric_samples >= 1);

        let outbox = store.fetch_pending_outbox("window_event", 10).unwrap();
        let ids: Vec<String> = outbox.into_iter().map(|i| i.entity_id).collect();
        let evs = store.load_window_events(&ids).unwrap();
        let teams = evs.iter().find(|e| e.process_name == "Teams.exe").unwrap();
        assert!(teams.in_meeting);
        assert!(!teams.is_idle, "meeting must suppress false idle detection");

        // Verify AwayEvent fires when returning from non-meeting idle >= threshold.
        meeting.store(false, Ordering::Relaxed);
        idle.store(90, Ordering::Relaxed);
        engine.step(Some(&rx), t0 + 100_000);
        idle.store(0, Ordering::Relaxed);
        engine.step(Some(&rx), t0 + 195_000);
        let away = away_rx.try_recv().expect("expected AwayEvent on return from idle");
        assert!(away.duration_sec >= 90);

        // Verify app_info icon entity was stored and queued for sync.
        let pending_entities = store.fetch_pending_outbox("entity", 10).unwrap();
        assert_eq!(pending_entities.len(), 1);
        let loaded_ents = store.load_entities(&[pending_entities[0].entity_id.clone()]).unwrap();
        assert_eq!(loaded_ents[0].external_key, "code.exe");
        assert!(loaded_ents[0].data_json["icon_data_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
    }

    #[test]
    fn hourly_webcam_captures_all_cameras_at_top_of_hour_and_manual_trigger() {
        use crate::core::model::{CameraInfo, CapturedCameraFrame};

        struct MockWebcam;
        impl WebcamCapturer for MockWebcam {
            fn list_cameras(&self) -> Result<Vec<CameraInfo>, String> {
                Ok(vec![
                    CameraInfo { id: "cam-a".into(), name: "Built-in Camera".into() },
                    CameraInfo { id: "cam-b".into(), name: "USB Webcam".into() },
                ])
            }
            fn capture_all(&self) -> Vec<Result<CapturedCameraFrame, String>> {
                let mk = |seed: u8| {
                    let mut rgba = vec![0u8; 18 * 16 * 4];
                    for y in 0..16usize {
                        for x in 0..18usize {
                            let i = (y * 18 + x) * 4;
                            rgba[i] = ((x as u8).wrapping_mul(11)).wrapping_add(seed);
                            rgba[i + 1] = ((y as u8).wrapping_mul(13)).wrapping_add(seed);
                            rgba[i + 2] = seed;
                            rgba[i + 3] = 255;
                        }
                    }
                    CapturedFrame { width: 18, height: 16, rgba }
                };
                vec![
                    Ok(CapturedCameraFrame {
                        camera_id: "cam-a".into(),
                        camera_name: "Built-in Camera".into(),
                        frame: mk(30),
                    }),
                    Err("virtual cam offline".into()),
                    Ok(CapturedCameraFrame {
                        camera_id: "cam-b".into(),
                        camera_name: "USB Webcam".into(),
                        frame: mk(90),
                    }),
                ]
            }
        }

        let dir = tempdir().unwrap();
        let store = Arc::new(
            LocalStore::open(dir.path().join("wc.db"), dir.path().join("assets")).unwrap(),
        );
        let control = Arc::new(CollectorControlState::default());
        let idle = Arc::new(AtomicU64::new(0));
        let meeting = Arc::new(AtomicBool::new(false));
        let cfg = Config {
            device: DeviceConfig { id: "win-main".into(), name: "Mek-Host".into() },
            server: ServerConfig {
                base_url: "http://127.0.0.1:8780".into(),
                auth_token: "t".into(),
                connect_timeout_sec: 2,
                request_timeout_sec: 5,
                sync_interval_sec: 30,
            },
            local_control: LocalControlConfig { listen: "127.0.0.1:0".into() },
            storage: StorageConfig {
                data_dir: dir.path().to_string_lossy().into(),
                db_path: dir.path().join("wc.db").to_string_lossy().into(),
                assets_dir: dir.path().join("assets").to_string_lossy().into(),
            },
            collector: CollectorConfig {
                min_window_duration_ms: 500,
                idle_threshold_sec: 60,
                screenshot_interval_sec: 3600,
                metrics_interval_sec: 3600,
                enable_screenshots: false,
                enable_hourly_webcam: true,
                enable_metrics: false,
                dhash_dedup_threshold: 3,
                enable_tray: false,
                enable_away_prompt: false,
            },
            privacy: PrivacyConfig::default(),
            rules: vec![],
        };

        let mut engine = CollectorEngine::new(
            cfg,
            store.clone(),
            control.clone(),
            Box::new(MockWin),
            Box::new(MockIdle { idle, meeting }),
            None,
            None,
        )
        .unwrap();
        engine.set_webcam_capturer(Arc::new(MockWebcam));

        // Pick an exact local-hour boundary (e.g. next exact hour after 1700000000000).
        let base_hour_ms = ((1_700_000_000_000i64 / 3_600_000) + 1) * 3_600_000;
        let (_, min_at_boundary) = local_hour_bucket(base_hour_ms);
        let top_of_hour_ms = base_hour_ms - (min_at_boundary as i64) * 60_000;

        // 1. Mid-hour startup (10s before top of hour) -> must NOT capture immediately.
        engine.step(None, top_of_hour_ms - 10_000);
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(store.counts().unwrap().assets, 0);

        // 2. Cross into exact top of the hour -> must capture both working cameras (2 photos).
        engine.step(None, top_of_hour_ms);
        for _ in 0..30 {
            if store.counts().unwrap().assets >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(store.counts().unwrap().assets, 2);

        // 3. Subsequent ticks in the same hour -> must NOT re-trigger.
        engine.step(None, top_of_hour_ms + 30_000);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(store.counts().unwrap().assets, 2);

        // 4. Jump 2h15m ahead (simulating sleep past top-of-hour, waking mid-hour) -> must NOT trigger.
        engine.step(None, top_of_hour_ms + 2 * 3_600_000 + 15 * 60_000);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(store.counts().unwrap().assets, 2);

        // 5. Manual trigger mid-hour -> must capture both cameras immediately (+2 = 4 total).
        control.webcam_requested.store(true, Ordering::SeqCst);
        engine.step(None, top_of_hour_ms + 2 * 3_600_000 + 16 * 60_000);
        for _ in 0..30 {
            if store.counts().unwrap().assets >= 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(store.counts().unwrap().assets, 4);

        // Verify stored asset kind, mime, and camera metadata.
        let outbox = store.fetch_pending_outbox("asset", 10).unwrap();
        assert_eq!(outbox.len(), 4);
        let first = store.load_asset(&outbox[0].entity_id).unwrap().unwrap();
        assert_eq!(first.kind, "photo");
        assert_eq!(first.mime_type, "image/jpeg");
        assert_eq!(first.metadata.as_ref().unwrap()["source"], "webcam");
        assert_eq!(first.metadata.as_ref().unwrap()["trigger"], "hourly");
    }
}
