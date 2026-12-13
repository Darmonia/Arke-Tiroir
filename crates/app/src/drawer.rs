//! Drawer mode (BCS fork): the whole Arke window comes up from the bottom of the screen, across
//! its full width, when the pointer rests on a contact zone at the screen's left (or right) edge,
//! and hides again once the pointer has left it. Modeled on the "Exploration" drawer of BCStartup.
//!
//! Off unless `drawer.json` exists beside the settings file (`%APPDATA%\Arke`); `{}` turns it
//! on with the defaults of [`Config`]. Only the resident Arke (the one in the notification area)
//! runs it. The drawer is an ordinary Arke window (tabs, sidebar, everything), kept hidden between
//! uses so its tabs stay as they were. It is left out of the saved session and of "the window used
//! last" (`session.rs`, `app_windows.rs`), so it never comes back as a stray window.
//!
//! A thread looks at the pointer every [`POLL`]; it wakes the UI only to show or hide the drawer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use gpui::{App, Global, WindowHandle, WindowId};
use serde::Deserialize;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE, GUITHREADINFO,
    GWL_EXSTYLE, GetClientRect, GetCursorPos, GetGUIThreadInfo, GetWindowLongPtrW, GetWindowRect,
    HWND_TOPMOST, IsWindow, IsWindowVisible, SW_HIDE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::w;

use crate::explorer::{self, Services};
use crate::platform;
use crate::workspace::Workspace;

/// How often the pointer is looked at.
const POLL: Duration = Duration::from_millis(50);
/// The drawer counts the pointer as inside a little beyond its edge, so a shaky hand on the
/// top edge doesn't close it.
const MARGIN: i32 = 8;

/// What `drawer.json` may say. Every key is optional.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub(crate) struct Config {
    /// `false` keeps the drawer off even with the file there.
    pub(crate) enabled: bool,
    /// The screen edge with the contact zone: `"left"` or `"right"`.
    pub(crate) side: Side,
    /// How much of the edge, from the bottom up, is the zone (percent of the screen's height).
    pub(crate) zone_percent: i32,
    /// How thick the zone is (pixels).
    pub(crate) zone_width: i32,
    /// How long the pointer must rest in the zone before the drawer opens (milliseconds).
    pub(crate) dwell_ms: u64,
    /// The drawer's height (percent of the screen's usable height).
    pub(crate) height_percent: i32,
    /// How long the pointer must stay out of the drawer before it hides (milliseconds).
    pub(crate) hide_delay_ms: u64,
}

/// The edge of the screen that opens the drawer.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Side {
    /// The left edge.
    #[default]
    Left,
    /// The right edge.
    Right,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            side: Side::Left,
            zone_percent: 30,
            zone_width: 2,
            dwell_ms: 120,
            height_percent: 40,
            hide_delay_ms: 700,
        }
    }
}

impl Config {
    /// The values kept inside what makes sense.
    fn clamped(mut self) -> Self {
        self.zone_percent = self.zone_percent.clamp(5, 100);
        self.zone_width = self.zone_width.clamp(1, 40);
        self.dwell_ms = self.dwell_ms.min(2000);
        self.height_percent = self.height_percent.clamp(20, 90);
        self.hide_delay_ms = self.hide_delay_ms.clamp(200, 5000);
        self
    }

    /// `drawer.json` beside the settings file; `None` when it isn't there or can't be read.
    fn load() -> Option<Self> {
        let path = crate::paths::settings_file()?.with_file_name("drawer.json");
        let text = std::fs::read_to_string(&path).ok()?;
        match serde_json::from_str::<Self>(&text) {
            Ok(config) => Some(config.clamped()),
            Err(err) => {
                log::warn!("drawer: {} is not valid: {err}", path.display());
                None
            }
        }
    }

