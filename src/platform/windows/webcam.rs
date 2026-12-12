use crate::core::model::{CameraInfo, CapturedCameraFrame, CapturedFrame};
use crate::core::ports::WebcamCapturer;
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaSource, IMFMediaType,
    IMFSample, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video, MFShutdown,
    MFStartup, MFVideoFormat_RGB32, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_VERSION,
    MFSTARTUP_LITE,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

const FIRST_VIDEO_STREAM: u32 = 0xFFFF_FFFC; // MF_SOURCE_READER_FIRST_VIDEO_STREAM
const WARMUP_TARGET_FRAMES: u32 = 10;
const WARMUP_MIN_FRAMES: u32 = 6;
const WARMUP_MIN_MS: u64 = 600;
const MAX_READ_ATTEMPTS: u32 = 40;
const CAMERA_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn enter() -> Result<Self, String> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .map_err(|e| format!("MFStartup failed: {}", e))?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

struct SourceShutdownGuard<'a>(&'a IMFMediaSource);

impl Drop for SourceShutdownGuard<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Shutdown() };
    }
}

struct EnumDevicesGuard {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl EnumDevicesGuard {
    fn slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.count) }
        }
    }
}

impl Drop for EnumDevicesGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                for i in 0..self.count {
                    std::ptr::drop_in_place(self.ptr.add(i));
                }
                CoTaskMemFree(Some(self.ptr as *const c_void));
            }
        }
    }
}

fn get_attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut pwstr = PWSTR::null();
    let mut len: u32 = 0;
    let res = unsafe { attrs.GetAllocatedString(key, &mut pwstr, &mut len) };
    if res.is_err() || pwstr.is_null() {
        return None;
    }
    let s = unsafe { pwstr.to_string().ok() };
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    s
}

fn enum_video_activates() -> Result<EnumDevicesGuard, String> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 1) }
        .map_err(|e| format!("MFCreateAttributes failed: {}", e))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
    unsafe {
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(|e| format!("SetGUID VIDCAP failed: {}", e))?;

    let mut devices_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    unsafe { MFEnumDeviceSources(&attrs, &mut devices_ptr, &mut count) }
        .map_err(|e| format!("MFEnumDeviceSources failed: {}", e))?;

    Ok(EnumDevicesGuard {
        ptr: devices_ptr,
        count: count as usize,
    })
}

fn activate_info(activate: &IMFActivate, idx: usize) -> CameraInfo {
    let attrs: IMFAttributes = activate.clone().into();
    let name = get_attr_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("Camera {}", idx + 1));
    let id = get_attr_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("camera-{}", idx));
    CameraInfo { id, name }
}

fn decode_rgb32_sample(
    sample: &IMFSample,
    width: u32,
    height: u32,
    default_stride: i32,
) -> Result<CapturedFrame, String> {
    let buffer: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| format!("ConvertToContiguousBuffer: {}", e))?;
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let mut rgba = vec![0u8; w * h * 4];

    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scanline0: *mut u8 = std::ptr::null_mut();
        let mut pitch: i32 = 0;
        if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() && !scanline0.is_null() {
            for y in 0..h {
                let src_row = unsafe { scanline0.offset((y as isize) * (pitch as isize)) };
                let src = unsafe { std::slice::from_raw_parts(src_row, row_bytes) };
                let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                for x in 0..w {
                    let i = x * 4;
                    dst[i] = src[i + 2]; // R
                    dst[i + 1] = src[i + 1]; // G
                    dst[i + 2] = src[i]; // B
                    dst[i + 3] = 255; // A
                }
            }
            let _ = unsafe { buf2d.Unlock2D() };
            return Ok(CapturedFrame { width, height, rgba });
        }
    }

    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut cur_len: u32 = 0;
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
        .map_err(|e| format!("IMFMediaBuffer::Lock: {}", e))?;
    let abs_stride = default_stride.unsigned_abs() as usize;
    let stride = if abs_stride >= row_bytes {
        abs_stride
    } else {
        row_bytes
    };
    let needed = stride * h;
    let result = if ptr.is_null() || (cur_len as usize) < needed {
        Err(format!(
            "camera buffer too small: got {} bytes, expected >= {}",
            cur_len, needed
        ))
    } else {
        let bottom_up = default_stride < 0;
        let data = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
        for y in 0..h {
            let src_y = if bottom_up { h - 1 - y } else { y };
            let src = &data[src_y * stride..src_y * stride + row_bytes];
            let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
            for x in 0..w {
                let i = x * 4;
                dst[i] = src[i + 2]; // R
                dst[i + 1] = src[i + 1]; // G
                dst[i + 2] = src[i]; // B
                dst[i + 3] = 255; // A
            }
        }
        Ok(CapturedFrame { width, height, rgba })
    };
    let _ = unsafe { buffer.Unlock() };
    result
}

fn mean_luma(frame: &CapturedFrame) -> f32 {
    if frame.rgba.is_empty() {
        return 0.0;
    }
    let step = (frame.rgba.len() / 4 / 2048).max(1);
    let mut sum = 0u64;
    let mut count = 0u64;
    let mut px = 0usize;
    let total_px = frame.rgba.len() / 4;
    while px < total_px {
        let i = px * 4;
        let r = frame.rgba[i] as u64;
        let g = frame.rgba[i + 1] as u64;
        let b = frame.rgba[i + 2] as u64;
        sum += (r * 30 + g * 59 + b * 11) / 100;
        count += 1;
        px += step;
    }
    if count == 0 {
        0.0
    } else {
        (sum as f32) / (count as f32)
    }
}

