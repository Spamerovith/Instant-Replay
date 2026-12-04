//! "Start with Windows": with administrator rights a Task Scheduler task with the highest rights
//! at logon (no UAC prompt at every logon, like AfterCore), otherwise HKCU\...\Run.

use windows::core::w;
use windows::Win32::System::Registry::*;

use crate::util::wide;

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: windows::core::PCWSTR = w!("InstantReplay");

const TASK: &str = "Instant Replay";

fn hidden(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("schtasks").args(args).creation_flags(0x0800_0000).output().map(|o| o.status.success()).unwrap_or(false)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The task definition. Written as XML because the defaults of `schtasks /Create` hurt a
/// recorder: it is stopped after 72 hours, not started on battery power and runs below normal
/// priority.
fn task_xml(exe: &str, user: &str) -> String {
    let (exe, user) = (xml_escape(exe), xml_escape(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>--tray</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn create_task(exe: &str) -> bool {
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        _ => return false,
    };
    let file = std::env::temp_dir().join(format!("instant-replay-task-{}.xml", std::process::id()));
    // schtasks reads UTF-16 with a byte order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16).chain(task_xml(exe, &user).encode_utf16()).flat_map(u16::to_le_bytes).collect();
    if std::fs::write(&file, bytes).is_err() {
        return false;
    }
    let ok = hidden(&["/Create", "/TN", TASK, "/XML", &file.to_string_lossy(), "/F"]);
    let _ = std::fs::remove_file(&file);
    ok
}

pub fn set(enabled: bool) {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = exe.to_string_lossy().into_owned();
    if enabled && crate::elevation::is_elevated() {
        // `/F` replaces the old task, so there is no moment without one.
        if create_task(&exe) {
            unsafe {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
            }
            return;
        }
        log::warn!("autostart: the scheduled task could not be created");
    }
    let _ = hidden(&["/Delete", "/TN", TASK, "/F"]);
    unsafe {
        if enabled {
            let cmd = format!("\"{exe}\" --tray");
            let data = wide(&cmd);
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            let r = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE, REG_SZ.0, Some(bytes.as_ptr() as _), bytes.len() as u32);
            if r.is_err() {
                log::warn!("autostart: {:?}", r);
            }
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::task_xml;

    #[test]
    fn task_has_no_time_limit_and_normal_priority() {
        let x = task_xml(r"E:\Игры & видео\Instant Replay.exe", r"PC\user");
        assert!(x.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(x.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(x.contains("<Priority>4</Priority>"));
        assert!(x.contains(r"<Command>E:\Игры &amp; видео\Instant Replay.exe</Command>"));
        assert!(x.contains("<Arguments>--tray</Arguments>"));
    }
}