    /// Whether (x, y) is in the contact zone of `monitor`: the bottom part of its left or right
    /// edge. Geometry only.
    fn in_zone(&self, x: i32, y: i32, monitor: Area) -> bool {
        let height = monitor.bottom - monitor.top;
        let zone_top = monitor.bottom - height * self.zone_percent / 100;
        let in_y = y >= zone_top && y < monitor.bottom;
        let in_x = match self.side {
            Side::Left => x >= monitor.left && x < monitor.left + self.zone_width,
            Side::Right => x < monitor.right && x >= monitor.right - self.zone_width,
        };
        in_x && in_y
    }

    /// Where the drawer goes: the whole width of the usable area, at its bottom.
    fn target(&self, work: Area) -> Area {
        let height = (work.bottom - work.top) * self.height_percent / 100;
        Area {
            top: work.bottom - height,
            ..work
        }
    }
}

/// A rectangle in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Area {
    const fn from_rect(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    const fn grow(self, by: i32) -> Self {
        Self {
            left: self.left - by,
            top: self.top - by,
            right: self.right + by,
            bottom: self.bottom + by,
        }
    }
}

/// What the probe saw at one look.
#[expect(
    clippy::struct_excessive_bools,
    reason = "The probe records independent observations that can be true at the same time."
)]
struct Sample {
    now: Instant,
    x: i32,
    y: i32,
    /// The pointer is in the contact zone of an outer screen edge.
    in_zone: bool,
    /// A mouse button is down (dragging, selecting).
    button_down: bool,
    /// A full-screen program, a presentation or a game has the screen.
    blocked: bool,
    /// A menu is open somewhere.
    menu_open: bool,
    /// The drawer's window, when it is on screen.
    drawer: Option<Area>,
}

/// What the probe asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Show,
    Hide,
}

/// When to show and hide: the pointer's resting time in the zone, or out of the drawer.
struct Probe {
    dwell: Duration,
    hide_delay: Duration,
    since: Option<Instant>,
}

impl Probe {
    fn new(config: &Config) -> Self {
        Self {
            dwell: Duration::from_millis(config.dwell_ms),
            hide_delay: Duration::from_millis(config.hide_delay_ms),
            since: None,
        }
    }

    fn step(&mut self, s: &Sample) -> Option<Action> {
        if let Some(drawer) = s.drawer {
            // Open: stays while the pointer is in it, a button is down (a drag may take a file out
            // of it) or a menu is open (it hangs above the drawer).
            if drawer.grow(MARGIN).contains(s.x, s.y) || s.button_down || s.menu_open {
                self.since = None;
                return None;
            }
            let since = *self.since.get_or_insert(s.now);
            if s.now.duration_since(since) >= self.hide_delay {
                self.since = None;
                return Some(Action::Hide);
            }
            return None;
        }
        // Closed: opens when the pointer rests in the zone, not while it drags something past it
        // or a full-screen program is running.
        if !s.in_zone || s.button_down || s.blocked {
            self.since = None;
            return None;
        }
        let since = *self.since.get_or_insert(s.now);
        if s.now.duration_since(since) >= self.dwell {
            self.since = None;
            return Some(Action::Show);
        }
        None
    }
}

/// What the probe thread and the UI share.
#[derive(Default)]
struct Shared {
    /// The drawer's window while it is on screen; 0 when hidden or not made yet.
    hwnd: AtomicIsize,
    /// A show was asked for and the UI has not finished it.
    pending: AtomicBool,
}

/// What the probe tells the UI.
enum Event {
    Show(Area),
    Hide,
}

/// The drawer window, once it exists.
struct State {
    config: Config,
    shared: Arc<Shared>,
    window: Option<WindowHandle<Workspace>>,
    id: Option<WindowId>,
}

impl Global for State {}

/// Whether `window` is the drawer: it is not part of the saved session and not "the window used
/// last".
pub(crate) fn is_drawer(window: WindowId, cx: &App) -> bool {
    cx.try_global::<State>()
        .is_some_and(|state| state.id == Some(window))
}

/// Called while the drawer window is being built, before its workspace exists, so nothing of it
/// is saved with the session.
pub(crate) fn register(window: &gpui::Window, cx: &mut App) {
    if cx.has_global::<State>() {
        cx.global_mut::<State>().id = Some(window.window_handle().window_id());
    }
}

