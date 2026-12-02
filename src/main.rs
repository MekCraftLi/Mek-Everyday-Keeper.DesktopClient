use keeper_agent::config::Config;
use keeper_agent::control::server::{spawn_local_control_server, CollectorControlState};
use keeper_agent::storage::sqlite::LocalStore;
use keeper_agent::sync::worker::SyncWorker;
use keeper_agent::{target_os, AGENT_NAME, VERSION};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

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
        "sync" => call_local(&control_url, "POST", "/api/v1/sync/now", None),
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

fn run_daemon(args: &[String]) -> Result<String, String> {
    let cfg_path = args
        .windows(2)
        .find(|w| w[0] == "--config")
        .map(|w| w[1].clone())
        .unwrap_or_else(|| "config.local.toml".to_string());
    let cfg = Config::load_file(&cfg_path)?;
    let store = Arc::new(LocalStore::open(&cfg.storage.db_path, &cfg.storage.assets_dir)?);
    let sync_worker = Arc::new(SyncWorker::new(cfg.device.clone(), cfg.server.clone(), store.clone()));
    let control = Arc::new(CollectorControlState::default());

    let _ctl_handle = spawn_local_control_server(
        cfg.local_control.listen.clone(),
        store,
        sync_worker.clone(),
        control.clone(),
    )?;

    eprintln!(
        "{} v{} daemon started (local control on {})",
        AGENT_NAME, VERSION, cfg.local_control.listen
    );
    let interval = Duration::from_secs(cfg.server.sync_interval_sec.max(5));
    while !control.stop_flag.load(Ordering::Relaxed) {
        std::thread::sleep(interval);
        let report = sync_worker.sync_once();
        if !report.errors.is_empty() {
            eprintln!("sync warnings: {:?}", report.errors);
        }
    }
    Ok(String::new())
}
