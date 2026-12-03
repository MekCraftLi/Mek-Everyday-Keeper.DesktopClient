use crate::core::model::CapturedFrame;
use crate::core::ports::ScreenCapturer;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Mutex, Once};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
    DXGI_MODE_ROTATION_ROTATE90,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SetProcessDPIAware, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

static DPI_INIT: Once = Once::new();

fn ensure_dpi_aware() {
    DPI_INIT.call_once(|| unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDPIAware();
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenRotation {
    Identity,
    Rotate90,
    Rotate180,
    Rotate270,
}

impl From<DXGI_MODE_ROTATION> for ScreenRotation {
    fn from(r: DXGI_MODE_ROTATION) -> Self {
        if r == DXGI_MODE_ROTATION_ROTATE90 {
            Self::Rotate90
        } else if r == DXGI_MODE_ROTATION_ROTATE180 {
            Self::Rotate180
        } else if r == DXGI_MODE_ROTATION_ROTATE270 {
            Self::Rotate270
        } else {
            Self::Identity
        }
    }
}

struct OutputRegion {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct DxgiOutputState {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    rect: RECT,
    rotation: ScreenRotation,
    cached: Option<OutputRegion>,
}

// WindowsScreenCapturer captures the full virtual desktop across ALL attached monitors
// via DXGI Desktop Duplication, automatically applies each output's DXGI_MODE_ROTATION
// (so upside-down / portrait monitors are upright), caches static outputs on WAIT_TIMEOUT,
// and falls back to virtual-screen Win32 GDI BitBlt when needed.
pub struct WindowsScreenCapturer {
    outputs: Mutex<Option<Vec<DxgiOutputState>>>,
}

unsafe impl Send for WindowsScreenCapturer {}
unsafe impl Sync for WindowsScreenCapturer {}

impl Default for WindowsScreenCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsScreenCapturer {
    pub fn new() -> Self {
        ensure_dpi_aware();
        Self {
            outputs: Mutex::new(None),
        }
    }

    fn init_all_dxgi_outputs() -> Result<Vec<DxgiOutputState>, String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {}", e))?;

            let mut states = Vec::new();
            let mut adapter_idx = 0u32;

            loop {
                let adapter1 = match factory.EnumAdapters1(adapter_idx) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                adapter_idx += 1;

                let adapter: IDXGIAdapter = match adapter1.cast() {
                    Ok(a) => a,
                    Err(_) => continue,
                };

                let mut attached_outputs = Vec::new();
                let mut out_idx = 0u32;
                loop {
                    let output = match adapter.EnumOutputs(out_idx) {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(_) => break,
                    };
                    out_idx += 1;
                    if let Ok(desc) = output.GetDesc() {
                        if desc.AttachedToDesktop.as_bool() {
                            attached_outputs.push((
                                output,
                                desc.DesktopCoordinates,
                                ScreenRotation::from(desc.Rotation),
                            ));
                        }
                    }
                }

                if attached_outputs.is_empty() {
                    continue;
                }

                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                if D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .is_err()
                {
                    continue;
                }
                let (Some(device), Some(context)) = (device, context) else {
                    continue;
                };

                for (output, rect, rotation) in attached_outputs {
                    let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                        continue;
                    };
                    if let Ok(duplication) = output1.DuplicateOutput(&device) {
                        states.push(DxgiOutputState {
                            device: device.clone(),
                            context: context.clone(),
                            duplication,
                            rect,
                            rotation,
                            cached: None,
                        });
                    }
                }
            }

            if states.is_empty() {
                return Err("no attached DXGI outputs found".to_string());
            }
            Ok(states)
        }
    }

    fn capture_dxgi_all(&self) -> Result<CapturedFrame, String> {
        let mut guard = self.outputs.lock().map_err(|e| e.to_string())?;
        if guard.is_none() {
            *guard = Some(Self::init_all_dxgi_outputs()?);
        }

        let outputs = guard.as_mut().unwrap();
        let mut regions = Vec::with_capacity(outputs.len());
        let mut need_reset = false;

        for out in outputs.iter_mut() {
            match capture_single_dxgi_output(out) {
                Ok(region) => regions.push(region),
                Err(OutputCaptureError::AccessLost) => {
                    need_reset = true;
                    break;
                }
                Err(OutputCaptureError::WaitTimeout) => {
                    if let Some(prev) = &out.cached {
                        regions.push(OutputRegion {
                            left: prev.left,
                            top: prev.top,
                            width: prev.width,
                            height: prev.height,
                            rgba: prev.rgba.clone(),
                        });
                    } else {
                        let region = capture_gdi_rect(
                            out.rect.left,
                            out.rect.top,
                            out.rect.right - out.rect.left,
                            out.rect.bottom - out.rect.top,
                        )?;
                        out.cached = Some(OutputRegion {
                            left: region.left,
                            top: region.top,
                            width: region.width,
                            height: region.height,
                            rgba: region.rgba.clone(),
                        });
                        regions.push(region);
                    }
                }
                Err(OutputCaptureError::Fatal(msg)) => {
                    return Err(msg);
                }
            }
        }

        if need_reset {
            *guard = None;
            return Err("dxgi access lost (reinitializing)".to_string());
        }

        stitch_outputs(&regions)
    }

    fn capture_gdi_virtual_screen() -> Result<CapturedFrame, String> {
        ensure_dpi_aware();
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            let region = capture_gdi_rect(vx, vy, vw, vh)?;
            Ok(CapturedFrame {
                width: region.width,
                height: region.height,
                rgba: region.rgba,
            })
        }
    }
}

