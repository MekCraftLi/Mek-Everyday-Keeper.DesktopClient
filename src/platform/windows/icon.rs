use crate::core::ports::AppIconExtractor;
use image::{imageops::FilterType, ImageFormat, RgbaImage};
use std::ffi::c_void;
use std::fs;
use std::io::Cursor;
use std::mem::size_of;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, S_FALSE, S_OK};
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    ExtractIconExW, SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

pub struct WindowsAppIconExtractor;

impl AppIconExtractor for WindowsAppIconExtractor {
    fn extract_png(&self, exe_path: &str) -> Option<Vec<u8>> {
        if exe_path.trim().is_empty() {
            return None;
        }
        unsafe { extract_exe_icon_png(exe_path) }.or_else(|| extract_uwp_logo_png(exe_path))
    }
}

struct ComStaGuard(bool);

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

unsafe fn extract_exe_icon_png(exe_path: &str) -> Option<Vec<u8>> {
    let co_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let _com_guard = ComStaGuard(co_hr == S_OK || co_hr == S_FALSE);

    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut shfi = SHFILEINFOW::default();
    let res = SHGetFileInfoW(
        PCWSTR(wide.as_ptr()),
        FILE_FLAGS_AND_ATTRIBUTES(0),
        Some(&mut shfi),
        size_of::<SHFILEINFOW>() as u32,
        SHGFI_ICON | SHGFI_LARGEICON,
    );

    let mut hicon = if res != 0 && !shfi.hIcon.0.is_null() {
        shfi.hIcon
    } else {
        HICON::default()
    };

    if hicon.0.is_null() {
        let mut large = HICON::default();
        let extracted = ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(&mut large), None, 1);
        if extracted > 0 && !large.0.is_null() {
            hicon = large;
        }
    }

    if hicon.0.is_null() {
        return None;
    }

    let mut icon_info = ICONINFO::default();
    if GetIconInfo(hicon, &mut icon_info).is_err() {
        let _ = DestroyIcon(hicon);
        return None;
    }

    let png_opt = hicon_info_to_png(&icon_info);

    if !icon_info.hbmColor.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(icon_info.hbmColor.0));
    }
    if !icon_info.hbmMask.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(icon_info.hbmMask.0));
    }
    let _ = DestroyIcon(hicon);

    png_opt
}

unsafe fn hicon_info_to_png(icon_info: &ICONINFO) -> Option<Vec<u8>> {
    let hdc = GetDC(HWND::default());
    if hdc.is_invalid() {
        return None;
    }

    let res = if !icon_info.hbmColor.0.is_null() {
        extract_color_bitmap_png(hdc, icon_info)
    } else if !icon_info.hbmMask.0.is_null() {
        extract_monochrome_mask_png(hdc, icon_info)
    } else {
        None
    };

    let _ = ReleaseDC(HWND::default(), hdc);
    res
}

