use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "MekEverydayKeeperAgent";

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn enable_autostart(exe_path: &str, config_path: &str) -> Result<String, String> {
    let cmd = format!("\"{}\" daemon --config \"{}\"", exe_path, config_path);
    let subkey = to_wide_null(RUN_KEY_PATH);
    let val_name = to_wide_null(VALUE_NAME);
    let val_data = to_wide_null(&cmd);

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            return Err(format!("RegCreateKeyExW failed: {:?}", status));
        }

        let byte_slice = std::slice::from_raw_parts(
            val_data.as_ptr() as *const u8,
            val_data.len() * std::mem::size_of::<u16>(),
        );
        let set_status = RegSetValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            0,
            REG_SZ,
            Some(byte_slice),
        );
        let _ = RegCloseKey(hkey);

        if set_status.is_err() {
            return Err(format!("RegSetValueExW failed: {:?}", set_status));
        }
    }
    Ok(cmd)
}

pub fn disable_autostart() -> Result<(), String> {
    let subkey = to_wide_null(RUN_KEY_PATH);
    let val_name = to_wide_null(VALUE_NAME);

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if status.is_err() {
            return Ok(());
        }
        let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
        let _ = RegCloseKey(hkey);
    }
    Ok(())
}

pub fn query_autostart() -> Result<Option<String>, String> {
    let subkey = to_wide_null(RUN_KEY_PATH);
    let val_name = to_wide_null(VALUE_NAME);

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if status.is_err() {
            return Ok(None);
        }

        let mut buf = vec![0u16; 1024];
        let mut byte_len = (buf.len() * 2) as u32;
        let q_status = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        );
        let _ = RegCloseKey(hkey);
        if q_status.is_err() || byte_len < 2 {
            return Ok(None);
        }

        let u16_len = (byte_len as usize) / 2;
        let s = String::from_utf16_lossy(&buf[..u16_len])
            .trim_end_matches('\0')
            .to_string();
        if s.is_empty() {
            Ok(None)
        } else {
            Ok(Some(s))
        }
    }
}