/// Starts the drawer if `drawer.json` asks for it. Once per process, UI thread, resident only.
pub(crate) fn start(cx: &mut App, services: &Services) {
    let Some(config) = Config::load().filter(|c| c.enabled) else {
        return;
    };
    let shared = Arc::new(Shared::default());
    cx.set_global(State {
        config: config.clone(),
        shared: Arc::clone(&shared),
        window: None,
        id: None,
    });
    let (tx, rx) = flume::unbounded::<Event>();
    let probe_shared = Arc::clone(&shared);
    let probe_config = config.clone();
    let spawned = std::thread::Builder::new()
        .name("drawer-probe".into())
        .spawn(move || watch_pointer(&probe_config, &probe_shared, &tx));
    if let Err(err) = spawned {
        log::warn!("drawer: cannot start the pointer probe: {err}");
        return;
    }
    let services = services.clone();
    cx.spawn(async move |cx| {
        while let Ok(event) = rx.recv_async().await {
            cx.update(|cx| match event {
                Event::Show(work) => show(cx, &services, work),
                Event::Hide => hide(cx),
            });
        }
    })
    .detach();
    // Closed with its own button: the next time makes a new one.
    cx.on_window_closed(|cx, id| {
        if is_drawer(id, cx) {
            let state = cx.global_mut::<State>();
            state.shared.hwnd.store(0, Ordering::Release);
            state.window = None;
            state.id = None;
        }
    })
    .detach();
    log::info!(
        "drawer: on, {:?} edge, {}% of the height",
        config.side,
        config.height_percent
    );
}

/// The probe thread.
fn watch_pointer(config: &Config, shared: &Shared, tx: &flume::Sender<Event>) {
    let mut probe = Probe::new(config);
    loop {
        std::thread::sleep(POLL);
        let Some((sample, work)) = look(config, shared) else {
            continue;
        };
        let event = match probe.step(&sample) {
            Some(Action::Show) if !shared.pending.swap(true, Ordering::AcqRel) => Event::Show(work),
            Some(Action::Hide) => Event::Hide,
            _ => continue,
        };
        if tx.send(event).is_err() {
            return;
        }
    }
}

/// One look at the pointer and the screen: the sample and the usable area of the screen the
/// pointer is on.
fn look(config: &Config, shared: &Shared) -> Option<(Sample, Area)> {
    let mut at = POINT::default();
    // SAFETY: at is a local the call fills.
    unsafe { GetCursorPos(&raw mut at) }.ok()?;
    // SAFETY: a plain query for the monitor under a point.
    let monitor_handle = unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or_default(),
        ..Default::default()
    };
    // SAFETY: info is a local; a monitor that went away fails harmlessly.
    if !unsafe { GetMonitorInfoW(monitor_handle, &raw mut info) }.as_bool() {
        return None;
    }
    let monitor = Area::from_rect(info.rcMonitor);
    let work = Area::from_rect(info.rcWork);

    let hwnd = shared.hwnd.load(Ordering::Acquire);
    let drawer = (hwnd != 0)
        .then(|| window_area(HWND(hwnd as *mut _)))
        .flatten();
    if hwnd != 0 && drawer.is_none() {
        // Hidden or gone behind our back.
        shared.hwnd.store(0, Ordering::Release);
    }

    let mut in_zone = false;
    let mut blocked = false;
    if drawer.is_none() && config.in_zone(at.x, at.y, monitor) {
        in_zone = outer_edge(config.side, at.y, monitor);
        blocked = in_zone && screen_is_taken();
    }
    let outside = drawer.is_some_and(|d| !d.grow(MARGIN).contains(at.x, at.y));
    let sample = Sample {
        now: Instant::now(),
        x: at.x,
        y: at.y,
        in_zone,
        button_down: drawer.is_some() && button_down() || in_zone && button_down(),
        blocked,
        menu_open: outside && menu_open(),
        drawer,
    };
    Some((sample, work))
}