unsafe fn extract_color_bitmap_png(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    icon_info: &ICONINFO,
) -> Option<Vec<u8>> {
    let mut bmp = BITMAP::default();
    if GetObjectW(
        HGDIOBJ(icon_info.hbmColor.0),
        size_of::<BITMAP>() as i32,
        Some(&mut bmp as *mut _ as *mut c_void),
    ) == 0
    {
        return None;
    }
    let w = bmp.bmWidth;
    let h = bmp.bmHeight.abs();
    if w <= 0 || h <= 0 || w > 256 || h > 256 {
        return None;
    }

    let mut bmi = top_down_bmi32(w, h);
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    let got = GetDIBits(
        hdc,
        icon_info.hbmColor,
        0,
        h as u32,
        Some(bgra.as_mut_ptr() as *mut c_void),
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if got == 0 {
        return None;
    }

    let mut has_alpha = false;
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2); // BGRA -> RGBA
        if px[3] != 0 {
            has_alpha = true;
        }
    }

    // Legacy 24-bit icons have all-zero alpha channel; reconstruct alpha from hbmMask.
    if !has_alpha && !icon_info.hbmMask.0.is_null() {
        let mut mask_bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let mask_got = GetDIBits(
            hdc,
            icon_info.hbmMask,
            0,
            h as u32,
            Some(mask_bgra.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if mask_got > 0 {
            for (px, mpx) in bgra.chunks_exact_mut(4).zip(mask_bgra.chunks_exact(4)) {
                px[3] = if mpx[0] == 0 { 255 } else { 0 };
            }
        } else {
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    }

    encode_rgba_png(w as u32, h as u32, bgra)
}

unsafe fn extract_monochrome_mask_png(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    icon_info: &ICONINFO,
) -> Option<Vec<u8>> {
    let mut bmp = BITMAP::default();
    if GetObjectW(
        HGDIOBJ(icon_info.hbmMask.0),
        size_of::<BITMAP>() as i32,
        Some(&mut bmp as *mut _ as *mut c_void),
    ) == 0
    {
        return None;
    }
    let w = bmp.bmWidth;
    let total_h = bmp.bmHeight.abs();
    let h = total_h / 2;
    if w <= 0 || h <= 0 || w > 256 || h > 256 {
        return None;
    }

    let mut bmi = top_down_bmi32(w, total_h);
    let mut mask = vec![0u8; (w as usize) * (total_h as usize) * 4];
    let got = GetDIBits(
        hdc,
        icon_info.hbmMask,
        0,
        total_h as u32,
        Some(mask.as_mut_ptr() as *mut c_void),
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if got == 0 {
        return None;
    }

    let half_bytes = (w as usize) * (h as usize) * 4;
    let (and_plane, xor_plane) = mask.split_at(half_bytes);
    let mut rgba = vec![0u8; half_bytes];
    for ((out, a), x) in rgba
        .chunks_exact_mut(4)
        .zip(and_plane.chunks_exact(4))
        .zip(xor_plane.chunks_exact(4))
    {
        if a[0] == 0 {
            let v = if x[0] > 0 { 255 } else { 0 };
            out.copy_from_slice(&[v, v, v, 255]);
        }
    }
    encode_rgba_png(w as u32, h as u32, rgba)
}

fn top_down_bmi32(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn encode_rgba_png(w: u32, h: u32, rgba: Vec<u8>) -> Option<Vec<u8>> {
    let img = RgbaImage::from_raw(w, h, rgba)?;
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// Fallback for UWP / packaged apps whose .exe lacks a classic PE icon resource.
fn extract_uwp_logo_png(exe_path: &str) -> Option<Vec<u8>> {
    let exe_dir = Path::new(exe_path).parent()?;
    for dir in [Some(exe_dir), exe_dir.parent()] {
        let Some(pkg_dir) = dir else { continue };
        let manifest_path = pkg_dir.join("AppxManifest.xml");
        if let Ok(xml) = fs::read_to_string(&manifest_path) {
            for tag in ["Square44x44Logo", "Square150x150Logo", "Logo"] {
                if let Some(rel) = find_xml_attr_or_tag(&xml, tag) {
                    if let Some(bytes) = resolve_scaled_asset(pkg_dir, &rel) {
                        return Some(bytes);
                    }
                }
            }
        }
    }
    None
}

fn find_xml_attr_or_tag(xml: &str, name: &str) -> Option<String> {
    let attr_pat = format!("{}=\"", name);
    if let Some(pos) = xml.find(&attr_pat) {
        let rest = &xml[pos + attr_pat.len()..];
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].trim().to_string());
        }
    }
    let open = format!("<{}>", name);
    let close = format!("</{}>", name);
    if let Some(start) = xml.find(&open) {
        let rest = &xml[start + open.len()..];
        if let Some(end) = rest.find(&close) {
            return Some(rest[..end].trim().to_string());
        }
    }
    None
}

fn resolve_scaled_asset(pkg_dir: &Path, rel: &str) -> Option<Vec<u8>> {
    let rel_clean = rel.replace('\\', "/");
    let direct = pkg_dir.join(&rel_clean);
    let mut candidates = vec![direct.clone()];

    if let (Some(parent), Some(stem), Some(ext)) = (
        direct.parent(),
        direct.file_stem().and_then(|s| s.to_str()),
        direct.extension().and_then(|s| s.to_str()),
    ) {
        if let Ok(entries) = fs::read_dir(parent) {
            for e in entries.flatten() {
                let p = e.path();
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if fname.starts_with(stem) && fname.ends_with(ext) && !fname.contains("contrast") {
                    candidates.push(p);
                }
            }
        }
    }

    for p in candidates {
        if p.is_file() {
            if let Ok(img) = image::open(&p) {
                let resized = if img.width() > 64 || img.height() > 64 {
                    img.resize(48, 48, FilterType::Lanczos3)
                } else {
                    img
                };
                let mut out = Cursor::new(Vec::new());
                if resized.write_to(&mut out, ImageFormat::Png).is_ok() {
                    return Some(out.into_inner());
                }
            }
        }
    }
    None
}
