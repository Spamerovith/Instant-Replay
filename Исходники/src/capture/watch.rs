//! Decides, all the time, what has to be on the picture, and keeps the capture attached to it.
//!
//! `Watcher` runs on its own thread: it follows monitors being switched on and off, game windows
//! that are recreated, minimized or covered, and publishes the wanted target. `Feed` lives in the
//! video thread: it owns the capture session and re-attaches it when the target changes or when
//! the session silently stops delivering frames. The encoder and the replay buffer are not touched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::sources::{self, MonitorInfo};
use super::{Capture, Target};
use crate::config::CaptureSource;
use crate::gpu::Gpu;

const TICK: Duration = Duration::from_millis(250);
/// A session without frames for this long is restarted (a still picture gives no frames either,
/// so the pause grows up to `PROBE_MAX`). A new session always delivers one frame at once.
const PROBE_MIN: Duration = Duration::from_secs(3);
const PROBE_MAX: Duration = Duration::from_secs(10);

/// A capture target that can be compared and sent between threads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Monitor(isize),
    Window(isize),
}

impl Key {
    pub fn target(self) -> Target {
        match self {
            Key::Monitor(m) => Target::Monitor(HMONITOR(m as _)),
            Key::Window(h) => Target::Window(HWND(h as _)),
        }
    }
}

// ------------------------------------------------------------------ decision

/// What to capture. `away` is the general source, set only while a game profile is active: it is
/// recorded while the game is minimized or has no window. When another window covers the game
/// (`covered_on`: monitor of the game), that monitor is recorded: what the user sees.
fn choose(window: Option<isize>, minimized: bool, covered_on: Option<isize>, away: Option<Key>) -> Option<Key> {
    match (window, away) {
        (None, away) => away,
        (Some(w), None) => Some(Key::Window(w)),
        (Some(_), Some(a)) if minimized => Some(a),
        (Some(w), Some(_)) => Some(covered_on.map_or(Key::Window(w), Key::Monitor)),
    }
}

/// The configured monitor, or the primary one while it is switched off.
fn find_monitor(device: &str, mons: &[MonitorInfo]) -> Option<Key> {
    mons.iter()
        .find(|m| !device.is_empty() && m.device == device)
        .or_else(|| mons.iter().find(|m| m.primary))
        .or_else(|| mons.first())
        .map(|m| Key::Monitor(m.handle))
}

/// A window of the wanted program.
#[derive(Clone, Copy, Debug)]
struct Candidate {
    hwnd: isize,
    /// Console windows (mod loaders, server logs) are only taken when there is nothing else.
    console: bool,
    area: i64,
    title_matches: bool,
}

/// The window to follow. The current one is kept, unless it was a small splash or a console and
/// the real game window has appeared.
fn pick_window(list: &[Candidate], current: Option<isize>) -> Option<isize> {
    let best = list.iter().max_by_key(|c| (c.title_matches, !c.console, c.area))?;
    if let Some(cur) = list.iter().find(|c| Some(c.hwnd) == current) {
        let outgrown = (cur.console && !best.console) || best.area > cur.area.saturating_mul(2);
        if cur.title_matches || !outgrown || best.console {
            return Some(cur.hwnd);
        }
    }
    Some(best.hwnd)
}

/// Share of `a` hidden under `b`, percent.
fn overlap_percent(a: &RECT, b: &RECT) -> i64 {
    let w = (a.right.min(b.right) - a.left.max(b.left)).max(0) as i64;
    let h = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0) as i64;
    let area = (a.right - a.left) as i64 * (a.bottom - a.top) as i64;
    if area <= 0 { 0 } else { w * h * 100 / area }
}

fn window_rect(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut r);
    }
    r
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 64];
    unsafe { GetClassNameW(h, &mut buf) };
    crate::util::from_wide(&buf)
}

/// Size of the window when it is not minimized.
fn restored_area(h: HWND) -> i64 {
    unsafe {
        let r = if IsIconic(h).as_bool() {
            let mut p = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let _ = GetWindowPlacement(h, &mut p);
            p.rcNormalPosition
        } else {
            window_rect(h)
        };
        (r.right - r.left) as i64 * (r.bottom - r.top) as i64
    }
}