/// Whether no other screen lies beyond that edge: between two screens the pointer crosses the edge
/// all the time.
fn outer_edge(side: Side, y: i32, monitor: Area) -> bool {
    let x = match side {
        Side::Left => monitor.left - 1,
        Side::Right => monitor.right,
    };
    // SAFETY: a plain query for the monitor under a point.
    let beyond = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL) };
    beyond.0.is_null()
}

/// The window's rectangle if it is on screen.
fn window_area(hwnd: HWND) -> Option<Area> {
    // SAFETY: a plain query about a window handle; a handle that is gone answers false.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }
    // SAFETY: as above.
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: rect is a local the call fills.
    unsafe { GetWindowRect(hwnd, &raw mut rect) }.ok()?;
    Some(Area::from_rect(rect))
}

/// Whether any mouse button is down (the physical buttons, so swapped buttons count too).
fn button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].into_iter().any(|key| {
        // SAFETY: a plain query for a key's state.
        let state = unsafe { GetAsyncKeyState(i32::from(key.0)) };
        // The top bit says it is down.
        state < 0
    })
}

/// A game, a full-screen video or a presentation has the screen.
fn screen_is_taken() -> bool {
    // SAFETY: a plain query; it needs no setup.
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) => {
            state == QUNS_BUSY
                || state == QUNS_RUNNING_D3D_FULL_SCREEN
                || state == QUNS_PRESENTATION_MODE
        }
        Err(_) => false,
    }
}

/// Whether a menu is open somewhere (a context menu hangs above the drawer, outside it), or the
/// window in front is being moved or resized.
fn menu_open() -> bool {
    let mut info = GUITHREADINFO {
        cbSize: u32::try_from(std::mem::size_of::<GUITHREADINFO>()).unwrap_or_default(),
        ..Default::default()
    };
    // SAFETY: info is a local the call fills; thread 0 means the foreground thread.
    if unsafe { GetGUIThreadInfo(0, &raw mut info) }.is_ok() {
        let busy = GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0 | GUI_SYSTEMMENUMODE.0 | GUI_INMOVESIZE.0;
        if info.flags.0 & busy != 0 {
            return true;
        }
    }
    menu_window_visible()
}

/// Menus are top-level windows of the class `#32768`.
fn menu_window_visible() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowExW;
    let mut after: Option<HWND> = None;
    for _ in 0..8 {
        // SAFETY: a plain search among the top-level windows.
        let Ok(found) = (unsafe { FindWindowExW(None, after, w!("#32768"), None) }) else {
            return false;
        };
        // SAFETY: a plain query about a window handle.
        if unsafe { IsWindowVisible(found) }.as_bool() {
            return true;
        }
        after = Some(found);
    }
    false
}

/// Shows the drawer (making it the first time) on the screen with the pointer.
fn show(cx: &mut App, services: &Services, work: Area) {
    let (config, shared, window) = {
        let state = cx.global::<State>();
        (
            state.config.clone(),
            Arc::clone(&state.shared),
            state.window,
        )
    };
    let existing = window.and_then(|handle| {
        handle
            .update(cx, |_, window, _| explorer::Explorer::owner_from(window))
            .ok()
            .flatten()
    });
    let owner = if let Some(owner) = existing {
        Some(owner)
    } else {
        let opened = crate::app_windows::open_drawer_window(cx, services);
        cx.global_mut::<State>().window = opened;
        let owner = opened.and_then(|handle| {
            handle
                .update(cx, |_, window, _| explorer::Explorer::owner_from(window))
                .ok()
                .flatten()
        });
        if let Some(owner) = &owner {
            as_tool_window(HWND(owner.raw() as *mut _));
        }
        owner
    };
    let Some(owner) = owner else {
        log::warn!("drawer: no window to show");
        shared.pending.store(false, Ordering::Release);
        return;
    };
    let hwnd = HWND(owner.raw() as *mut _);
    place(hwnd, config.target(work));
    platform::sys::bring_to_front(owner, None);
    cx.activate(true);
    shared.hwnd.store(hwnd.0 as isize, Ordering::Release);
    shared.pending.store(false, Ordering::Release);
}

