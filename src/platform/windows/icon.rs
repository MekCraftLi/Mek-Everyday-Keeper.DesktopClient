use crate::core::ports::AppIconExtractor;
use image::{ImageFormat, RgbaImage};
use std::ffi::c_void;
use std::io::Cursor;
use std::mem::size_of;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO};

pub struct WindowsAppIconExtractor;

impl AppIconExtractor for WindowsAppIconExtractor {
    fn extract_png(&self, exe_path: &str) -> Option<Vec<u8>> {
        if exe_path.trim().is_empty() {
            return None;
        }
        unsafe { extract_exe_icon_png(exe_path) }
    }
}

unsafe fn extract_exe_icon_png(exe_path: &str) -> Option<Vec<u8>> {
    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut shfi = SHFILEINFOW::default();
    let res = SHGetFileInfoW(
        PCWSTR(wide.as_ptr()),
        FILE_FLAGS_AND_ATTRIBUTES(0),
        Some(&mut shfi),
        size_of::<SHFILEINFOW>() as u32,
        SHGFI_ICON | SHGFI_LARGEICON,
    );
    if res == 0 || shfi.hIcon.0.is_null() {
        return None;
    }

    let hicon = shfi.hIcon;
    let mut icon_info = ICONINFO::default();
    if GetIconInfo(hicon, &mut icon_info).is_err() {
        let _ = DestroyIcon(hicon);
        return None;
    }

    let png_opt = (|| -> Option<Vec<u8>> {
        if icon_info.hbmColor.0.is_null() {
            return None;
        }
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

        let hdc = GetDC(HWND::default());
        if hdc.is_invalid() {
            return None;
        }

        let mut bmi = BITMAPINFO {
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
        };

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

        let _ = ReleaseDC(HWND::default(), hdc);
        if got == 0 {
            return None;
        }

        let img = RgbaImage::from_raw(w as u32, h as u32, bgra)?;
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, ImageFormat::Png).ok()?;
        Some(out.into_inner())
    })();

    if !icon_info.hbmColor.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(icon_info.hbmColor.0));
    }
    if !icon_info.hbmMask.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(icon_info.hbmMask.0));
    }
    let _ = DestroyIcon(hicon);

    png_opt
}
