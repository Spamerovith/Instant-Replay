//! Enumeration of capturable monitors and windows.

use std::collections::HashMap;

use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, TRUE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW, HDC,
    HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::CaptureSource;
use crate::util::from_wide;

#[derive(Clone, PartialEq, Debug)]
pub struct MonitorInfo {
    pub device: String,
    #[allow(dead_code)]
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
    pub handle: isize,
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub exe: String,
}

pub fn monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn cb(h: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        let list = &mut *(lp.0 as *mut Vec<MonitorInfo>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(h, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
            let device = from_wide(&mi.szDevice);
            let r = mi.monitorInfo.rcMonitor;
            let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            let dev_w = crate::util::wide(&device);
            let friendly = if EnumDisplayDevicesW(crate::util::pcwstr(&dev_w), 0, &mut dd, 0).as_bool() {
                from_wide(&dd.DeviceString)
            } else {
                String::new()
            };
            let primary = mi.monitorInfo.dwFlags & 1 != 0;
            list.push(MonitorInfo {
                device,
                name: friendly,
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
                primary,
                handle: h.0 as isize,
            });
        }
        TRUE
    }
    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut list as *mut _ as isize));
    }
    list.sort_by_key(|m| (!m.primary, m.device.clone()));
    list
}

/// Executable names of all processes by id, from one system snapshot. No handle to any process
/// is opened (not even a read-only one), so games guarded by an anti-cheat are never touched.
fn process_names() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return map };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            map.insert(e.th32ProcessID, from_wide(&e.szExeFile));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    map
}

pub fn windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
        let list = &mut *(lp.0 as *mut Vec<HWND>);
        list.push(h);
        TRUE
    }
    let mut hwnds: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut hwnds as *mut _ as isize));
    }
    let names = process_names();
    let own_pid = std::process::id();
    let mut out = Vec::new();
    for h in hwnds {
        unsafe {
            if !IsWindowVisible(h).as_bool() {
                continue;
            }
            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW.0 != 0 {
                continue;
            }
            if GetWindow(h, GW_OWNER).map(|o| !o.is_invalid()).unwrap_or(false) {
                continue;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4);
            if cloaked != 0 {
                continue;
            }
            let len = GetWindowTextLengthW(h);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            GetWindowTextW(h, &mut buf);
            let title = from_wide(&buf);
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid == own_pid {
                continue;
            }
            let exe = names.get(&pid).cloned().unwrap_or_default();
            if exe.eq_ignore_ascii_case("explorer.exe") && title == "Program Manager" {
                continue;
            }
            if exe.eq_ignore_ascii_case("TextInputHost.exe") || exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") && title.is_empty() {
                continue;
            }
            out.push(WindowInfo { hwnd: h.0 as isize, title, exe });
        }
    }
    out
}

/// Windows of one program, remembered to tell a closed game from a hidden one: `windows()` leaves
/// out windows that are hidden or on another virtual desktop, but they still exist.
#[derive(Default)]
pub struct OpenWindows(Vec<(isize, u32)>);

impl OpenWindows {
    /// `true` while the program has a listed window or one of the remembered ones still exists.
    pub fn still_open(&mut self, listed: &[WindowInfo], exe: &str) -> bool {
        let now: Vec<_> = listed.iter().filter(|w| w.exe.eq_ignore_ascii_case(exe)).map(|w| (w.hwnd, window_pid(w.hwnd))).collect();
        if now.is_empty() {
            // The process id is compared too: Windows reuses window handles.
            self.0.retain(|&(h, pid)| pid != 0 && window_pid(h) == pid);
        } else {
            self.0 = now;
        }
        !self.0.is_empty()
    }
}

/// Process of a window, 0 when the window does not exist.
fn window_pid(hwnd: isize) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(HWND(hwnd as _), Some(&mut pid)) };
    pid
}

/// Name of a source for clip files: the captured program, or `Desktop` for a monitor.
pub fn label(src: &CaptureSource) -> String {
    match src {
        CaptureSource::Monitor { .. } => "Desktop".to_string(),
        CaptureSource::Window { title, exe } => {
            let name = exe.trim_end_matches(".exe").trim_end_matches(".EXE");
            if name.is_empty() { title.clone() } else { name.to_string() }
        }
    }
}

/// `game.exe` becomes `game`; `None` for the desktop shell and system surfaces, which are not a game.
pub fn program_name(exe: &str) -> Option<String> {
    const SHELL: [&str; 9] = [
        "explorer.exe",
        "shellexperiencehost.exe",
        "searchhost.exe",
        "searchapp.exe",
        "startmenuexperiencehost.exe",
        "lockapp.exe",
        "textinputhost.exe",
        "applicationframehost.exe",
        "dwm.exe",
    ];
    if exe.is_empty() || SHELL.iter().any(|s| exe.eq_ignore_ascii_case(s)) {
        return None;
    }
    let name = exe.strip_suffix(".exe").or_else(|| exe.strip_suffix(".EXE")).unwrap_or(exe);
    Some(name.to_string())
}

/// The program in the foreground (a game, normally), not counting this app and the desktop shell.
/// Its name comes from the system process snapshot: no handle to the program is opened.
pub fn foreground_program() -> Option<String> {
    unsafe {
        let h = GetForegroundWindow();
        if h.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }
        program_name(process_names().get(&pid)?)
    }
}

/// Executable of the foreground window's process (from the process snapshot, no handle opened).
pub fn foreground_exe() -> Option<String> {
    unsafe {
        let h = GetForegroundWindow();
        if h.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        process_names().remove(&pid)
    }
}

/// Screenshot tools that take the focus for a moment (PrintScreen, Win+Shift+S and the like):
/// the overlay must stay open for them, otherwise it is gone before the picture is taken.
pub fn is_screenshot_tool(exe: &str) -> bool {
    const TOOLS: [&str; 10] = [
        "screenclippinghost.exe",
        "snippingtool.exe",
        "screensketch.exe",
        "sharex.exe",
        "lightshot.exe",
        "greenshot.exe",
        "flameshot.exe",
        "gyazo.exe",
        "gyazowin.exe",
        "picpick.exe",
    ];
    TOOLS.iter().any(|t| exe.eq_ignore_ascii_case(t))
}

#[cfg(test)]
mod program_tests {
    #[test]
    fn screenshot_tools_are_known() {
        assert!(super::is_screenshot_tool("ScreenClippingHost.exe"));
        assert!(super::is_screenshot_tool("SnippingTool.exe"));
        assert!(!super::is_screenshot_tool("cs2.exe"));
    }

    use super::*;

    #[test]
    fn program_names_skip_the_shell() {
        assert_eq!(program_name("Bionic.exe").as_deref(), Some("Bionic"));
        assert_eq!(program_name("cs2.EXE").as_deref(), Some("cs2"));
        assert_eq!(program_name("Explorer.EXE"), None);
        assert_eq!(program_name(""), None);
    }

    #[test]
    fn hidden_window_is_open_until_it_is_destroyed() {
        use windows::core::w;
        let h = unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("game"), WS_POPUP, 0, 0, 10, 10, None, None, None, None) }.unwrap();
        let listed = [WindowInfo { hwnd: h.0 as isize, title: "game".into(), exe: "Game.exe".into() }];
        let mut open = OpenWindows::default();
        assert!(!open.still_open(&[], "game.exe"), "never seen");
        assert!(open.still_open(&listed, "game.exe"));
        assert!(open.still_open(&[], "game.exe"), "hidden, not closed");
        unsafe { DestroyWindow(h) }.unwrap();
        assert!(!open.still_open(&[], "game.exe"), "closed");
    }
}