/// Hides the drawer; its tabs stay as they are.
fn hide(cx: &mut App) {
    let (shared, window) = {
        let state = cx.global::<State>();
        (Arc::clone(&state.shared), state.window)
    };
    let hwnd = shared.hwnd.swap(0, Ordering::AcqRel);
    if hwnd == 0 {
        return;
    }
    let owner = window.and_then(|handle| {
        handle
            .update(cx, |_, window, _| explorer::Explorer::owner_from(window))
            .ok()
            .flatten()
    });
    if let Some(owner) = owner {
        // SAFETY: a plain Win32 call on Arke's own window.
        let _ = unsafe { ShowWindow(HWND(owner.raw() as *mut _), SW_HIDE) };
    }
}

/// No taskbar button and no Alt-Tab entry for the drawer: it is reached from the screen's edge.
/// Done while the window is still hidden.
fn as_tool_window(hwnd: HWND) {
    // SAFETY: a plain Win32 call on Arke's own window.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    #[expect(
        clippy::cast_possible_wrap,
        reason = "Both Win32 flags (0x80 and 0x40000) fit in isize even on 32-bit targets."
    )]
    let style = (style | WS_EX_TOOLWINDOW.0 as isize) & !(WS_EX_APPWINDOW.0 as isize);
    // SAFETY: as above.
    unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style) };
}

