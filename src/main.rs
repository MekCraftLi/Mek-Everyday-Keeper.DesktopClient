use keeper_agent::config::Config;
use keeper_agent::control::server::{spawn_local_control_server, CollectorControlState};
use keeper_agent::core::dhash::{compute_rgba_dhash, format_dhash};
use keeper_agent::core::engine::CollectorEngine;
use keeper_agent::core::model::now_utc_ms;
use keeper_agent::platform::{handle_autostart_cmd, init_native_platform, start_desktop_ui};
use keeper_agent::storage::sqlite::LocalStore;
use keeper_agent::sync::worker::SyncWorker;
use keeper_agent::{target_os, AGENT_NAME, VERSION};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() <= 1 || args.iter().any(|a| a == "--version" || a == "version") {
        if args.iter().any(|a| a == "--json") {
            println!(
                "{{\"agent\":\"{}\",\"version\":\"{}\",\"os\":\"{}\"}}",
                AGENT_NAME,
                VERSION,
                target_os()
            );
        } else {
            println!("{} v{} ({})", AGENT_NAME, VERSION, target_os());
        }
        return ExitCode::SUCCESS;
    }

    let control_url = std::env::var("KEEPER_LOCAL_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8781".to_string());

    let res = match args[1].as_str() {
        "status" => call_local(&control_url, "GET", "/api/v1/status", None),
        "pause" => {
            let secs = parse_for_seconds(&args[2..]);
            let body = serde_json::json!({ "seconds": secs });
            call_local(&control_url, "POST", "/api/v1/collector/pause", Some(body))
        }
        "resume" => call_local(&control_url, "POST", "/api/v1/collector/resume", None),
        "capture" => call_local(&control_url, "POST", "/api/v1/collector/capture", None),
        "webcam" => call_local(&control_url, "POST", "/api/v1/collector/webcam", None),
        "sync" => call_local(&control_url, "POST", "/api/v1/sync/now", None),
        "autostart" => handle_autostart_cmd(&args[2..]),
        "probe" => run_probe(&args[2..]),
        "daemon" => run_daemon(&args[2..]),
        other => Err(format!("unknown subcommand {:?}", other)),
    };

    match res {
        Ok(out) => {
            if !out.is_empty() {
                println!("{}", out);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {}", e);
            ExitCode::FAILURE
        }
    }
}

/// Runs a one-shot native OS probe (foreground window, idle/audio/lock, screen capture, cameras, system metrics)
/// and prints structured JSON for quick verification on Windows Mek-Host.
fn run_probe(args: &[String]) -> Result<String, String> {
    let platform = init_native_platform();
    let capture_webcam = args.iter().any(|a| a == "--webcam");
    let fg = platform.window_provider.current_foreground().ok().flatten();
    let idle_sec = platform.idle_detector.system_idle_sec().unwrap_or(0);
    let in_meeting = platform.idle_detector.is_in_meeting_or_media().unwrap_or(false);
    let locked = platform.idle_detector.is_session_locked().unwrap_or(false);
    let metrics = platform
        .metric_sampler
        .as_ref()
        .and_then(|s| s.sample("probe", now_utc_ms()).ok())
        .unwrap_or_default();

    let capture_info = match &platform.capturer {
        Some(cap) => {
            let t0 = Instant::now();
            match cap.capture_primary() {
                Ok(frame) => {
                    let dh = format_dhash(compute_rgba_dhash(frame.width, frame.height, &frame.rgba));
                    serde_json::json!({
                        "ok": true,
                        "width": frame.width,
                        "height": frame.height,
                        "dhash": dh,
                        "elapsed_ms": t0.elapsed().as_millis(),
                    })
                }
                Err(e) => serde_json::json!({"ok": false, "error": e}),
            }
        }
        None => serde_json::json!({"ok": false, "error": "no capturer on this OS"}),
    };

    let webcam_info = match &platform.webcam_capturer {
        Some(wc) => {
            let listed = wc.list_cameras();
            let captures = if capture_webcam {
                let t0 = Instant::now();
                let shots: Vec<serde_json::Value> = wc
                    .capture_all()
                    .into_iter()
                    .map(|res| match res {
                        Ok(cam) => {
                            let dh = format_dhash(compute_rgba_dhash(
                                cam.frame.width,
                                cam.frame.height,
                                &cam.frame.rgba,
                            ));
                            serde_json::json!({
                                "ok": true,
                                "camera_name": cam.camera_name,
                                "camera_id": cam.camera_id,
                                "width": cam.frame.width,
                                "height": cam.frame.height,
                                "dhash": dh,
                            })
                        }
                        Err(e) => serde_json::json!({"ok": false, "error": e}),
                    })
                    .collect();
                Some(serde_json::json!({
                    "elapsed_ms": t0.elapsed().as_millis(),
                    "results": shots,
                }))
            } else {
                None
            };
            match listed {
                Ok(cams) => serde_json::json!({
                    "ok": true,
                    "cameras": cams,
                    "capture": captures,
                }),
                Err(e) => serde_json::json!({"ok": false, "error": e, "capture": captures}),
            }
        }
        None => serde_json::json!({"ok": false, "error": "no webcam capturer on this OS"}),
    };

    let out = serde_json::json!({
        "os": target_os(),
        "foreground": fg.map(|f| serde_json::json!({
            "process_name": f.process_name,
            "exe_path": f.exe_path,
            "window_title": f.window_title,
            "domain": f.domain,
            "document": f.document,
        })),
        "idle_sec": idle_sec,
        "in_meeting_or_media": in_meeting,
        "session_locked": locked,
        "capture": capture_info,
        "webcam": webcam_info,
        "metrics": metrics,
    });
    serde_json::to_string_pretty(&out).map_err(|e| e.to_string())
}

