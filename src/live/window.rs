//! List of shareable top-level windows.

#[derive(Debug, Clone, PartialEq)]
pub struct WindowEntry {
    pub hwnd: isize,
    pub title: String,
    pub process: String,
    pub pid: u32,
}

/// Whether a window of `process`/`pid` may be offered for sharing.
pub fn offered(process: &str, pid: u32, own_pids: &[u32]) -> bool {
    !(process.eq_ignore_ascii_case("explorer.exe")
        || process.eq_ignore_ascii_case("mpv.exe")
        || own_pids.contains(&pid))
}

#[cfg(not(windows))]
pub fn list() -> Vec<WindowEntry> {
    Vec::new()
}

#[cfg(not(windows))]
pub fn supported() -> Result<(), String> {
    Err("Fenster teilen gibt es nur unter Windows.".into())
}

#[cfg(windows)]
pub use imp::{list, supported};

#[cfg(windows)]
mod imp {
    use super::{WindowEntry, offered};
    use windows::Foundation::Metadata::ApiInformation;
    use windows::Graphics::Capture::GraphicsCaptureSession;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowTextW,
        GetWindowThreadProcessId, IsWindowVisible, WS_EX_TOOLWINDOW,
    };
    use windows::core::{BOOL, HSTRING, PWSTR};

    pub fn supported() -> Result<(), String> {
        let ok = ApiInformation::IsApiContractPresentByMajor(
            &HSTRING::from("Windows.Foundation.UniversalApiContract"),
            10,
        )
        .unwrap_or(false)
            && GraphicsCaptureSession::IsSupported().unwrap_or(false);
        if ok {
            Ok(())
        } else {
            Err("Fenster teilen braucht Windows 10 Version 2004 oder neuer.".into())
        }
    }

    pub fn list() -> Vec<WindowEntry> {
        let own = [std::process::id()];
        let mut out: Vec<WindowEntry> = all_windows(None)
            .into_iter()
            .filter_map(entry)
            .filter(|e| offered(&e.process, e.pid, &own))
            .collect();
        out.sort_by_cached_key(|e| e.title.to_lowercase());
        out
    }

    fn entry(hwnd: HWND) -> Option<WindowEntry> {
        // SAFETY: plain Win32 queries on a window handle; stale handles just fail.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
            {
                return None;
            }
            let mut cloaked = 0u32;
            let cloaked_ok = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            )
            .is_ok();
            if cloaked_ok && cloaked != 0 {
                return None;
            }
        }
        let title = text(hwnd, GetWindowTextW);
        if title.trim().is_empty() {
            return None;
        }
        let mut pid = window_pid(hwnd);
        let mut process = process_name(pid)?;
        if process.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            // Store app: audio belongs to the embedded CoreWindow's process.
            let child = all_windows(Some(hwnd)).into_iter().find(|&c| {
                text(c, GetClassNameW) == "Windows.UI.Core.CoreWindow" && window_pid(c) != pid
            })?;
            pid = window_pid(child);
            process = process_name(pid)?;
        }
        Some(WindowEntry {
            hwnd: hwnd.0 as isize,
            title,
            process,
            pid,
        })
    }

    /// Top-level windows, or the children of `parent`.
    fn all_windows(parent: Option<HWND>) -> Vec<HWND> {
        unsafe extern "system" fn push(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: lparam is the &mut Vec passed below, alive for the enumeration.
            unsafe { (*(lparam.0 as *mut Vec<HWND>)).push(hwnd) };
            true.into()
        }
        let mut found: Vec<HWND> = Vec::new();
        let lparam = LPARAM(&raw mut found as isize);
        // SAFETY: the callback only touches `found`, which outlives the call.
        unsafe {
            match parent {
                Some(p) => {
                    let _ = EnumChildWindows(Some(p), Some(push), lparam);
                }
                None => {
                    let _ = EnumWindows(Some(push), lparam);
                }
            }
        }
        found
    }

    fn text(hwnd: HWND, get: unsafe fn(HWND, &mut [u16]) -> i32) -> String {
        let mut buf = [0u16; 512];
        // SAFETY: buffer is valid for its length.
        let n = unsafe { get(hwnd, &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }

    fn window_pid(hwnd: HWND) -> u32 {
        let mut pid = 0;
        // SAFETY: pid is a valid out pointer.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        pid
    }

    /// Executable file name of `pid`, e.g. `firefox.exe`.
    fn process_name(pid: u32) -> Option<String> {
        // SAFETY: handle is closed below; buffer and size describe the same memory.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let res = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &raw mut len,
            );
            let _ = CloseHandle(handle);
            res.ok()?;
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            Some(path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offered_filters_shell_and_self() {
        assert!(!offered("Explorer.EXE", 1, &[]));
        assert!(!offered("mpv.exe", 2, &[]));
        assert!(!offered("chrome.exe", 3, &[3]));
        assert!(offered("firefox.exe", 4, &[3]));
    }
}