/// Puts the window so that its content (not the invisible resize borders around it) fills
/// `target`, in front of everything, and shows it. Twice: the first move may change the window's
/// DPI and with it the frame. The window has a minimum height; when it is taller than asked, the
/// bottom stays on the bottom.
fn place(hwnd: HWND, target: Area) {
    let mut extra = (0, 0);
    for _ in 0..2 {
        let (mut frame, mut client) = (RECT::default(), RECT::default());
        // SAFETY: frame is a local the call fills.
        if unsafe { GetWindowRect(hwnd, &raw mut frame) }.is_err() {
            return;
        }
        // SAFETY: client is a local the call fills.
        if unsafe { GetClientRect(hwnd, &raw mut client) }.is_err() {
            return;
        }
        extra = (
            (frame.right - frame.left) - (client.right - client.left),
            (frame.bottom - frame.top) - (client.bottom - client.top),
        );
        // SAFETY: a plain Win32 call on Arke's own window.
        let moved = unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                target.left - extra.0 / 2,
                target.top - extra.1 / 2,
                target.right - target.left + extra.0,
                target.bottom - target.top + extra.1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
        if let Err(err) = moved {
            log::warn!("drawer: cannot place the window: {err}");
            return;
        }
    }
    let mut frame = RECT::default();
    // SAFETY: frame is a local the call fills.
    if unsafe { GetWindowRect(hwnd, &raw mut frame) }.is_err() {
        return;
    }
    let wanted_bottom = target.bottom + extra.1 / 2;
    if frame.bottom != wanted_bottom {
        // SAFETY: a plain Win32 call on Arke's own window.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                frame.left,
                frame.top + (wanted_bottom - frame.bottom),
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = Area {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };

    fn sample(now: Instant) -> Sample {
        Sample {
            now,
            x: 0,
            y: 1300,
            in_zone: true,
            button_down: false,
            blocked: false,
            menu_open: false,
            drawer: None,
        }
    }

    #[test]
    fn the_zone_is_the_lower_part_of_the_chosen_edge() {
        let left = Config::default();
        assert!(left.in_zone(0, 1439, SCREEN));
        assert!(left.in_zone(1, 1100, SCREEN));
        // 30% of 1440 is 432: the zone starts at y = 1008.
        assert!(!left.in_zone(0, 1007, SCREEN));
        assert!(!left.in_zone(2, 1300, SCREEN), "two pixels thick");
        assert!(!left.in_zone(2559, 1300, SCREEN), "the other edge");
        let right = Config {
            side: Side::Right,
            ..Config::default()
        };
        assert!(right.in_zone(2559, 1300, SCREEN));
        assert!(!right.in_zone(0, 1300, SCREEN));
    }

    #[test]
    fn the_drawer_fills_the_bottom_of_the_usable_area() {
        let work = Area {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1392,
        };
        let target = Config::default().target(work);
        assert_eq!(target.left, 0);
        assert_eq!(target.right, 2560);
        assert_eq!(target.bottom, 1392);
        // 40% of 1392.
        assert_eq!(target.top, 1392 - 556);
    }

    #[test]
    fn resting_in_the_zone_opens_it_but_a_pass_through_does_not() {
        let config = Config::default();
        let mut probe = Probe::new(&config);
        let t0 = Instant::now();
        assert_eq!(probe.step(&sample(t0)), None);
        assert_eq!(probe.step(&sample(t0 + Duration::from_millis(60))), None);
        // Gone before the dwell time is up: starts over.
        let mut away = sample(t0 + Duration::from_millis(100));
        away.in_zone = false;
        assert_eq!(probe.step(&away), None);
        assert_eq!(probe.step(&sample(t0 + Duration::from_millis(150))), None);
        assert_eq!(
            probe.step(&sample(t0 + Duration::from_millis(150 + 130))),
            Some(Action::Show)
        );
    }

    #[test]
    fn a_drag_or_a_full_screen_program_never_opens_it() {
        let config = Config::default();
        let mut probe = Probe::new(&config);
        let t0 = Instant::now();
        for ms in [0u64, 200, 400] {
            let mut dragging = sample(t0 + Duration::from_millis(ms));
            dragging.button_down = true;
            assert_eq!(probe.step(&dragging), None);
            let mut game = sample(t0 + Duration::from_millis(ms));
            game.blocked = true;
            assert_eq!(probe.step(&game), None);
        }
    }

    #[test]
    fn it_hides_after_the_pointer_has_been_out_for_a_while() {
        let config = Config::default();
        let mut probe = Probe::new(&config);
        let t0 = Instant::now();
        let drawer = Area {
            left: 0,
            top: 884,
            right: 2560,
            bottom: 1440,
        };
        let inside = |ms: u64| Sample {
            x: 800,
            y: 1200,
            drawer: Some(drawer),
            ..sample(t0 + Duration::from_millis(ms))
        };
        let outside = |ms: u64| Sample {
            x: 800,
            y: 300,
            drawer: Some(drawer),
            ..sample(t0 + Duration::from_millis(ms))
        };
        assert_eq!(probe.step(&inside(0)), None);
        assert_eq!(probe.step(&outside(100)), None);
        assert_eq!(probe.step(&outside(500)), None);
        // Back in before the delay: the clock starts over.
        assert_eq!(probe.step(&inside(600)), None);
        assert_eq!(probe.step(&outside(700)), None);
        assert_eq!(probe.step(&outside(1300)), None);
        assert_eq!(probe.step(&outside(1450)), Some(Action::Hide));
    }

    #[test]
    fn a_menu_or_a_drag_keeps_it_open() {
        let config = Config::default();
        let mut probe = Probe::new(&config);
        let t0 = Instant::now();
        let drawer = Area {
            left: 0,
            top: 884,
            right: 2560,
            bottom: 1440,
        };
        for ms in [0u64, 1000, 3000, 6000] {
            let mut menu = Sample {
                x: 800,
                y: 300,
                drawer: Some(drawer),
                ..sample(t0 + Duration::from_millis(ms))
            };
            menu.menu_open = true;
            assert_eq!(probe.step(&menu), None);
            let mut drag = Sample {
                x: 800,
                y: 300,
                drawer: Some(drawer),
                ..sample(t0 + Duration::from_millis(ms))
            };
            drag.button_down = true;
            assert_eq!(probe.step(&drag), None);
        }
    }

    #[test]
    fn the_config_file_is_optional_in_every_key() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.enabled);
        assert_eq!(config.side, Side::Left);
        let config: Config =
            serde_json::from_str(r#"{"side":"right","height_percent":500,"zone_width":0}"#)
                .unwrap();
        let config = config.clamped();
        assert_eq!(config.side, Side::Right);
        assert_eq!(config.height_percent, 90);
        assert_eq!(config.zone_width, 1);
    }
}
