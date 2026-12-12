pub mod metrics;
#[cfg(windows)]
pub mod windows;

use crate::control::server::CollectorControlState;
use crate::core::engine::AwayEvent;
use crate::core::model::ForegroundSnapshot;
use crate::core::ports::{
    AppIconExtractor, IdleAudioDetector, MetricSampler, ScreenCapturer, WebcamCapturer,
    WindowProvider,
};
use crate::storage::sqlite::LocalStore;
use crate::sync::worker::SyncWorker;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

pub struct NativePlatform {
    pub window_provider: Box<dyn WindowProvider>,
    pub idle_detector: Box<dyn IdleAudioDetector>,
    pub capturer: Option<Box<dyn ScreenCapturer>>,
    pub webcam_capturer: Option<Arc<dyn WebcamCapturer>>,
    pub metric_sampler: Option<Box<dyn MetricSampler>>,
    pub icon_extractor: Option<Box<dyn AppIconExtractor>>,
    pub hook_rx: Option<Receiver<ForegroundSnapshot>>,
}

#[cfg(windows)]
pub fn init_native_platform() -> NativePlatform {
    let (provider, hook_rx) = windows::window_hook::start_window_hook();
    NativePlatform {
        window_provider: Box::new(provider),
        idle_detector: Box::new(windows::idle_audio::WindowsIdleAudioDetector),
        capturer: Some(Box::new(windows::capture::WindowsScreenCapturer::new())),
        webcam_capturer: Some(Arc::new(windows::webcam::WindowsWebcamCapturer)),
        metric_sampler: Some(Box::new(metrics::SysinfoMetricSampler::new())),
        icon_extractor: Some(Box::new(windows::icon::WindowsAppIconExtractor)),
        hook_rx: Some(hook_rx),
    }
}

#[cfg(not(windows))]
pub fn init_native_platform() -> NativePlatform {
    struct NoopWindow;
    impl WindowProvider for NoopWindow {
        fn current_foreground(&self) -> Result<Option<ForegroundSnapshot>, String> {
            Ok(None)
        }
    }
    struct NoopIdle;
    impl IdleAudioDetector for NoopIdle {
        fn system_idle_sec(&self) -> Result<u64, String> { Ok(0) }
        fn is_in_meeting_or_media(&self) -> Result<bool, String> { Ok(false) }
        fn is_session_locked(&self) -> Result<bool, String> { Ok(false) }
    }

    NativePlatform {
        window_provider: Box::new(NoopWindow),
        idle_detector: Box::new(NoopIdle),
        capturer: None,
        webcam_capturer: None,
        metric_sampler: Some(Box::new(metrics::SysinfoMetricSampler::new())),
        icon_extractor: None,
        hook_rx: None,
    }
}

#[cfg(windows)]
pub fn start_desktop_ui(
    enable_tray: bool,
    enable_away_prompt: bool,
    away_rx: Option<Receiver<AwayEvent>>,
    control: Arc<CollectorControlState>,
    store: Arc<LocalStore>,
    sync_worker: Arc<SyncWorker>,
    web_url: String,
) {
    if enable_tray {
        let _ = windows::tray::spawn_tray_thread(control, sync_worker.clone(), web_url);
    }
    if enable_away_prompt {
        if let Some(rx) = away_rx {
            let _ = windows::tray::spawn_away_prompt_listener(rx, store, sync_worker);
        }
    }
}

#[cfg(not(windows))]
pub fn start_desktop_ui(
    _enable_tray: bool,
    _enable_away_prompt: bool,
    _away_rx: Option<Receiver<AwayEvent>>,
    _control: Arc<CollectorControlState>,
    _store: Arc<LocalStore>,
    _sync_worker: Arc<SyncWorker>,
    _web_url: String,
) {
}

#[cfg(windows)]
pub fn handle_autostart_cmd(args: &[String]) -> Result<String, String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "enable" => {
            let exe = std::env::current_exe()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string();
            let cfg = args
                .windows(2)
                .find(|w| w[0] == "--config")
                .map(|w| w[1].clone())
                .unwrap_or_else(|| "config.local.toml".to_string());
            let abs_cfg = std::fs::canonicalize(&cfg)
                .map(|p| p.to_string_lossy().trim_start_matches(r"\\?\").to_string())
                .unwrap_or(cfg);
            let cmd = windows::autostart::enable_autostart(&exe, &abs_cfg)?;
            Ok(serde_json::json!({"autostart": "enabled", "command": cmd}).to_string())
        }
        "disable" => {
            windows::autostart::disable_autostart()?;
            Ok(serde_json::json!({"autostart": "disabled"}).to_string())
        }
        "status" => {
            let cmd = windows::autostart::query_autostart()?;
            Ok(serde_json::json!({"enabled": cmd.is_some(), "command": cmd}).to_string())
        }
        other => Err(format!("usage: keeper-agent autostart enable|disable|status (got {:?})", other)),
    }
}

#[cfg(not(windows))]
pub fn handle_autostart_cmd(_args: &[String]) -> Result<String, String> {
    Err("autostart registry is only supported on Windows".to_string())
}
