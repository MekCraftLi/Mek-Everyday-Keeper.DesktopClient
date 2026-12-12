use crate::core::model::{
    CameraInfo, CapturedCameraFrame, CapturedFrame, ForegroundSnapshot, MetricSample,
};

/// OS-abstracted foreground window observer.
pub trait WindowProvider: Send + Sync {
    fn current_foreground(&self) -> Result<Option<ForegroundSnapshot>, String>;
}

/// OS-abstracted idle and active audio/meeting detector.
pub trait IdleAudioDetector: Send + Sync {
    /// Returns seconds since last keyboard/mouse input.
    fn system_idle_sec(&self) -> Result<u64, String>;
    /// Returns true if an active audio/microphone/meeting session should suppress idle detection.
    fn is_in_meeting_or_media(&self) -> Result<bool, String>;
    /// Returns true if the desktop session is locked.
    fn is_session_locked(&self) -> Result<bool, String>;
}

/// OS-abstracted screen capture backend (DXGI Desktop Duplication + GDI fallback on Windows).
pub trait ScreenCapturer: Send + Sync {
    fn capture_primary(&self) -> Result<CapturedFrame, String>;
}

/// OS-abstracted periodic system metrics sampler (CPU, RAM, network Rx/Tx).
pub trait MetricSampler: Send + Sync {
    fn sample(&self, device_id: &str, ts_ms: i64) -> Result<Vec<MetricSample>, String>;
}

/// OS-abstracted executable icon extractor (returns PNG bytes).
pub trait AppIconExtractor: Send + Sync {
    fn extract_png(&self, exe_path: &str) -> Option<Vec<u8>>;
}

/// OS-abstracted multi-camera discovery & single-frame capture backend.
pub trait WebcamCapturer: Send + Sync {
    /// Lists all currently attached video capture devices.
    fn list_cameras(&self) -> Result<Vec<CameraInfo>, String>;
    /// Discovers all available cameras and captures one frame from each usable device.
    fn capture_all(&self) -> Vec<Result<CapturedCameraFrame, String>>;
}