fn find_window(title: &str, exe: &str, current: Option<isize>) -> Option<isize> {
    let all = sources::windows();
    let by_exe = |w: &&sources::WindowInfo| !exe.is_empty() && w.exe.eq_ignore_ascii_case(exe);
    let candidate = |w: &sources::WindowInfo| {
        let h = HWND(w.hwnd as _);
        Candidate { hwnd: w.hwnd, console: class_of(h) == "ConsoleWindowClass", area: restored_area(h), title_matches: !title.is_empty() && w.title == title }
    };
    let mut list: Vec<Candidate> = all.iter().filter(by_exe).map(candidate).collect();
    if list.is_empty() && !title.is_empty() {
        list = all.iter().filter(|w| w.title == title).map(candidate).collect();
    }
    if !title.is_empty() && current.map_or(false, |c| list.iter().any(|w| w.hwnd == c)) {
        return current; // chosen by hand: a changed title or a bigger neighbour does not matter
    }
    pick_window(&list, current)
}

enum Cover {
    No,
    Yes(isize),
    /// Our own overlay or no window in front: nothing changes.
    Unknown,
}

/// Is the game hidden behind an ordinary window the user switched to?
fn cover_of(game: HWND) -> Cover {
    unsafe {
        let f = GetForegroundWindow();
        if f.is_invalid() {
            return Cover::Unknown;
        }
        let pid = pid_of(f);
        if pid == std::process::id() || pid == 0 {
            return Cover::Unknown;
        }
        if f == game || pid == pid_of(game) || IsIconic(f).as_bool() || !IsWindowVisible(f).as_bool() {
            return Cover::No;
        }
        // Overlays, screenshot tools and panels lie over the game, the game is still visible.
        let ex = GetWindowLongW(f, GWL_EXSTYLE) as u32;
        if ex & (WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) != 0 {
            return Cover::No;
        }
        if matches!(class_of(f).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
            return Cover::No;
        }
        if overlap_percent(&window_rect(game), &window_rect(f)) < 50 {
            return Cover::No;
        }
        Cover::Yes(MonitorFromWindow(game, MONITOR_DEFAULTTONEAREST).0 as isize)
    }
}

struct Picker {
    source: CaptureSource,
    away: Option<CaptureSource>,
    window: Option<isize>,
    away_window: Option<isize>,
    listed: Option<Instant>,
    covered_on: Option<isize>,
    cover_ticks: u32,
    monitors: Vec<MonitorInfo>,
}

impl Picker {
    fn new(source: &CaptureSource, away: Option<&CaptureSource>) -> Self {
        Picker { source: source.clone(), away: away.cloned(), window: None, away_window: None, listed: None, covered_on: None, cover_ticks: 0, monitors: sources::monitors() }
    }

    /// `true` when monitors were switched on or off, moved or changed their mode.
    fn refresh_monitors(&mut self) -> bool {
        let now = sources::monitors();
        if now.is_empty() || now == self.monitors {
            return false; // none at all: the screens are switching right now
        }
        self.monitors = now;
        true
    }

    fn lookup(&self, src: &CaptureSource, current: Option<isize>) -> Option<Key> {
        match src {
            CaptureSource::Monitor { device } => find_monitor(device, &self.monitors),
            CaptureSource::Window { title, exe } => find_window(title, exe, current).map(Key::Window),
        }
    }

    /// `settle`: how many checks in a row must see the game covered before it counts.
    fn pick(&mut self, settle: u32) -> Option<Key> {
        if matches!(self.source, CaptureSource::Monitor { .. }) {
            return self.lookup(&self.source, None);
        }
        // Listing all windows is not free: once a second while the window is alive.
        let alive = self.window.map_or(false, |w| unsafe { IsWindowVisible(HWND(w as _)).as_bool() });
        if !alive || self.listed.map_or(true, |t| t.elapsed() >= Duration::from_secs(1)) {
            self.listed = Some(Instant::now());
            self.window = match self.lookup(&self.source, self.window) {
                Some(Key::Window(w)) => Some(w),
                _ => None,
            };
        }
        let Some(away_src) = self.away.clone() else {
            return choose(self.window, false, None, None);
        };
        let minimized = self.window.map_or(false, |w| unsafe { IsIconic(HWND(w as _)).as_bool() });
        match self.window.filter(|_| !minimized).map(|w| cover_of(HWND(w as _))) {
            Some(Cover::Yes(m)) => {
                self.cover_ticks += 1;
                if self.cover_ticks >= settle {
                    self.covered_on = Some(m);
                }
            }
            Some(Cover::Unknown) => {}
            Some(Cover::No) | None => {
                self.cover_ticks = 0;
                self.covered_on = None;
            }
        }
        let away = if self.window.is_none() || minimized {
            let k = self.lookup(&away_src, self.away_window);
            self.away_window = match k {
                Some(Key::Window(w)) => Some(w),
                _ => None,
            };
            // The general source is a closed window: whatever is on the primary screen.
            k.or_else(|| find_monitor("", &self.monitors))
        } else {
            find_monitor("", &self.monitors)
        };
        choose(self.window, minimized, self.covered_on, away)
    }
}

