pub mod metrics;
#[cfg(windows)]
pub mod windows;

use crate::core::model::ForegroundSnapshot;
use crate::core::ports::{IdleAudioDetector, MetricSampler, ScreenCapturer, WindowProvider};
use std::sync::mpsc::Receiver;

pub struct NativePlatform {
    pub window_provider: Box<dyn WindowProvider>,
    pub idle_detector: Box<dyn IdleAudioDetector>,
    pub capturer: Option<Box<dyn ScreenCapturer>>,
    pub metric_sampler: Option<Box<dyn MetricSampler>>,
    pub hook_rx: Option<Receiver<ForegroundSnapshot>>,
}

#[cfg(windows)]
pub fn init_native_platform() -> NativePlatform {
    let (provider, hook_rx) = windows::window_hook::start_window_hook();
    NativePlatform {
        window_provider: Box::new(provider),
        idle_detector: Box::new(windows::idle_audio::WindowsIdleAudioDetector),
        capturer: Some(Box::new(windows::capture::WindowsScreenCapturer::new())),
        metric_sampler: Some(Box::new(metrics::SysinfoMetricSampler::new())),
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
        metric_sampler: Some(Box::new(metrics::SysinfoMetricSampler::new())),
        hook_rx: None,
    }
}