fn capture_single_camera(
    activate: &IMFActivate,
    info: &CameraInfo,
) -> Result<CapturedCameraFrame, String> {
    let source: IMFMediaSource = unsafe { activate.ActivateObject() }
        .map_err(|e| format!("camera {:?} ActivateObject: {}", info.name, e))?;
    let _shutdown_guard = SourceShutdownGuard(&source);

    let mut reader_attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut reader_attrs, 1) }
        .map_err(|e| format!("camera {:?} reader attrs: {}", info.name, e))?;
    let reader_attrs = reader_attrs.ok_or_else(|| "reader attrs null".to_string())?;
    unsafe { reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }
        .map_err(|e| format!("camera {:?} enable video processing: {}", info.name, e))?;

    let reader: IMFSourceReader =
        unsafe { MFCreateSourceReaderFromMediaSource(&source, &reader_attrs) }
            .map_err(|e| format!("camera {:?} CreateSourceReader: {}", info.name, e))?;

    let out_type: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|e| format!("camera {:?} CreateMediaType: {}", info.name, e))?;
    unsafe {
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("set major type: {}", e))?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("set RGB32 subtype: {}", e))?;
        reader
            .SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &out_type)
            .map_err(|e| format!("camera {:?} SetCurrentMediaType(RGB32): {}", info.name, e))?;
    }

    let actual_type = unsafe { reader.GetCurrentMediaType(FIRST_VIDEO_STREAM) }
        .map_err(|e| format!("camera {:?} GetCurrentMediaType: {}", info.name, e))?;
    let packed_size = unsafe { actual_type.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| format!("camera {:?} MF_MT_FRAME_SIZE: {}", info.name, e))?;
    let width = (packed_size >> 32) as u32;
    let height = (packed_size & 0xFFFF_FFFF) as u32;
    if width == 0 || height == 0 {
        return Err(format!("camera {:?} invalid frame size {}x{}", info.name, width, height));
    }
    let default_stride = unsafe { actual_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|v| v as i32)
        .unwrap_or((width * 4) as i32);

    let started = Instant::now();
    let mut first_frame_at: Option<Instant> = None;
    let mut valid_frames = 0u32;
    let mut best_frame: Option<CapturedFrame> = None;

    for _ in 0..MAX_READ_ATTEMPTS {
        if started.elapsed() >= CAMERA_CAPTURE_TIMEOUT {
            break;
        }
        let mut actual_stream = 0u32;
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample: Option<IMFSample> = None;

        let res = unsafe {
            reader.ReadSample(
                FIRST_VIDEO_STREAM,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        };
        if let Err(e) = res {
            if best_frame.is_some() {
                break;
            }
            return Err(format!("camera {:?} ReadSample: {}", info.name, e));
        }

        if (flags & (MF_SOURCE_READERF_ERROR.0 as u32)) != 0
            || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0
        {
            break;
        }

        if let Some(s) = sample {
            if let Ok(frame) = decode_rgb32_sample(&s, width, height, default_stride) {
                valid_frames += 1;
                let first_at = *first_frame_at.get_or_insert_with(Instant::now);
                let luma = mean_luma(&frame);
                best_frame = Some(frame);

                if valid_frames >= WARMUP_TARGET_FRAMES {
                    break;
                }
                if valid_frames >= WARMUP_MIN_FRAMES
                    && first_at.elapsed() >= Duration::from_millis(WARMUP_MIN_MS)
                    && luma >= 4.0
                {
                    break;
                }
            }
        }
    }

    let frame = best_frame.ok_or_else(|| {
        format!(
            "camera {:?} yielded no video frame within {}ms",
            info.name,
            CAMERA_CAPTURE_TIMEOUT.as_millis()
        )
    })?;

    Ok(CapturedCameraFrame {
        camera_id: info.id.clone(),
        camera_name: info.name.clone(),
        frame,
    })
}

/// Native Windows Media Foundation multi-camera capturer.
/// Dynamically enumerates all attached video capture devices on every run,
/// warms up each camera briefly for auto-exposure, captures a frame, and shuts down
/// the media source immediately so camera indicator LEDs turn off right away.
pub struct WindowsWebcamCapturer;

impl WebcamCapturer for WindowsWebcamCapturer {
    fn list_cameras(&self) -> Result<Vec<CameraInfo>, String> {
        let _com = ComGuard::enter();
        let _mf = MfGuard::enter()?;
        let guard = enum_video_activates()?;
        let mut out = Vec::new();
        for (idx, item) in guard.slice().iter().enumerate() {
            if let Some(act) = item {
                out.push(activate_info(act, idx));
            }
        }
        Ok(out)
    }

    fn capture_all(&self) -> Vec<Result<CapturedCameraFrame, String>> {
        let _com = ComGuard::enter();
        let _mf = match MfGuard::enter() {
            Ok(g) => g,
            Err(e) => return vec![Err(e)],
        };
        let guard = match enum_video_activates() {
            Ok(g) => g,
            Err(e) => return vec![Err(e)],
        };
        let mut results = Vec::new();
        for (idx, item) in guard.slice().iter().enumerate() {
            let Some(act) = item else {
                continue;
            };
            let info = activate_info(act, idx);
            results.push(capture_single_camera(act, &info));
        }
        results
    }
}