/// One-time decision (screenshots).
pub fn pick_now(source: &CaptureSource, away: Option<&CaptureSource>) -> Option<Key> {
    Picker::new(source, away).pick(1)
}

// ------------------------------------------------------------------ watcher thread

#[derive(Clone, Copy, PartialEq, Debug)]
struct Wanted {
    key: Option<Key>,
    /// Grows when the capture has to be restarted even though the target is the same.
    generation: u32,
}

struct Watcher {
    wanted: Arc<Mutex<Wanted>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn start(source: &CaptureSource, away: Option<&CaptureSource>) -> Result<Watcher, String> {
        let mut picker = Picker::new(source, away);
        let wanted = Arc::new(Mutex::new(Wanted { key: picker.pick(1), generation: 0 }));
        let stop = Arc::new(AtomicBool::new(false));
        let (w, s) = (wanted.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("source".into())
            .spawn(move || {
                let mut again: Option<Instant> = None;
                while !s.load(Ordering::Relaxed) {
                    std::thread::park_timeout(TICK);
                    let mut bump = picker.refresh_monitors();
                    if bump {
                        log::info!("monitors changed: {}", picker.monitors.iter().map(|m| format!("{} {}x{}", m.device, m.width, m.height)).collect::<Vec<_>>().join(", "));
                        // Windows keeps rebuilding the desktop for a moment after the change.
                        again = Some(Instant::now() + Duration::from_secs(2));
                    } else if again.map_or(false, |t| Instant::now() >= t) {
                        again = None;
                        bump = true;
                    }
                    let key = picker.pick(2);
                    let mut g = w.lock();
                    g.key = key;
                    if bump {
                        g.generation = g.generation.wrapping_add(1);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Watcher { wanted, stop, thread: Some(thread) })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

// ------------------------------------------------------------------ feed (video thread)

/// Set by `--selftest --kill-capture`: the running session dies silently, as after a monitor change.
pub static KILL_FOR_TEST: AtomicBool = AtomicBool::new(false);

pub struct Feed {
    watcher: Watcher,
    cap: Option<Capture>,
    attached: Wanted,
    cursor: bool,
    /// Frames delivered by the current session.
    frames: u64,
    last_frame: Instant,
    probe: Duration,
    retry_at: Instant,
    failures: u32,
}

impl Feed {
    pub fn start(gpu: &Gpu, source: &CaptureSource, away: Option<&CaptureSource>, cursor: bool) -> Result<Feed, String> {
        let watcher = Watcher::start(source, away)?;
        let attached = *watcher.wanted.lock();
        let key = attached.key.ok_or(tr!("Источник захвата не найден", "Capture source not found", "Джерело захоплення не знайдено"))?;
        let cap = Capture::new(&gpu.device, &key.target(), cursor)
            .map_err(|e| trf!(["Не удалось начать захват: {e}", "Could not start capture: {e}", "Не вдалося почати захоплення: {e}"]))?;
        log::info!("capture: {key:?}");
        let now = Instant::now();
        Ok(Feed { watcher, cap: Some(cap), attached, cursor, frames: 0, last_frame: now, probe: PROBE_MIN, retry_at: now, failures: 0 })
    }

    /// The target the capture started with.
    pub fn target(&self) -> Option<Target> {
        self.attached.key.map(Key::target)
    }

    /// The source is gone and nothing replaces it: the picture stays on the last frame.
    pub fn closed(&self) -> bool {
        self.watcher.wanted.lock().key.is_none() || self.cap.as_ref().map_or(true, |c| c.closed.load(Ordering::Relaxed))
    }

    /// Copies the newest frame into `dst`; `true` when there was one. Never fails: a broken session
    /// is replaced, the caller keeps encoding the last picture meanwhile.
    pub fn poll(&mut self, gpu: &Gpu, dst: &mut Option<ID3D11Texture2D>) -> bool {
        let now = Instant::now();
        let wanted = *self.watcher.wanted.lock();
        if KILL_FOR_TEST.swap(false, Ordering::Relaxed) {
            if let Some(c) = &self.cap {
                c.kill();
            }
        }
        if let Some(key) = wanted.key {
            let dead = self.cap.as_ref().map_or(true, |c| c.closed.load(Ordering::Relaxed));
            let changed = wanted != self.attached;
            let silent = now.duration_since(self.last_frame) >= self.probe && !is_minimized(key);
            if (dead || changed || silent) && now >= self.retry_at {
                self.attach(gpu, wanted, key, changed || dead);
            }
        }
        let Some(cap) = &mut self.cap else { return false };
        match cap.poll(&gpu.context, &gpu.device, dst) {
            Ok(Some(_)) => {
                self.frames += 1;
                self.last_frame = now;
                if self.frames > 1 {
                    self.probe = PROBE_MIN; // the picture is moving, the session works
                }
                true
            }
            Ok(None) => false,
            Err(e) => {
                log::warn!("capture poll: {e}");
                self.cap = None;
                self.retry_at = now + Duration::from_millis(500);
                false
            }
        }
    }

    fn attach(&mut self, gpu: &Gpu, wanted: Wanted, key: Key, log_it: bool) {
        match Capture::new(&gpu.device, &key.target(), self.cursor) {
            Ok(c) => {
                if log_it {
                    log::info!("capture: {key:?}");
                    self.probe = PROBE_MIN;
                } else {
                    self.probe = (self.probe * 2).min(PROBE_MAX);
                }
                self.cap = Some(c);
                self.attached = wanted;
                self.frames = 0;
                self.failures = 0;
                self.last_frame = Instant::now();
            }
            Err(e) => {
                self.failures += 1;
                if self.failures == 1 {
                    log::warn!("capture {key:?}: {e}, retrying");
                }
                self.retry_at = Instant::now() + Duration::from_millis(500);
            }
        }
    }
}

/// A minimized window gives no frames: nothing to restart.
fn is_minimized(key: Key) -> bool {
    matches!(key, Key::Window(h) if unsafe { IsIconic(HWND(h as _)).as_bool() })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESK: Option<Key> = Some(Key::Monitor(1));

    #[test]
    fn game_profile_records_the_desktop_while_the_game_is_away() {
        assert_eq!(choose(Some(7), false, None, DESK), Some(Key::Window(7)));
        assert_eq!(choose(Some(7), true, None, DESK), DESK, "minimized");
        assert_eq!(choose(None, false, None, DESK), DESK, "no window yet or any more");
        assert_eq!(choose(Some(7), false, Some(2), DESK), Some(Key::Monitor(2)), "covered: the game's monitor");
    }

    #[test]
    fn window_chosen_by_hand_is_never_replaced_by_the_desktop() {
        assert_eq!(choose(Some(7), true, None, None), Some(Key::Window(7)));
        assert_eq!(choose(None, false, None, None), None);
    }

    fn mon(device: &str, primary: bool, handle: isize) -> MonitorInfo {
        MonitorInfo { device: device.into(), name: String::new(), x: 0, y: 0, width: 2560, height: 1440, primary, handle }
    }

    #[test]
    fn monitor_falls_back_to_the_primary_and_comes_back() {
        let both = [mon("D1", true, 10), mon("D2", false, 20)];
        assert_eq!(find_monitor("D2", &both), Some(Key::Monitor(20)));
        assert_eq!(find_monitor("D2", &both[..1]), Some(Key::Monitor(10)));
        assert_eq!(find_monitor("", &both), Some(Key::Monitor(10)));
        assert_eq!(find_monitor("D2", &[]), None);
        // The same monitor under a new handle after a change is a new target.
        assert_ne!(find_monitor("D1", &both), find_monitor("D1", &[mon("D1", true, 11)]));
    }

    fn win(hwnd: isize, console: bool, area: i64) -> Candidate {
        Candidate { hwnd, console, area, title_matches: false }
    }

    #[test]
    fn game_window_replaces_splash_and_console_but_does_not_jump() {
        let splash = win(1, false, 100_000);
        let game = win(2, false, 3_000_000);
        let console = win(3, true, 9_000_000);
        assert_eq!(pick_window(&[splash], None), Some(1));
        assert_eq!(pick_window(&[splash, game], Some(1)), Some(2));
        assert_eq!(pick_window(&[console, game], None), Some(2));
        assert_eq!(pick_window(&[console, game], Some(3)), Some(2));
        assert_eq!(pick_window(&[console, game], Some(2)), Some(2));
        assert_eq!(pick_window(&[game, win(4, false, 3_500_000)], Some(2)), Some(2));
        assert_eq!(pick_window(&[game], Some(99)), Some(2), "recreated window");
        assert_eq!(pick_window(&[], Some(2)), None);
    }

    #[test]
    fn overlap_is_measured_against_the_game() {
        let r = |l, t, r, b| RECT { left: l, top: t, right: r, bottom: b };
        let game = r(0, 0, 100, 100);
        assert_eq!(overlap_percent(&game, &r(0, 0, 100, 100)), 100);
        assert_eq!(overlap_percent(&game, &r(50, 0, 200, 100)), 50);
        assert_eq!(overlap_percent(&game, &r(100, 0, 200, 100)), 0);
        assert_eq!(overlap_percent(&r(0, 0, 0, 0), &game), 0);
    }
}