fn call_local(base: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> Result<String, String> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let req = match method {
        "GET" => agent.get(&url),
        "POST" => agent.post(&url),
        _ => return Err(format!("unsupported method {}", method)),
    };
    let resp = match body {
        Some(v) => req.send_json(v),
        None => req.call(),
    }
    .map_err(|e| format!("local control {} failed: {}", url, e))?;
    resp.into_string().map_err(|e| e.to_string())
}

fn parse_for_seconds(args: &[String]) -> Option<u64> {
    for i in 0..args.len() {
        if args[i] == "--for" && i + 1 < args.len() {
            let raw = args[i + 1].trim();
            if let Some(m) = raw.strip_suffix('m') {
                return m.parse::<u64>().ok().map(|v| v * 60);
            }
            if let Some(h) = raw.strip_suffix('h') {
                return h.parse::<u64>().ok().map(|v| v * 3600);
            }
            if let Some(s) = raw.strip_suffix('s') {
                return s.parse::<u64>().ok();
            }
            return raw.parse::<u64>().ok();
        }
    }
    None
}

fn parse_duration_arg(args: &[String], flag: &str) -> Option<u64> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .and_then(|w| w[1].parse::<u64>().ok())
}

fn run_daemon(args: &[String]) -> Result<String, String> {
    let cfg_path = args
        .windows(2)
        .find(|w| w[0] == "--config")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| "config.local.toml".to_string());
    let run_for_sec = parse_duration_arg(args, "--run-for-sec");

    let cfg = Config::load_file(&cfg_path)?;
    let store = Arc::new(LocalStore::open(&cfg.storage.db_path, &cfg.storage.assets_dir)?);
    let sync_worker = Arc::new(SyncWorker::new(cfg.device.clone(), cfg.server.clone(), store.clone()));
    let control = Arc::new(CollectorControlState::default());

    let _ctl_handle = spawn_local_control_server(
        cfg.local_control.listen.clone(),
        store.clone(),
        sync_worker.clone(),
        control.clone(),
    )?;

    // Background sync loop (runs independently of 1Hz collector tick).
    let sync_interval = Duration::from_secs(cfg.server.sync_interval_sec.max(5));
    let sync_worker_bg = sync_worker.clone();
    let control_bg = control.clone();
    let sync_handle = thread::spawn(move || {
        let mut elapsed = Duration::ZERO;
        while !control_bg.stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(500));
            elapsed += Duration::from_millis(500);
            if elapsed >= sync_interval {
                elapsed = Duration::ZERO;
                let report = sync_worker_bg.sync_once();
                if !report.errors.is_empty() {
                    eprintln!("sync warnings: {:?}", report.errors);
                }
            }
        }
    });

    let platform = init_native_platform();
    let hook_rx = platform.hook_rx;
    let mut engine = CollectorEngine::new(
        cfg.clone(),
        store.clone(),
        control.clone(),
        platform.window_provider,
        platform.idle_detector,
        platform.capturer,
        platform.metric_sampler,
    )?;
    if let Some(extractor) = platform.icon_extractor {
        engine.set_icon_extractor(extractor);
        let backfilled = engine.backfill_missing_app_icons(now_utc_ms());
        if backfilled > 0 {
            eprintln!("backfilled {} historical app icons", backfilled);
        }
    }
    if let Some(wc) = platform.webcam_capturer {
        engine.set_webcam_capturer(wc);
    }

    let no_tray = args.iter().any(|a| a == "--no-tray");
    let no_away = args.iter().any(|a| a == "--no-away-prompt");
    let (away_tx, away_rx) = std::sync::mpsc::channel();
    if cfg.collector.enable_away_prompt && !no_away {
        engine.set_away_sender(away_tx);
    }

    start_desktop_ui(
        cfg.collector.enable_tray && !no_tray,
        cfg.collector.enable_away_prompt && !no_away,
        Some(away_rx),
        control.clone(),
        store,
        sync_worker.clone(),
        cfg.server.base_url.clone(),
    );

    eprintln!(
        "{} v{} daemon started (os={}, local_control={})",
        AGENT_NAME,
        VERSION,
        target_os(),
        cfg.local_control.listen
    );

    let started = Instant::now();
    while !control.stop_flag.load(Ordering::Relaxed) {
        engine.step(hook_rx.as_ref(), now_utc_ms());
        if let Some(limit) = run_for_sec {
            if started.elapsed() >= Duration::from_secs(limit) {
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }

    engine.flush_current(now_utc_ms());
    let final_report = sync_worker.sync_once();
    control.stop_flag.store(true, Ordering::SeqCst);
    let _ = sync_handle.join();

    serde_json::to_string_pretty(&final_report).map_err(|e| e.to_string())
}