enum OutputCaptureError {
    AccessLost,
    WaitTimeout,
    Fatal(String),
}

/// Rotates an unrotated DXGI framebuffer into upright desktop orientation.
fn rotate_rgba(rot: ScreenRotation, src_w: u32, src_h: u32, src: Vec<u8>) -> (u32, u32, Vec<u8>) {
    let sw = src_w as usize;
    let sh = src_h as usize;
    match rot {
        ScreenRotation::Identity => (src_w, src_h, src),
        ScreenRotation::Rotate180 => {
            let mut dst = vec![0u8; sw * sh * 4];
            for y in 0..sh {
                let sy = sh - 1 - y;
                for x in 0..sw {
                    let sx = sw - 1 - x;
                    let si = (sy * sw + sx) * 4;
                    let di = (y * sw + x) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            (src_w, src_h, dst)
        }
        ScreenRotation::Rotate90 => {
            // 90 deg clockwise: dst(x, y) comes from src(y, sh - 1 - x)
            let dw = sh;
            let dh = sw;
            let mut dst = vec![0u8; dw * dh * 4];
            for y in 0..dh {
                for x in 0..dw {
                    let sx = y;
                    let sy = sh - 1 - x;
                    let si = (sy * sw + sx) * 4;
                    let di = (y * dw + x) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            (dw as u32, dh as u32, dst)
        }
        ScreenRotation::Rotate270 => {
            // 270 deg clockwise (90 deg CCW): dst(x, y) comes from src(sw - 1 - y, x)
            let dw = sh;
            let dh = sw;
            let mut dst = vec![0u8; dw * dh * 4];
            for y in 0..dh {
                for x in 0..dw {
                    let sx = sw - 1 - y;
                    let sy = x;
                    let si = (sy * sw + sx) * 4;
                    let di = (y * dw + x) * 4;
                    dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
            (dw as u32, dh as u32, dst)
        }
    }
}

unsafe fn read_dxgi_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    rect: RECT,
    rotation: ScreenRotation,
) -> Result<OutputRegion, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    tex.GetDesc(&mut desc);

    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;

    let mut staging: Option<ID3D11Texture2D> = None;
    device
        .CreateTexture2D(&staging_desc, None, Some(&mut staging))
        .map_err(|e| format!("CreateTexture2D staging: {}", e))?;
    let staging = staging.ok_or("no staging texture")?;
    context.CopyResource(&staging, tex);

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    context
        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .map_err(|e| format!("Map staging: {}", e))?;

    let w = desc.Width as usize;
    let h = desc.Height as usize;
    let pitch = mapped.RowPitch as usize;
    let mut rgba = vec![0u8; w * h * 4];
    let src_base = mapped.pData as *const u8;
    for y in 0..h {
        let row = std::slice::from_raw_parts(src_base.add(y * pitch), w * 4);
        let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let i = x * 4;
            dst_row[i] = row[i + 2];
            dst_row[i + 1] = row[i + 1];
            dst_row[i + 2] = row[i];
            dst_row[i + 3] = 255;
        }
    }
    context.Unmap(&staging, 0);

    let (rot_w, rot_h, rot_rgba) = rotate_rgba(rotation, desc.Width, desc.Height, rgba);

    Ok(OutputRegion {
        left: rect.left,
        top: rect.top,
        width: rot_w,
        height: rot_h,
        rgba: rot_rgba,
    })
}

fn capture_single_dxgi_output(out: &mut DxgiOutputState) -> Result<OutputRegion, OutputCaptureError> {
    unsafe {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource = None;
        let timeout_ms = if out.cached.is_some() { 50 } else { 200 };
        let res = out
            .duplication
            .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource);

        if let Err(err) = res {
            if err.code() == DXGI_ERROR_ACCESS_LOST {
                return Err(OutputCaptureError::AccessLost);
            }
            if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Err(OutputCaptureError::WaitTimeout);
            }
            return Err(OutputCaptureError::Fatal(format!("AcquireNextFrame: {}", err)));
        }

        let copy_res = (|| -> Result<OutputRegion, String> {
            let resource = desktop_resource.ok_or("missing desktop resource")?;
            let tex: ID3D11Texture2D = resource
                .cast()
                .map_err(|e| format!("cast ID3D11Texture2D: {}", e))?;
            read_dxgi_texture(&out.device, &out.context, &tex, out.rect, out.rotation)
        })();

        let _ = out.duplication.ReleaseFrame();

        match copy_res {
            Ok(region) => {
                out.cached = Some(OutputRegion {
                    left: region.left,
                    top: region.top,
                    width: region.width,
                    height: region.height,
                    rgba: region.rgba.clone(),
                });
                Ok(region)
            }
            Err(e) => Err(OutputCaptureError::Fatal(e)),
        }
    }
}

fn capture_gdi_rect(x: i32, y: i32, width: i32, height: i32) -> Result<OutputRegion, String> {
    if width <= 0 || height <= 0 {
        return Err("invalid screen metrics".to_string());
    }
    unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return Err("GetDC failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));

        let blt_res = BitBlt(mem_dc, 0, 0, width, height, screen_dc, x, y, SRCCOPY);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
        let lines = if blt_res.is_ok() {
            GetDIBits(
                mem_dc,
                bitmap,
                0,
                height as u32,
                Some(bgra.as_mut_ptr() as *mut c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);

        if lines == 0 {
            return Err("GDI BitBlt/GetDIBits failed".to_string());
        }

        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }

        Ok(OutputRegion {
            left: x,
            top: y,
            width: width as u32,
            height: height as u32,
            rgba: bgra,
        })
    }
}

fn stitch_outputs(regions: &[OutputRegion]) -> Result<CapturedFrame, String> {
    if regions.is_empty() {
        return Err("no display regions captured".to_string());
    }
    if regions.len() == 1 {
        return Ok(CapturedFrame {
            width: regions[0].width,
            height: regions[0].height,
            rgba: regions[0].rgba.clone(),
        });
    }

    let min_x = regions.iter().map(|r| r.left).min().unwrap();
    let min_y = regions.iter().map(|r| r.top).min().unwrap();
    let max_x = regions.iter().map(|r| r.left + r.width as i32).max().unwrap();
    let max_y = regions.iter().map(|r| r.top + r.height as i32).max().unwrap();

    let total_w = (max_x - min_x).max(1) as usize;
    let total_h = (max_y - min_y).max(1) as usize;
    let mut canvas = vec![0u8; total_w * total_h * 4];
    for px in canvas.chunks_exact_mut(4) {
        px[3] = 255;
    }

    for r in regions {
        let ox = (r.left - min_x) as usize;
        let oy = (r.top - min_y) as usize;
        let rw = r.width as usize;
        let rh = r.height as usize;
        for row in 0..rh {
            let src_start = row * rw * 4;
            let src_end = src_start + rw * 4;
            let dst_start = ((oy + row) * total_w + ox) * 4;
            let dst_end = dst_start + rw * 4;
            canvas[dst_start..dst_end].copy_from_slice(&r.rgba[src_start..src_end]);
        }
    }

    Ok(CapturedFrame {
        width: total_w as u32,
        height: total_h as u32,
        rgba: canvas,
    })
}

impl ScreenCapturer for WindowsScreenCapturer {
    fn capture_primary(&self) -> Result<CapturedFrame, String> {
        match self.capture_dxgi_all() {
            Ok(frame) => Ok(frame),
            Err(_) => Self::capture_gdi_virtual_screen(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_180_and_90_correctly() {
        // 2x2 image: [R, G; B, W]
        let src = vec![
            255, 0, 0, 255, 0, 255, 0, 255, // row 0
            0, 0, 255, 255, 255, 255, 255, 255, // row 1
        ];
        let (w180, h180, r180) = rotate_rgba(ScreenRotation::Rotate180, 2, 2, src.clone());
        assert_eq!((w180, h180), (2, 2));
        // Expected 180: [W, B; G, R]
        assert_eq!(&r180[0..4], &[255, 255, 255, 255]);
        assert_eq!(&r180[12..16], &[255, 0, 0, 255]);

        let (w90, h90, r90) = rotate_rgba(ScreenRotation::Rotate90, 2, 2, src);
        assert_eq!((w90, h90), (2, 2));
        // Expected 90 CW: [B, R; W, G]
        assert_eq!(&r90[0..4], &[0, 0, 255, 255]);
        assert_eq!(&r90[4..8], &[255, 0, 0, 255]);
    }

    #[test]
    fn stitches_multi_monitor_with_negative_coordinates() {
        let left_mon = OutputRegion {
            left: -4,
            top: 1,
            width: 4,
            height: 2,
            rgba: [255, 0, 0, 255].repeat(8),
        };
        let right_mon = OutputRegion {
            left: 0,
            top: 0,
            width: 6,
            height: 4,
            rgba: [0, 0, 255, 255].repeat(24),
        };

        let stitched = stitch_outputs(&[left_mon, right_mon]).unwrap();
        assert_eq!(stitched.width, 10);
        assert_eq!(stitched.height, 4);
        assert_eq!(&stitched.rgba[0..4], &[0, 0, 0, 255]);
        let p_left = (1 * 10 + 0) * 4;
        assert_eq!(&stitched.rgba[p_left..p_left + 4], &[255, 0, 0, 255]);
        let p_right = (0 * 10 + 4) * 4;
        assert_eq!(&stitched.rgba[p_right..p_right + 4], &[0, 0, 255, 255]);
    }
}
