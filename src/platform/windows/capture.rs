use crate::core::model::CapturedFrame;
use crate::core::ports::ScreenCapturer;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::Mutex;
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

struct DxgiState {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
}

// WindowsScreenCapturer prefers DXGI Desktop Duplication (low CPU, GPU-backed)
// and transparently falls back to Win32 GDI BitBlt if DXGI is unavailable (e.g. RDP/headless).
pub struct WindowsScreenCapturer {
    dxgi: Mutex<Option<DxgiState>>,
}

// Safety: DxgiState COM interfaces are guarded by a Mutex so only one thread uses them at a time.
unsafe impl Send for WindowsScreenCapturer {}
unsafe impl Sync for WindowsScreenCapturer {}

impl Default for WindowsScreenCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsScreenCapturer {
    pub fn new() -> Self {
        Self {
            dxgi: Mutex::new(None),
        }
    }

    fn init_dxgi() -> Result<DxgiState, String> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {}", e))?;

            let device = device.ok_or("no D3D11 device")?;
            let context = context.ok_or("no D3D11 context")?;
            let dxgi_device: IDXGIDevice = device.cast().map_err(|e| format!("cast IDXGIDevice: {}", e))?;
            let adapter: IDXGIAdapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("GetAdapter: {}", e))?;
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs(0): {}", e))?;
            let output1: IDXGIOutput1 = output.cast().map_err(|e| format!("cast IDXGIOutput1: {}", e))?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput: {}", e))?;

            Ok(DxgiState {
                device,
                context,
                duplication,
            })
        }
    }

    fn capture_dxgi(&self) -> Result<CapturedFrame, String> {
        let mut guard = self.dxgi.lock().map_err(|e| e.to_string())?;
        if guard.is_none() {
            *guard = Some(Self::init_dxgi()?);
        }

        let state = guard.as_ref().unwrap();
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource = None;
            let res = state
                .duplication
                .AcquireNextFrame(250, &mut frame_info, &mut desktop_resource);
            if let Err(err) = res {
                if err.code() == DXGI_ERROR_ACCESS_LOST {
                    *guard = None;
                }
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Err("dxgi timeout (no new frame)".to_string());
                }
                return Err(format!("AcquireNextFrame: {}", err));
            }

            let copy_res = (|| -> Result<CapturedFrame, String> {
                let resource = desktop_resource.ok_or("missing desktop resource")?;
                let tex: ID3D11Texture2D = resource
                    .cast()
                    .map_err(|e| format!("cast ID3D11Texture2D: {}", e))?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);

                let mut staging_desc = desc;
                staging_desc.Usage = D3D11_USAGE_STAGING;
                staging_desc.BindFlags = 0;
                staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                staging_desc.MiscFlags = 0;

                let mut staging: Option<ID3D11Texture2D> = None;
                state
                    .device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .map_err(|e| format!("CreateTexture2D staging: {}", e))?;
                let staging = staging.ok_or("no staging texture")?;
                state.context.CopyResource(&staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                state
                    .context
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
                        // DXGI BGRA -> RGBA
                        dst_row[i] = row[i + 2];
                        dst_row[i + 1] = row[i + 1];
                        dst_row[i + 2] = row[i];
                        dst_row[i + 3] = 255;
                    }
                }
                state.context.Unmap(&staging, 0);

                Ok(CapturedFrame {
                    width: desc.Width,
                    height: desc.Height,
                    rgba,
                })
            })();

            let _ = state.duplication.ReleaseFrame();
            copy_res
        }
    }

    fn capture_gdi() -> Result<CapturedFrame, String> {
        unsafe {
            let width = GetSystemMetrics(SM_CXSCREEN);
            let height = GetSystemMetrics(SM_CYSCREEN);
            if width <= 0 || height <= 0 {
                return Err("invalid screen metrics".to_string());
            }

            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err("GetDC failed".to_string());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
            let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));

            let blt_res = BitBlt(mem_dc, 0, 0, width, height, screen_dc, 0, 0, SRCCOPY);

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down DIB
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
                px.swap(0, 2); // BGRA -> RGBA
                px[3] = 255;
            }

            Ok(CapturedFrame {
                width: width as u32,
                height: height as u32,
                rgba: bgra,
            })
        }
    }
}

impl ScreenCapturer for WindowsScreenCapturer {
    fn capture_primary(&self) -> Result<CapturedFrame, String> {
        match self.capture_dxgi() {
            Ok(frame) => Ok(frame),
            Err(_) => Self::capture_gdi(),
        }
    }
}
