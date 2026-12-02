use crate::core::ports::IdleAudioDetector;
use std::mem::size_of;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, AudioSessionStateActive, EDataFlow, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

pub struct WindowsIdleAudioDetector;

impl IdleAudioDetector for WindowsIdleAudioDetector {
    fn system_idle_sec(&self) -> Result<u64, String> {
        unsafe {
            let mut lii = LASTINPUTINFO {
                cbSize: size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            if !GetLastInputInfo(&mut lii).as_bool() {
                return Err("GetLastInputInfo failed".to_string());
            }
            let now_ticks = GetTickCount();
            let elapsed_ms = now_ticks.wrapping_sub(lii.dwTime);
            Ok((elapsed_ms / 1000) as u64)
        }
    }

    fn is_in_meeting_or_media(&self) -> Result<bool, String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let need_uninit = hr.is_ok();
            let active = has_active_audio_session(eCapture) || has_active_audio_session(eRender);
            if need_uninit {
                CoUninitialize();
            }
            Ok(active)
        }
    }

    fn is_session_locked(&self) -> Result<bool, String> {
        unsafe {
            match OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_READOBJECTS,
            ) {
                Ok(hdesk) => {
                    let _ = CloseDesktop(hdesk);
                    Ok(false)
                }
                Err(_) => Ok(true),
            }
        }
    }
}

unsafe fn has_active_audio_session(flow: EDataFlow) -> bool {
    let Ok(enumerator) =
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    else {
        return false;
    };
    let Ok(device) = enumerator.GetDefaultAudioEndpoint(flow, eConsole) else {
        return false;
    };
    let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
        return false;
    };
    let Ok(session_enum) = manager.GetSessionEnumerator() else {
        return false;
    };
    let Ok(count) = session_enum.GetCount() else {
        return false;
    };
    for i in 0..count {
        if let Ok(ctrl) = session_enum.GetSession(i) {
            if let Ok(state) = ctrl.GetState() {
                if state == AudioSessionStateActive {
                    return true;
                }
            }
        }
    }
    false
}
