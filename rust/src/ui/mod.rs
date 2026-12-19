//! `astralguard ui`: the tray icon and the dashboard window.
//!
//! A separate process from the protection service, so nothing here can hurt protection.
//! Talks to the service only through `ipc::Client` (on a worker thread, never the UI
//! thread); works, and keeps retrying, while the service is not running.
//!
//! Threads: main (eframe window), `ui-ipc` (polls the service, runs commands), `ui-tray`
//! (tray icon with its own message loop, so it keeps working while the window is hidden
//! and eframe runs no frames).
//!
//! Options:
//!   --show                 open the window even if "Open on start" is off
//!   --demo                 simulated service instead of IPC (--phase <s>, --offline,
//!                          --no-sensor: card found, pin monitor unreadable until Scan)
//!   --screenshot <png>     render, save a PNG, exit (--tab, --theme, --scale, --size WxH, --check-layout,
//!                          --confirm pause|exit|reset|calibrate|warnings|scan|scan-result)

mod backend;
mod demo;
#[cfg(target_os = "linux")]
mod host;
mod imu;
mod live;
mod log;
mod overclock;
mod prefs;
mod settings;
mod theme;
mod thermal;
mod tray;
mod update;
mod widgets;
#[cfg(windows)]
mod win;

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Layout, Margin, Pos2, RichText, Sense, Stroke, Vec2, ViewportCommand,
};

use backend::{Backend, Job, Link};
use prefs::Prefs;
use settings::{Ask, SettingsView};
use theme::Theme;
use tray::{TrayAction, TrayHandle};
use widgets as w;

use crate::protocol::{Live, Response, ResponseMode, SagStatus, ScanReport, SettingsPatch, Status, APP_NAME};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Live,
    Imu,
    Protection,
    Settings,
    Overclock,
    Log,
}

impl Tab {
    const ALL: [Tab; 6] = [Tab::Live, Tab::Overclock, Tab::Imu, Tab::Protection, Tab::Settings, Tab::Log];
    fn key(self) -> &'static str {
        match self {
            Tab::Live => "live",
            Tab::Imu => "imu",
            Tab::Protection => "protection",
            Tab::Settings => "settings",
            Tab::Overclock => "overclock",
            Tab::Log => "log",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Tab::Live => "Overview",
            Tab::Imu => "Sag",
            Tab::Protection => "Protection",
            Tab::Settings => "Settings",
            Tab::Overclock => "Overclock",
            Tab::Log => "Log",
        }
    }
    fn parse(s: &str) -> Tab {
        // The stored keys stay as they were (saved prefs, --tab); the new names are aliases.
        let s = s.to_ascii_lowercase();
        let s = match s.as_str() {
            "overview" => "live",
            "anti-sag" | "sag" => "imu",
            other => other,
        };
        Tab::ALL.into_iter().find(|t| t.key() == s).unwrap_or(Tab::Live)
    }
}

#[cfg_attr(test, derive(Clone, Debug))]
enum Confirm {
    Pause,
    Exit,
    Calibrate,
    Reset,
    Warnings(Vec<String>, Box<SettingsPatch>),
    Scan,
    ScanResult(ScanReport),
}

#[derive(Default)]
struct Opts {
    show: bool,
    demo: bool,
    offline: bool,
    no_sensor: bool,
    /// Linux: this process is the dashboard window only (see host.rs).
    window: bool,
    /// The tray click that opened this window (host.rs `action_key`).
    action: Option<String>,
    phase: Option<f64>,
    screenshot: Option<String>,
    tab: Option<String>,
    theme: Option<String>,
    scale: Option<f32>,
    size: Option<(f32, f32)>,
    confirm: Option<String>,
    /// The Overview chart's period in minutes, instead of the saved one.
    history: Option<u32>,
    /// With --screenshot: exit 3 instead of 0 when the tab does not fit the window (it would
    /// scroll). CI renders every tab this way.
    check_layout: bool,
}

impl Opts {
    fn parse(args: &[String]) -> Opts {
        let mut o = Opts::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--show" => o.show = true,
                "--demo" => o.demo = true,
                "--offline" => o.offline = true,
                "--no-sensor" => o.no_sensor = true,
                "--window" => o.window = true,
                "--action" => o.action = it.next().cloned(),
                "--phase" => o.phase = it.next().and_then(|v| v.parse().ok()),
                "--screenshot" => o.screenshot = it.next().cloned(),
                "--tab" => o.tab = it.next().cloned(),
                "--theme" => o.theme = it.next().cloned(),
                "--history" => o.history = it.next().and_then(|v| v.parse().ok()),
                "--scale" => o.scale = it.next().and_then(|v| v.parse().ok()),
                "--size" => {
                    o.size = it.next().and_then(|v| {
                        let (a, b) = v.split_once('x')?;
                        Some((a.parse().ok()?, b.parse().ok()?))
                    })
                }
                "--confirm" => o.confirm = it.next().cloned(),
                "--check-layout" => o.check_layout = true,
                _ => {}
            }
        }
        o
    }
}

/// Open a file with its default program.
pub(crate) fn open_path(path: &str) {
    #[cfg(windows)]
    win::open_path(path);
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

const DEFAULT_SIZE: Vec2 = Vec2::new(800.0, 820.0);
/// The monitor loop iterates every 0.5 s (3 s at most while it waits for a sensor): a stamp
/// older than this means it is stuck, in a driver call say.
const LOOP_STALE_SEC: f64 = 5.0;

/// The service answers, but its monitor loop has not started an iteration for `LOOP_STALE_SEC`.
fn loop_stalled(l: &Live, now: f64) -> bool {
    now - l.loop_at > LOOP_STALE_SEC
}
const MIN_SIZE: Vec2 = Vec2::new(660.0, 560.0);

/// Whether the window can keep itself above others. Wayland has no protocol for a client to
/// ask for that, and winit ignores the request there (seen on KDE Plasma, 2026-11-11), so the
/// option is hidden on a Wayland window; X11 (also XWayland via `WINIT_UNIX_BACKEND=x11`),
/// Windows and macOS honour it.
pub(crate) fn always_on_top_supported() -> bool {
    #[cfg(target_os = "linux")]
    {
        let var = |k: &str| std::env::var(k).ok();
        !runs_on_wayland(var("WAYLAND_DISPLAY").as_deref(), var("WINIT_UNIX_BACKEND").as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    true
}

/// winit picks Wayland whenever a Wayland display is there, unless told to use X11.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn runs_on_wayland(wayland_display: Option<&str>, winit_backend: Option<&str>) -> bool {
    wayland_display.is_some_and(|d| !d.is_empty()) && winit_backend != Some("x11")
}

/// The window (taskbar) icon: the app icon with a status dot in the corner, so the taskbar
/// shows the state at a glance. Falls back to the plain dot if the PNG cannot be read.
/// The window icon is sent again this long after start and after the window is shown: a
/// command sent before the native window exists is lost, and showing it can put back the
/// icon it was created with (both seen: a grey dot on a Safe guard).
const ICON_RESEND_AFTER_START: Duration = Duration::from_secs(2);
const ICON_RESEND_AFTER_SHOW: Duration = Duration::from_secs(1);
/// How often the Overview asks for the pin trend while it shows a long period: its buckets
/// are 5 s long, so faster would only repeat the same answer.
const TREND_POLL: Duration = Duration::from_secs(5);

fn icon_data(status: Status) -> Arc<egui::IconData> {
    const SIZE: u32 = 64;
    let Some(mut rgba) = app_icon_rgba(SIZE) else {
        return Arc::new(egui::IconData { rgba: tray::dot_rgba(status.color(), SIZE), width: SIZE, height: SIZE });
    };
    // A dark ring, then the status colour, centred at (46, 46).
    for (rgb, size) in [([11, 7, 38], 36), (status.color(), 30)] {
        let dot = tray::dot_rgba(rgb, size);
        let off = 46 - size / 2;
        for y in 0..size {
            for x in 0..size {
                let s = ((y * size + x) * 4) as usize;
                let d = (((y + off) * SIZE + x + off) * 4) as usize;
                let a = dot[s + 3] as f32 / 255.0;
                for c in 0..3 {
                    rgba[d + c] = (dot[s + c] as f32 * a + rgba[d + c] as f32 * (1.0 - a)).round() as u8;
                }
                rgba[d + 3] = rgba[d + 3].max(dot[s + 3]);
            }
        }
    }
    Arc::new(egui::IconData { rgba, width: SIZE, height: SIZE })
}

/// assets/icon/astralguard-64.png as RGBA8.
fn app_icon_rgba(size: u32) -> Option<Vec<u8>> {
    const PNG: &[u8] = include_bytes!("../../assets/icon/astralguard-64.png");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(PNG));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let ok = info.width == size
        && info.height == size
        && info.color_type == png::ColorType::Rgba
        && info.bit_depth == png::BitDepth::Eight;
    ok.then(|| buf[..info.buffer_size()].to_vec())
}

pub fn run(args: &[String]) -> i32 {
    let opts = Opts::parse(args);
    let shot = opts.screenshot.is_some();
    // Linux: the tray process, which starts the window as its own process when wanted.
    #[cfg(target_os = "linux")]
    if !opts.window && !opts.demo && !shot {
        return host::run(opts.show);
    }
    // The window process: closing it ends it, the tray process carries on.
    let window_process = opts.window;

    // `--show` is a user asking for the window: bring up the running one at once. Without
    // it this is the watchdog's dashboard, and a running one may just be still exiting.
    #[cfg(windows)]
    if !opts.demo && !shot {
        let wait = if opts.show { Duration::ZERO } else { Duration::from_secs(15) };
        if win::another_instance_running(wait) {
            return 0;
        }
    }

    let mut prefs = if shot { Prefs::default() } else { Prefs::load() };
    if let Some(th) = &opts.theme {
        prefs.theme = th.clone();
    }
    if let Some(tab) = &opts.tab {
        prefs.last_tab = tab.clone();
    }
    if let Some(m) = opts.history {
        prefs.history_minutes = m;
    }
    let visible = shot || opts.show || opts.demo || window_process || prefs.show_on_start;

    let link = Link::new();
    if window_process {
        link.notices.store(false, Ordering::Relaxed);
    }
    let backend: Box<dyn Backend> = if opts.demo {
        Box::new(demo::Demo::new(opts.phase.unwrap_or(52.0), opts.offline, opts.no_sensor))
    } else {
        Box::new(crate::ipc::Client::new())
    };

    let size = opts
        .size
        .map(|(w, h)| Vec2::new(w, h))
        // An empty size saved by an older version opens at the default, not the minimum.
        .or(prefs.window.filter(|g| !shot && g[2] >= 1.0 && g[3] >= 1.0).map(|g| Vec2::new(g[2], g[3])))
        .unwrap_or(DEFAULT_SIZE)
        .max(MIN_SIZE);
    let saved_pos = prefs
        .window
        .filter(|g| !shot && g[0] > -10000.0 && g[1] > -10000.0 && g[0] < 20000.0 && g[1] < 20000.0)
        .map(|g| Pos2::new(g[0], g[1]));
    let mut vp = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_app_id("astralguard")
        .with_inner_size(size)
        .with_min_inner_size(MIN_SIZE)
        .with_icon(icon_data(Status::Missing));
    if prefs.always_on_top && !shot && always_on_top_supported() {
        vp = vp.with_always_on_top();
    }
    // eframe shows the window after its first frame no matter what, so a window that
    // starts hidden is created off-screen and hidden on the second frame.
    if !visible {
        vp = vp.with_position(Pos2::new(-32000.0, -32000.0)).with_active(false);
    } else if let Some(p) = saved_pos {
        vp = vp.with_position(p);
    }
    let options =
        eframe::NativeOptions { viewport: vp, centered: saved_pos.is_none() && visible, ..Default::default() };

    let tray_handle: Arc<Mutex<Option<TrayHandle>>> = Arc::new(Mutex::new(None));
    let th = tray_handle.clone();
    let link2 = link.clone();
    let result = eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            theme::install_fonts(ctx);
            if let Some(s) = opts.scale {
                ctx.set_zoom_factor(s);
            }
            link2.set_ctx(ctx);
            let hwnd = Arc::new(AtomicIsize::new(window_handle(cc)));
            #[cfg(windows)]
            if !shot && !opts.demo {
                win::listen_for_show(hwnd.clone(), ctx.clone());
            }
            backend::start(link2.clone(), backend);
            let actions: tray::Actions = Arc::new(Mutex::new(Vec::new()));
            if window_process {
                #[cfg(target_os = "linux")]
                {
                    if let Some(a) = opts.action.as_deref().and_then(host::parse_action) {
                        actions.lock().unwrap().push(a);
                    }
                    host::listen_for_actions(link2.clone(), actions.clone());
                }
            } else if !shot {
                *th.lock().unwrap() = Some(tray::spawn(link2.clone(), actions.clone(), hwnd.clone()));
            }
            let check = prefs.check_updates && !opts.demo && !shot;
            // In a window process the tray process notifies; the banner still shows here.
            let notify: fn(&str) = if window_process { |_| {} } else { notify_update };
            let updates = update::Updates::spawn(ctx.clone(), check, notify);
            let mut app = App::new(ctx, link2, actions, hwnd, prefs, opts, visible, saved_pos);
            app.updates = Some(updates);
            app.close_quits = window_process;
            Ok(Box::new(app))
        }),
    );
    link.quit.store(true, Ordering::Relaxed);
    if let Some(t) = tray_handle.lock().unwrap().take() {
        t.join();
    }
    match result {
        #[cfg(target_os = "linux")]
        Ok(()) if link.guard_stopped.load(Ordering::Relaxed) => host::EXIT_GUARD_STOPPED,
        Ok(()) => 0,
        Err(e) => {
            eprintln!("astralguard ui: {e}");
            1
        }
    }
}

/// A desktop notification for a newly found release.
/// The window geometry to remember, [x, y, w, h]: None keeps what was saved. An off-screen
/// position (a hidden start) is not remembered, nor an empty size: a window hidden to the tray
/// can report 0 x 0, which would then open at the minimum size instead of the person's own.
fn geometry(outer: Option<egui::Rect>, inner: Option<egui::Rect>, saved: Option<[f32; 4]>) -> Option<[f32; 4]> {
    let (o, i) = (outer?, inner?);
    if o.min.x <= -10000.0 || o.min.y <= -10000.0 {
        return None;
    }
    let (w, h) = if i.width() >= 1.0 && i.height() >= 1.0 {
        (i.width(), i.height())
    } else {
        // Keep the saved size, or none yet: the default then.
        let g = saved.filter(|g| g[2] >= 1.0 && g[3] >= 1.0)?;
        (g[2], g[3])
    };
    Some([o.min.x, o.min.y, w, h])
}

fn notify_update(version: &str) {
    let title = format!("{APP_NAME} update");
    let msg = format!("Version {version} is available. Open the dashboard to download it.");
    #[cfg(windows)]
    crate::platform::toast(&title, &msg);
    #[cfg(not(windows))]
    {
        let _ = notify_rust::Notification::new().summary(&title).body(&msg).show();
    }
}

fn window_handle(cc: &eframe::CreationContext) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

struct Shot {
    path: String,
    ready_frames: u32,
    requested: bool,
    check_layout: bool,
    /// How far the tab's content ran past the window on the last frame, px (0 = it fits):
    /// below it (the tab scrolls) and to the right of it (a card wider than its column).
    overflow: f32,
    overflow_x: f32,
    /// Filled by the screenshot callback once the frame is captured.
    image: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
}

struct App {
    link: Arc<Link>,
    actions: tray::Actions,
    // The native window: titlebar theme and show/hide go through it on Windows.
    #[cfg_attr(not(windows), allow(dead_code))]
    hwnd: Arc<AtomicIsize>,
    prefs: Prefs,
    theme: Theme,
    theme_applied: Option<(String, Theme)>,
    next_theme_poll: Instant,
    tab: Tab,
    thermal: thermal::Thermal,
    /// The pin chart's hour of 5 s buckets, while it shows more than five minutes.
    trend: Vec<crate::protocol::PinBucket>,
    /// When the trend was last asked for; None asks at the next tick.
    trend_at: Option<Instant>,
    settings: SettingsView,
    overclock: overclock::OverclockView,
    log: log::LogView,
    confirm: Option<Confirm>,
    frame: u64,
    start_hidden: bool,
    restore_pos: Option<Pos2>,
    shown: bool,
    quitting: bool,
    exit_pending: bool,
    icon_status: Option<Status>,
    /// When to send the window icon again even if the status has not changed.
    icon_resend_at: Option<Instant>,
    flash: Option<(String, Instant)>,
    /// A sensor scan is in flight (the button shows Scanning...).
    scanning: bool,
    /// The scan popup's "scan automatically next time" toggle.
    scan_auto: bool,
    /// This process is only the window (Linux): closing it quits instead of hiding.
    close_quits: bool,
    shot: Option<Shot>,
    live: Option<Arc<Live>>,
    connected: bool,
    started: Instant,
    updates: Option<update::Updates>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: &egui::Context,
        link: Arc<Link>,
        actions: tray::Actions,
        hwnd: Arc<AtomicIsize>,
        prefs: Prefs,
        opts: Opts,
        visible: bool,
        saved_pos: Option<Pos2>,
    ) -> App {
        let theme = theme::preset(&prefs.theme);
        let tab = Tab::parse(&prefs.last_tab);
        let confirm = match opts.confirm.as_deref() {
            Some("pause") => Some(Confirm::Pause),
            Some("exit") => Some(Confirm::Exit),
            Some("reset") => Some(Confirm::Reset),
            Some("calibrate") => Some(Confirm::Calibrate),
            Some("scan") => Some(Confirm::Scan),
            Some("scan-result") => Some(Confirm::ScanResult(ScanReport {
                found: true,
                message: "Pin monitor on /dev/i2c-9 (\"NVIDIA i2c adapter 1 at 1:00.0\"), saved.".into(),
                lines: vec![
                    "/dev/i2c-9 NVIDIA i2c adapter 1 at 1:00.0: pin monitor: rail 12.10-12.10 V, 1.00 g".into(),
                    "/dev/i2c-10 NVIDIA i2c adapter 2 at 1:00.0: nothing at 0x2B".into(),
                ],
            })),
            Some("warnings") => Some(Confirm::Warnings(
                crate::config::check(
                    &Default::default(),
                    &SettingsPatch { threshold_amps: Some(11.0), ..Default::default() },
                )
                .1,
                Box::default(),
            )),
            _ => None,
        };
        let mut app = App {
            link,
            actions,
            hwnd,
            prefs,
            theme,
            theme_applied: None,
            next_theme_poll: Instant::now(),
            tab,
            thermal: Default::default(),
            trend: Vec::new(),
            trend_at: None,
            settings: SettingsView::default(),
            overclock: Default::default(),
            log: Default::default(),
            confirm,
            frame: 0,
            start_hidden: !visible,
            restore_pos: saved_pos,
            shown: true,
            quitting: false,
            exit_pending: false,
            icon_status: None,
            icon_resend_at: Some(Instant::now() + ICON_RESEND_AFTER_START),
            flash: None,
            scanning: false,
            scan_auto: false,
            close_quits: false,
            shot: opts.screenshot.map(|path| Shot {
                path,
                ready_frames: 0,
                requested: false,
                check_layout: opts.check_layout,
                overflow: 0.0,
                overflow_x: 0.0,
                image: Arc::default(),
            }),
            live: None,
            connected: false,
            started: Instant::now(),
            updates: None,
        };
        app.apply_theme(ctx);
        app
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn hwnd(&self) -> isize {
        self.hwnd.load(Ordering::Relaxed)
    }

    /// Re-resolve the theme when the preference changed, or (for "system") every 3 s.
    fn apply_theme(&mut self, ctx: &egui::Context) {
        let key_changed = self.theme_applied.as_ref().is_none_or(|(k, _)| *k != self.prefs.theme);
        let poll = self.prefs.theme == "system" && Instant::now() >= self.next_theme_poll;
        if !key_changed && !poll {
            return;
        }
        self.next_theme_poll = Instant::now() + Duration::from_secs(3);
        let t = theme::preset(&self.prefs.theme);
        if !key_changed && self.theme_applied.as_ref().is_some_and(|(_, th)| *th == t) {
            return;
        }
        self.theme = t;
        theme::apply(ctx, &t);
        #[cfg(windows)]
        win::set_dark_titlebar(self.hwnd(), t.dark);
        self.theme_applied = Some((self.prefs.theme.clone(), t));
    }

    fn save_geometry(&mut self, ctx: &egui::Context) {
        if self.shot.is_some() {
            return;
        }
        let (outer, inner, minimized) =
            ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect, i.viewport().minimized));
        if minimized == Some(true) {
            return;
        }
        if let Some(g) = geometry(outer, inner, self.prefs.window) {
            self.prefs.window = Some(g);
        }
        self.prefs.last_tab = self.tab.key().into();
    }

    fn save_prefs(&self) {
        // Never from a test: it would overwrite the person's own ui.json.
        if self.shot.is_none() && !cfg!(test) {
            self.prefs.save();
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        win::show_window(self.hwnd());
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.shown = true;
        self.icon_resend_at = Some(Instant::now() + ICON_RESEND_AFTER_SHOW);
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.save_geometry(ctx);
        self.save_prefs();
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        self.shown = false;
    }

    /// For --check-layout: how far a tab's content ran past its scroll area this frame.
    fn note_overflow<R>(&mut self, out: &egui::scroll_area::ScrollAreaOutput<R>) {
        if let Some(shot) = &mut self.shot {
            shot.overflow = (out.content_size.y - out.inner_rect.height()).max(0.0);
            shot.overflow_x = (out.content_size.x - out.inner_rect.width()).max(0.0);
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        if self.shown {
            self.save_geometry(ctx);
        }
        self.save_prefs();
        self.quitting = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn send(&self, job: Job) {
        self.link.send(job);
    }

    fn handle_ask(&mut self, ask: Ask) {
        match ask {
            Ask::Job(j) => self.send(j),
            Ask::ConfirmWarnings(ws, p) => self.confirm = Some(Confirm::Warnings(ws, Box::new(p))),
            Ask::ConfirmReset => self.confirm = Some(Confirm::Reset),
            Ask::ConfirmCalibrate => self.confirm = Some(Confirm::Calibrate),
        }
    }

    fn handle_done(&mut self, ctx: &egui::Context) {
        for (job, result) in self.link.take_done() {
            if let Some(ask) = self.settings.on_done(&job, &result) {
                self.handle_ask(ask);
            }
            self.overclock.on_done(&job, &result);
            self.log.on_done(&job, &result);
            match (&job, &result) {
                (Job::Exit, _) => {
                    self.link.guard_stopped.store(true, Ordering::Relaxed);
                    self.quit(ctx);
                }
                (Job::SetPaused(_) | Job::ImuFast(_) | Job::Calibrate, Err(e)) => {
                    self.flash = Some((e.clone(), Instant::now()));
                }
                (Job::Calibrate, Ok(_)) => {
                    self.flash = Some(("Calibrating · takes about 10 s".into(), Instant::now()));
                }
                (Job::ScanSensor, Ok(Response::Scan { report })) => {
                    self.scanning = false;
                    self.confirm = Some(Confirm::ScanResult(report.clone()));
                }
                (Job::PinTrend, Ok(Response::PinTrend { buckets })) => self.trend = buckets.clone(),
                (Job::ScanSensor, other) => {
                    self.scanning = false;
                    let msg = match other {
                        Err(e) => e.clone(),
                        Ok(r) => format!("unexpected answer to the scan: {r:?}"),
                    };
                    self.flash = Some((msg, Instant::now()));
                }
                _ => {}
            }
        }
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        let actions = std::mem::take(&mut *self.actions.lock().unwrap());
        for a in actions {
            self.show_window(ctx);
            match a {
                TrayAction::Open => {}
                TrayAction::OpenLogTab => self.tab = Tab::Log,
                TrayAction::ConfirmPause => self.confirm = Some(Confirm::Pause),
                TrayAction::ConfirmExit => self.confirm = Some(Confirm::Exit),
            }
        }
    }

    fn window_events(&mut self, ctx: &egui::Context) {
        // Shown behind eframe's back (tray thread, second instance): tell winit, so a
        // later hide is not a no-op.
        #[cfg(windows)]
        if !self.shown && win::is_visible(self.hwnd()) {
            self.shown = true;
            self.icon_resend_at = Some(Instant::now() + ICON_RESEND_AFTER_SHOW);
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        }
        if self.start_hidden && self.frame == 2 {
            self.start_hidden = false;
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.shown = false;
            match self.restore_pos {
                Some(p) => ctx.send_viewport_cmd(ViewportCommand::OuterPosition(p)),
                None => {
                    // centre on the primary monitor when first shown
                    if let Some(m) = ctx.input(|i| i.viewport().monitor_size) {
                        let s = ctx.input(|i| i.viewport().inner_rect.map(|r| r.size())).unwrap_or(DEFAULT_SIZE);
                        let p = ((m - s) / 2.0).max(Vec2::ZERO);
                        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(p.to_pos2()));
                    }
                }
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if self.prefs.close_action == "exit" {
                self.confirm = Some(Confirm::Exit);
            } else if self.close_quits {
                self.quit(ctx);
            } else if self.shot.is_none() {
                self.hide_window(ctx);
            }
        }
        if self.prefs.minimize_to_tray && self.shown && ctx.input(|i| i.viewport().minimized) == Some(true) {
            if self.close_quits {
                self.quit(ctx);
            } else {
                self.hide_window(ctx);
            }
        }
        self.link.window_visible.store(self.shown, Ordering::Relaxed);
        self.link.fast.store(self.tab == Tab::Imu, Ordering::Relaxed);
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(shot) = &mut self.shot else { return };
        ctx.request_repaint();
        // live data in, and a moment for slower answers (autostart, log)
        let ready = (self.live.is_some() && self.started.elapsed() > Duration::from_millis(1200))
            || self.started.elapsed() > Duration::from_secs(3);
        if ready {
            shot.ready_frames += 1;
        }
        if shot.ready_frames == 8 && !shot.requested {
            shot.requested = true;
            let slot = shot.image.clone();
            let repaint = ctx.clone();
            ctx.send_viewport_cmd(ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                *slot.lock().unwrap() = Some(img);
                repaint.request_repaint();
            })));
        }
        let image = shot.image.lock().unwrap().take();
        if let Some(img) = image {
            let path = shot.path.clone();
            if let Err(e) = save_png(&path, &img) {
                eprintln!("screenshot: {e}");
            }
            if shot.check_layout && (shot.overflow > 0.5 || shot.overflow_x > 0.5) {
                let tab = self.tab.key();
                if shot.overflow > 0.5 {
                    eprintln!("layout: {path}: the {tab} tab scrolls ({:.0} px more than the window)", shot.overflow);
                }
                if shot.overflow_x > 0.5 {
                    eprintln!("layout: {path}: the {tab} tab is {:.0} px wider than the window", shot.overflow_x);
                }
                std::process::exit(3);
            }
            self.quit(ctx);
        }
    }
}

fn save_png(path: &str, img: &egui::ColorImage) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let resolution = img.resolution();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), resolution[0] as u32, resolution[1] as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let data: Vec<u8> = img.pixels().iter().flat_map(|c| [c.r(), c.g(), c.b()]).collect();
    writer.write_image_data(&data).map_err(|e| e.to_string())
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.background.to_normalized_gamma_f32()
    }

    // Everything but drawing: also runs while the window is hidden (the tray, the service link).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
        let ctx = ui.ctx().clone();
        self.modals(&ctx);
    }
}

impl App {
    /// eframe's logic() without its Frame, so a test can drive whole frames headless.
    fn tick(&mut self, ctx: &egui::Context) {
        self.frame += 1;
        self.apply_theme(ctx);

        let (live, connected) = self.link.live();
        self.live = live;
        self.connected = connected;

        self.handle_tray(ctx);
        self.handle_done(ctx);
        self.window_events(ctx);

        let status = tray::icon_status(self.live.as_deref(), self.connected);
        let resend = self.icon_resend_at.is_some_and(|at| Instant::now() >= at);
        if self.icon_status != Some(status) || resend {
            self.icon_status = Some(status);
            if resend {
                self.icon_resend_at = None;
            }
            let icon = icon_data(status);
            #[cfg(windows)]
            win::set_taskbar_icon(self.hwnd(), &icon.rgba, icon.width, icon.height);
            ctx.send_viewport_cmd(ViewportCommand::Icon(Some(icon)));
        }
        self.settings.sync(self.live.as_ref().map(|l| &l.settings));
        if self.tab == Tab::Settings && self.connected && self.settings.autostart == settings::Autostart::Unknown {
            self.settings.autostart = settings::Autostart::Busy;
            self.send(Job::AutostartGet);
        }

        self.screenshot(ctx);
        // the GPU's state is read only while this tab is on screen
        if self.tab == Tab::Overclock && self.shown && self.connected {
            if self.overclock.poll_due() {
                self.send(Job::OverclockStatus);
            }
            if self.overclock.live_due() {
                self.send(Job::OverclockLive);
            }
        }
        // the hour of pin trend, only while the chart shows a period longer than the live history
        if self.tab == Tab::Live
            && self.shown
            && self.connected
            && live::period(self.prefs.history_minutes) > live::FINE_MINUTES
            && self.trend_at.is_none_or(|at| at.elapsed() >= TREND_POLL)
        {
            self.trend_at = Some(Instant::now());
            self.send(Job::PinTrend);
        }
        if self.tab == Tab::Log && self.shown {
            let link = self.link.clone();
            self.log.tick(&mut |j| link.send(j));
        }
        ctx.request_repaint_after(Duration::from_millis(1000));
    }
}

// ---------------------------------------------------------------------------- drawing

impl App {
    fn draw(&mut self, root: &mut egui::Ui) {
        let ctx = &root.ctx().clone();
        let t = self.theme;
        let live = self.live.clone();
        let l = live.as_deref();

        egui::Panel::top("header")
            .frame(egui::Frame::new().fill(t.background).inner_margin(Margin {
                left: 16,
                right: 16,
                top: 12,
                bottom: 0,
            }))
            .show_separator_line(false)
            .show(root, |ui| {
                self.header(ui, &t, l);
                self.banners(ui, &t, l);
                self.sensor_banner(ui, &t, l);
                self.update_banner(ui, &t);
                self.tab_bar(ui, &t);
            });

        if self.tab == Tab::Protection {
            egui::Panel::bottom("settings_bar")
                .frame(egui::Frame::new().fill(t.background).inner_margin(Margin {
                    left: 16,
                    right: 16,
                    top: 8,
                    bottom: 10,
                }))
                .show_separator_line(false)
                .show(root, |ui| {
                    let r = ui.max_rect();
                    ui.painter().line_segment(
                        [Pos2::new(r.min.x - 16.0, r.min.y - 8.0), Pos2::new(r.max.x + 16.0, r.min.y - 8.0)],
                        Stroke::new(1.0_f32, t.border),
                    );
                    if let Some(ask) = self.settings.bottom_bar(ui, &t, self.connected) {
                        self.handle_ask(ask);
                    }
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(t.background).inner_margin(Margin {
                left: 16,
                right: 16,
                top: 12,
                bottom: 12,
            }))
            .show(root, |ui| match self.tab {
                Tab::Live => {
                    let mut minutes = live::period(self.prefs.history_minutes);
                    let out = egui::ScrollArea::vertical().id_salt("live").auto_shrink([false, false]).show(ui, |ui| {
                        let chart = live::Chart { minutes: &mut minutes, trend: &self.trend };
                        live::show(ui, &t, l, self.prefs.connector_mirror, &mut self.thermal, chart)
                    });
                    self.note_overflow(&out);
                    if minutes != self.prefs.history_minutes {
                        self.prefs.history_minutes = minutes;
                        self.trend_at = None;
                        self.save_prefs();
                    }
                    if out.inner {
                        self.tab = Tab::Protection;
                    }
                }
                Tab::Imu => {
                    let out = egui::ScrollArea::vertical()
                        .id_salt("imu")
                        .auto_shrink([false, false])
                        .show(ui, |ui| imu::show(ui, &t, l));
                    self.note_overflow(&out);
                    match out.inner {
                        Some(imu::ImuAction::Fast(s)) => self.send(Job::ImuFast(s)),
                        Some(imu::ImuAction::Calibrate) => self.confirm = Some(Confirm::Calibrate),
                        Some(imu::ImuAction::Edit) => self.tab = Tab::Protection,
                        None => {}
                    }
                }
                Tab::Protection | Tab::Settings => {
                    let protection = self.tab == Tab::Protection;
                    let card_mm = l.map(|l| l.card_length_mm).unwrap_or(0.0);
                    let out =
                        egui::ScrollArea::vertical().id_salt("settings").auto_shrink([false, false]).show(ui, |ui| {
                            self.settings.show(ui, &t, &mut self.prefs, card_mm, self.updates.as_ref(), protection)
                        });
                    self.note_overflow(&out);
                    let (ask, changed) = out.inner;
                    if let Some(ask) = ask {
                        self.handle_ask(ask);
                    }
                    if changed {
                        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if self.prefs.always_on_top {
                            egui::WindowLevel::AlwaysOnTop
                        } else {
                            egui::WindowLevel::Normal
                        }));
                        self.apply_theme(ctx);
                        self.save_prefs();
                        if let Some(u) = &self.updates {
                            u.set_enabled(self.prefs.check_updates);
                        }
                    }
                }
                Tab::Overclock => {
                    let out = egui::ScrollArea::vertical()
                        .id_salt("overclock")
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.overclock.ui(ui, &t, l));
                    self.note_overflow(&out);
                    if let Some(job) = out.inner {
                        self.send(job);
                    }
                }
                Tab::Log => {
                    let path = l.map(|l| l.log_path.clone()).unwrap_or_default();
                    let link = self.link.clone();
                    self.log.show(ui, &t, &path, &mut |j| link.send(j));
                }
            });
    }

    fn header(&mut self, ui: &mut egui::Ui, t: &Theme, l: Option<&Live>) {
        let (status_text, detail, color) = match l {
            Some(l) if self.connected => {
                let st = if l.paused { Status::Paused } else { l.status };
                (st.text().to_string(), Some(st.detail()), w::rgb(st.color()))
            }
            _ if self.started.elapsed() < Duration::from_millis(1500) && !self.connected => {
                ("Connecting…".to_string(), None, t.muted())
            }
            _ => ("Unknown".to_string(), Some("service not running"), t.muted()),
        };
        ui.horizontal(|ui| {
            ui.set_min_height(40.0);
            let (r, _) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 9.0, color.gamma_multiply(0.22));
            ui.painter().circle_filled(r.center(), 5.5, color);
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new(&status_text).font(theme::semibold(18.0)).color(t.text));
                let card = l.map(|l| l.card.as_str()).filter(|c| !c.is_empty()).unwrap_or("No card");
                let ver =
                    l.map(|l| l.version.as_str()).filter(|v| !v.is_empty()).unwrap_or(crate::protocol::APP_VERSION);
                let sub = match detail {
                    Some(d) => format!("{d} · {card} · v{ver}"),
                    None => format!("{card} · v{ver}"),
                };
                ui.label(RichText::new(sub).size(12.0).color(t.muted()));
                // The system it runs on: what a bug report needs first.
                let system: Vec<&str> = l
                    .map(|l| [l.os.as_str(), l.driver.as_str()])
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                if !system.is_empty() {
                    ui.label(RichText::new(system.join(" · ")).size(12.0).color(t.muted()));
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let paused = l.is_some_and(|l| l.paused);
                let label = if paused { "Resume protection" } else { "Pause protection" };
                let b = if paused {
                    egui::Button::new(RichText::new(label).color(Color32::WHITE))
                        .fill(w::rgb(Status::Paused.color()))
                        .stroke(Stroke::NONE)
                } else {
                    egui::Button::new(label)
                };
                if ui.add_enabled(self.connected, b.min_size(Vec2::new(86.0, 30.0))).clicked() {
                    if paused {
                        self.send(Job::SetPaused(false));
                    } else {
                        self.confirm = Some(Confirm::Pause);
                    }
                }
                if let Some((msg, at)) = &self.flash {
                    if at.elapsed() < Duration::from_secs(6) {
                        ui.label(RichText::new(msg).size(12.0).color(t.muted()));
                    } else {
                        self.flash = None;
                    }
                }
            });
        });
        ui.add_space(8.0);
    }

    /// "Pin sensor not reading" with Scan, while the service says a supported card is there
    /// but its pin monitor gives no valid data. Without it the user only sees Unknown and
    /// has no way to know a scan would fix it.
    fn sensor_banner(&mut self, ui: &mut egui::Ui, t: &Theme, l: Option<&Live>) {
        let Some(l) = l.filter(|l| self.connected && l.sensor_scan_suggested && !l.paused) else { return };
        let c = t.danger;
        egui::Frame::new()
            .fill(t.tint_bg(c))
            .stroke(Stroke::new(1.0_f32, c.gamma_multiply(0.45)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin { left: 10, right: 10, top: 4, bottom: 4 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                    ui.painter().rect_filled(r, 1.5, c);
                    ui.label(RichText::new("Pin sensor not reading").font(theme::semibold(13.0)).color(t.text));
                    ui.label(RichText::new("· not protected; press Scan to find it").size(13.0).color(t.muted()))
                        .on_hover_text(&l.sensor_problem);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if self.scanning { "Scanning..." } else { "Scan" };
                        if ui.add_enabled(!self.scanning, egui::Button::new(label).small()).clicked() {
                            self.scan_auto = l.settings.sensor_auto_scan;
                            self.confirm = Some(Confirm::Scan);
                        }
                    });
                });
            });
        ui.add_space(6.0);
    }

    /// "Update available" with Download / Skip, unless the user skipped that version.
    fn update_banner(&mut self, ui: &mut egui::Ui, t: &Theme) {
        let Some(update::UpdateState::Available { version, url }) = self.updates.as_ref().map(|u| u.state()) else {
            return;
        };
        if version == self.prefs.skipped_update {
            return;
        }
        let c = t.accent;
        egui::Frame::new()
            .fill(t.tint_bg(c))
            .stroke(Stroke::new(1.0_f32, c.gamma_multiply(0.45)))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin { left: 10, right: 10, top: 4, bottom: 4 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                    ui.painter().rect_filled(r, 1.5, c);
                    ui.label(RichText::new("Update available").font(theme::semibold(13.0)).color(t.text));
                    ui.label(
                        RichText::new(format!("· v{version} (running v{})", crate::protocol::APP_VERSION))
                            .size(13.0)
                            .color(t.muted()),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Skip").clicked() {
                            self.prefs.skipped_update = version.clone();
                            self.save_prefs();
                        }
                        if ui.small_button("Download").clicked() {
                            update::open_url(&url);
                        }
                    });
                });
            });
        ui.add_space(6.0);
    }

    fn banners(&self, ui: &mut egui::Ui, t: &Theme, l: Option<&Live>) {
        let mut list: Vec<(Color32, String, &str)> = Vec::new();
        match l {
            Some(l) if self.connected => {
                if l.status == Status::Shutdown {
                    list.push((t.danger, "Shutting down".into(), ""));
                } else if loop_stalled(l, w::now()) {
                    list.push((t.danger, "Guard loop not responding".into(), "protection may be stalled"));
                }
                if l.paused {
                    list.push((w::rgb(Status::Paused.color()), "Paused".into(), "the connector is not protected"));
                } else if l.engaged {
                    let since = l.engaged_at.map(|a| w::mmss(w::now() - a)).unwrap_or_default();
                    list.push((
                        t.danger,
                        format!("GPU limited · tier {} · {since}", l.engaged_tier.unwrap_or(1)),
                        "save your work and check the cable",
                    ));
                }
                if l.imbalance_active && !l.paused {
                    list.push((t.pending, "Pin imbalance".into(), "check the plug is fully seated"));
                }
                if matches!(l.sag_status, SagStatus::Warning | SagStatus::Serious) {
                    list.push((t.pending, "GPU sag".into(), "add a support bracket, or recalibrate if moved"));
                }
                if l.effective_shutdown_only && l.settings.response_mode == ResponseMode::Tiered {
                    list.push((t.pending, "GPU limiting unavailable".into(), "tiers go straight to shutdown"));
                }
            }
            _ if self.started.elapsed() >= Duration::from_millis(1500) => {
                list.push((t.danger, "Guard service not running".into(), "retrying"));
            }
            _ => {}
        }
        for (c, head, tail) in list {
            egui::Frame::new()
                .fill(t.tint_bg(c))
                .stroke(Stroke::new(1.0_f32, c.gamma_multiply(0.45)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin { left: 10, right: 10, top: 6, bottom: 6 })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                        ui.painter().rect_filled(r, 1.5, c);
                        ui.label(RichText::new(head).font(theme::semibold(13.0)).color(t.text));
                        if !tail.is_empty() {
                            ui.label(RichText::new(format!("· {tail}")).size(13.0).color(t.muted()));
                        }
                    });
                });
            ui.add_space(6.0);
        }
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui, t: &Theme) {
        ui.add_space(2.0);
        let full = ui.available_width();
        let (bar, _) = ui.allocate_exact_size(Vec2::new(full, 34.0), Sense::hover());
        let p = ui.painter().clone();
        p.line_segment(
            [Pos2::new(bar.min.x - 16.0, bar.max.y - 0.5), Pos2::new(bar.max.x + 16.0, bar.max.y - 0.5)],
            Stroke::new(1.0_f32, t.border),
        );
        let mut x = bar.min.x;
        for tab in Tab::ALL {
            let selected = self.tab == tab;
            // a dot while the Protection tab holds edits that are not applied
            let label = if tab == Tab::Protection && self.settings.dirty() {
                format!("{} •", tab.label())
            } else {
                tab.label().to_string()
            };
            let g =
                p.layout_no_wrap(label, if selected { theme::semibold(14.0) } else { theme::regular(14.0) }, t.text);
            let r = egui::Rect::from_min_size(Pos2::new(x, bar.min.y), Vec2::new(g.size().x + 24.0, bar.height()));
            let resp = ui.interact(r, ui.scope_id().with(tab.key()), Sense::click());
            let color = if selected {
                t.text
            } else if resp.hovered() {
                theme::lerp(t.muted(), t.text, 0.5)
            } else {
                t.muted()
            };
            p.galley(Pos2::new(r.center().x - g.size().x / 2.0, r.center().y - g.size().y / 2.0 - 1.0), g, color);
            if selected {
                p.rect_filled(
                    egui::Rect::from_min_max(
                        Pos2::new(r.min.x + 8.0, r.max.y - 2.5),
                        Pos2::new(r.max.x - 8.0, r.max.y),
                    ),
                    1.0,
                    t.accent,
                );
            }
            if resp.clicked() && !selected {
                self.tab = tab;
                self.prefs.last_tab = tab.key().into();
                match tab {
                    Tab::Settings => self.settings.autostart = settings::Autostart::Unknown,
                    Tab::Overclock => self.overclock.opened(),
                    Tab::Log => self.log.force_refresh(),
                    _ => {}
                }
            }
            x = r.max.x;
        }
    }

    fn modals(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &self.confirm else { return };
        let t = self.theme;
        // Information only (the scan result): one button, nothing to cancel.
        let info_only = matches!(confirm, Confirm::ScanResult(_));
        let (title, body, ok, danger): (&str, Vec<String>, &str, bool) = match confirm {
            Confirm::Pause => (
                "Pause protection?",
                vec![
                    "The connector is not protected while paused, and a GPU limit in place is released.".into(),
                    "The overclock is not affected: it stays applied and keeps following its settings.".into(),
                ],
                "Pause protection",
                true,
            ),
            Confirm::Exit => (
                "Exit AstralGuard?",
                vec!["The connector is not protected until the guard is started again.".into()],
                "Exit",
                true,
            ),
            Confirm::Calibrate => (
                "Calibrate sag baseline?",
                vec![
                    "Sag is measured from the card's position now. Calibrate after installing the card or its support, or after moving the PC.".into(),
                    "Leave the PC where it normally stands and untouched; it takes about 10 s.".into(),
                ],
                "Calibrate",
                false,
            ),
            Confirm::Reset => (
                "Reset to defaults?",
                vec!["Every protection setting returns to its default.".into()],
                "Reset",
                false,
            ),
            Confirm::Warnings(ws, _) => ("Reduced protection", ws.clone(), "Apply anyway", true),
            Confirm::Scan => (
                "Scan for the pin sensor?",
                vec![
                    "The guard looks for the card's pin monitor on each of the card's own I2C buses (address 0x2B, reads only) and keeps the one that shows 12 V on every pin and matches the card's power draw.".into(),
                    "Takes a few seconds.".into(),
                ],
                "Scan",
                false,
            ),
            Confirm::ScanResult(r) => (
                if r.found { "Pin sensor found" } else { "Pin sensor not found" },
                std::iter::once(r.message.clone()).chain(r.lines.iter().cloned()).collect(),
                "OK",
                false,
            ),
        };
        let mut result: Option<bool> = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm"))
            .frame(
                egui::Frame::new()
                    .fill(t.surface)
                    .stroke(Stroke::new(1.0_f32, t.border))
                    .corner_radius(10)
                    .inner_margin(20),
            )
            .backdrop_color(Color32::from_black_alpha(140))
            .show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new(title).font(theme::semibold(16.0)).color(t.text));
                ui.add_space(6.0);
                for line in &body {
                    ui.label(RichText::new(line).color(t.muted()));
                    ui.add_space(2.0);
                }
                if matches!(confirm, Confirm::Scan) {
                    ui.add_space(8.0);
                    ui.checkbox(&mut self.scan_auto, RichText::new("Scan automatically next time").color(t.text));
                    ui.label(RichText::new(settings::AUTO_SCAN_WHY).size(12.0).color(t.muted()));
                }
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let fill = if danger { t.danger } else { t.accent };
                    if ui
                        .add(
                            egui::Button::new(RichText::new(ok).color(Color32::WHITE))
                                .fill(fill)
                                .stroke(Stroke::NONE)
                                .min_size(Vec2::new(92.0, 30.0)),
                        )
                        .clicked()
                    {
                        result = Some(true);
                    }
                    if !info_only && ui.add(egui::Button::new("Cancel").min_size(Vec2::new(80.0, 30.0))).clicked() {
                        result = Some(false);
                    }
                });
            });
        if modal.should_close() && result.is_none() {
            result = Some(false);
        }
        if let Some(yes) = result {
            self.answer(ctx, yes);
        }
    }

    /// The person answered the open confirmation: only a yes does anything.
    fn answer(&mut self, ctx: &egui::Context, yes: bool) {
        let confirm = self.confirm.take();
        if !yes {
            return;
        }
        match confirm {
            Some(Confirm::Pause) => self.send(Job::SetPaused(true)),
            Some(Confirm::Exit) => {
                if self.connected && !self.exit_pending {
                    self.exit_pending = true;
                    self.send(Job::Exit);
                } else {
                    self.quit(ctx);
                }
            }
            Some(Confirm::Calibrate) => self.send(Job::Calibrate),
            Some(Confirm::Reset) => self.send(Job::ResetDefaults),
            Some(Confirm::Scan) => {
                let current = self.live.as_ref().is_some_and(|l| l.settings.sensor_auto_scan);
                if self.scan_auto != current {
                    self.send(Job::Apply(SettingsPatch {
                        sensor_auto_scan: Some(self.scan_auto),
                        ..Default::default()
                    }));
                }
                self.scanning = true;
                self.send(Job::ScanSensor);
            }
            Some(Confirm::ScanResult(_)) => {}
            Some(Confirm::Warnings(_, patch)) => {
                self.settings.apply_confirmed();
                self.send(Job::Apply(*patch));
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_options() {
        let args: Vec<String> = "--demo --phase 67 --tab overclock --theme oled --size 660x820 --scale 1.5 \
                                 --confirm pause --history 60 --check-layout --screenshot out.png --bogus"
            .split_whitespace()
            .map(Into::into)
            .collect();
        let o = Opts::parse(&args);
        assert!(o.demo && o.check_layout && !o.show && !o.offline);
        assert_eq!(o.phase, Some(67.0));
        assert_eq!((o.tab.as_deref(), o.theme.as_deref()), (Some("overclock"), Some("oled")));
        assert_eq!((o.size, o.scale), (Some((660.0, 820.0)), Some(1.5)));
        assert_eq!((o.confirm.as_deref(), o.screenshot.as_deref()), (Some("pause"), Some("out.png")));
        assert_eq!(o.history, Some(60));
        let o = Opts::parse(&[
            "--size".into(),
            "800".into(),
            "--phase".into(),
            "soon".into(),
            "--history".into(),
            "1h".into(),
        ]);
        assert_eq!((o.size, o.phase, o.history), (None, None, None), "a malformed value is ignored, not a crash");
        let o = Opts::parse(&["--window".into(), "--action".into(), "log".into(), "--show".into()]);
        assert!(o.window && o.show);
        assert_eq!(o.action.as_deref(), Some("log"));
    }

    #[test]
    fn the_window_remembers_a_real_size_and_position_only() {
        let rect = |x: f32, y: f32, w: f32, h: f32| Some(egui::Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h)));
        let saved = Some([10.0, 20.0, 900.0, 840.0]);
        assert_eq!(
            geometry(rect(100.0, 50.0, 820.0, 860.0), rect(108.0, 80.0, 800.0, 820.0), saved),
            Some([100.0, 50.0, 800.0, 820.0])
        );
        // Hidden to the tray, the window reports 0 x 0: the size stays what it was.
        assert_eq!(
            geometry(rect(748.9, 208.0, 0.0, 0.0), rect(748.9, 208.0, 0.0, 0.0), saved),
            Some([748.9, 208.0, 900.0, 840.0])
        );
        assert_eq!(
            geometry(rect(748.9, 208.0, 0.0, 0.0), rect(748.9, 208.0, 0.0, 0.0), None),
            None,
            "no size yet: the default"
        );
        assert_eq!(
            geometry(rect(1.0, 1.0, 0.0, 0.0), rect(1.0, 1.0, 0.0, 0.0), Some([748.9, 208.0, 0.0, 0.0])),
            None,
            "a 0 x 0 saved by an older version is not carried on"
        );
        assert_eq!(
            geometry(rect(-32000.0, -32000.0, 800.0, 820.0), rect(0.0, 0.0, 800.0, 820.0), saved),
            None,
            "off-screen"
        );
        assert_eq!(geometry(None, rect(0.0, 0.0, 800.0, 820.0), saved), None);
    }

    #[test]
    fn always_on_top_is_hidden_only_on_a_wayland_window() {
        assert!(runs_on_wayland(Some("wayland-0"), None));
        assert!(!runs_on_wayland(Some("wayland-0"), Some("x11")), "XWayland honours it");
        assert!(!runs_on_wayland(None, None), "an X11 session");
        assert!(!runs_on_wayland(Some(""), None));
    }

    #[test]
    fn the_guard_loop_counts_as_stalled_after_five_seconds() {
        let live = |loop_at: f64| Live { loop_at, ..Live::default() };
        assert!(!loop_stalled(&live(1000.0), 1000.4));
        assert!(!loop_stalled(&live(1000.0), 1005.0), "exactly 5 s is not yet stalled");
        assert!(loop_stalled(&live(1000.0), 1005.1));
        assert!(loop_stalled(&live(1000.0), 1600.0));
    }
}

/// Whole frames of the dashboard against the demo service, headless: every tab, theme and
/// confirmation drawn without a window. CI's screenshot job checks how they look; this
/// checks the drawing code runs (no panic, no empty frame) wherever cargo test runs.
#[cfg(test)]
mod render_tests {
    use super::*;
    use crate::protocol::Request;

    struct Rig {
        app: App,
        ctx: egui::Context,
        link: Arc<Link>,
        sent: Arc<Mutex<Vec<Request>>>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.link.quit.store(true, Ordering::Relaxed);
        }
    }

    /// The demo service, with every request the dashboard sent written down.
    struct Recorder {
        demo: demo::Demo,
        sent: Arc<Mutex<Vec<Request>>>,
    }

    impl Backend for Recorder {
        fn request(&mut self, req: &Request) -> Result<Response, String> {
            self.sent.lock().unwrap().push(req.clone());
            self.demo.request(req)
        }
    }

    fn rig(phase: f64, offline: bool, tab: Tab, theme: &str, confirm: Option<&str>) -> Rig {
        let link = Link::new();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let demo = demo::Demo::new(phase, offline, false);
        backend::start(link.clone(), Box::new(Recorder { demo, sent: sent.clone() }));
        let until = Instant::now() + Duration::from_secs(10);
        while !offline && link.live().0.is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let ctx = egui::Context::default();
        let prefs = Prefs { last_tab: tab.key().into(), theme: theme.into(), ..Prefs::default() };
        let opts = Opts { demo: true, confirm: confirm.map(Into::into), ..Opts::default() };
        let app = App::new(&ctx, link.clone(), Arc::default(), Arc::new(AtomicIsize::new(0)), prefs, opts, true, None);
        Rig { app, ctx, link, sent }
    }

    impl Rig {
        /// `n` frames at `size`, a little apart so the demo answers what the tab asked for.
        fn frames(&mut self, n: usize, size: Vec2) {
            for _ in 0..n {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
                    ..Default::default()
                };
                let app = &mut self.app;
                let mut out = self.ctx.run_ui(input, |ui| {
                    let ctx = ui.ctx().clone();
                    app.tick(&ctx);
                    app.draw(ui);
                    app.modals(&ctx);
                });
                assert!(!out.shapes.is_empty(), "an empty frame");
                // No GPU to upload fonts and images to.
                out.textures_delta.clear();
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }

    #[test]
    fn every_tab_draws_idle_and_while_protecting() {
        for phase in [35.0, 67.0] {
            for tab in Tab::ALL {
                let mut r = rig(phase, false, tab, "dark", None);
                r.frames(4, DEFAULT_SIZE);
                assert!(r.app.connected, "{tab:?}: the demo answered");
                r.frames(2, MIN_SIZE);
            }
        }
    }

    #[test]
    fn every_theme_draws() {
        for (key, _) in theme::PRESETS {
            let mut r = rig(35.0, false, Tab::Live, key, None);
            r.frames(2, DEFAULT_SIZE);
            if key != "system" {
                assert_eq!(r.app.theme, theme::preset(key), "{key}");
            }
        }
    }

    #[test]
    fn every_confirmation_draws() {
        for confirm in ["pause", "exit", "reset", "calibrate", "scan", "scan-result", "warnings"] {
            let mut r = rig(35.0, false, Tab::Protection, "dark", Some(confirm));
            r.frames(2, DEFAULT_SIZE);
            assert!(r.app.confirm.is_some(), "{confirm}: still open, nobody answered");
        }
    }

    #[test]
    fn tray_actions_open_the_window_where_they_ask() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.app.shown = false;
        r.app.actions.lock().unwrap().push(tray::TrayAction::OpenLogTab);
        r.frames(1, DEFAULT_SIZE);
        assert!(r.app.shown, "every tray action shows the window");
        assert_eq!(r.app.tab, Tab::Log);
        r.app.actions.lock().unwrap().push(tray::TrayAction::ConfirmPause);
        r.frames(1, DEFAULT_SIZE);
        assert!(matches!(r.app.confirm, Some(Confirm::Pause)), "pausing from the tray asks first");
        r.app.confirm = None;
        r.app.actions.lock().unwrap().push(tray::TrayAction::ConfirmExit);
        r.frames(1, DEFAULT_SIZE);
        assert!(matches!(r.app.confirm, Some(Confirm::Exit)), "so does exiting");
    }

    impl Rig {
        /// One frame in which the window system reports `info` (a close click, a minimize).
        fn frame_with(&mut self, info: egui::ViewportInfo) {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, DEFAULT_SIZE)),
                ..Default::default()
            };
            input.viewports.insert(egui::ViewportId::ROOT, info);
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| {
                let ctx = ui.ctx().clone();
                app.tick(&ctx);
                app.draw(ui);
                app.modals(&ctx);
            });
            out.textures_delta.clear();
        }

        /// One frame with these input events (a pointer moving, a button pressed).
        fn frame_events(&mut self, events: Vec<egui::Event>) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, DEFAULT_SIZE)),
                events,
                ..Default::default()
            };
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| {
                let ctx = ui.ctx().clone();
                app.tick(&ctx);
                app.draw(ui);
                app.modals(&ctx);
            });
            out.textures_delta.clear();
        }

        /// A left click at `at`, the way a mouse gives it: move there, press, release.
        fn click(&mut self, at: Pos2) {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame_events(vec![egui::Event::PointerMoved(at)]);
            self.frame_events(vec![button(true)]);
            self.frame_events(vec![button(false)]);
        }

        fn trend_asks(&self) -> usize {
            self.sent.lock().unwrap().iter().filter(|q| matches!(q, Request::PinTrend)).count()
        }

        fn close_click(&mut self) {
            self.frame_with(egui::ViewportInfo { events: vec![egui::ViewportEvent::Close], ..Default::default() });
        }
    }

    #[test]
    fn closing_the_window_hides_it_and_the_guard_keeps_running() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.frames(1, DEFAULT_SIZE);
        assert!(r.app.shown);
        r.close_click();
        assert!(!r.app.shown, "hidden to the tray");
        assert!(!r.app.quitting && r.app.confirm.is_none());
        assert!(!r.link.guard_stopped.load(Ordering::Relaxed));
    }

    #[test]
    fn closing_with_exit_chosen_asks_before_the_guard_stops() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.app.prefs.close_action = "exit".into();
        r.close_click();
        assert!(matches!(r.app.confirm, Some(Confirm::Exit)), "stopping protection is never one click");
        assert!(!r.app.quitting && r.app.shown);
    }

    #[test]
    fn the_window_process_quits_on_close_and_leaves_the_guard_to_its_tray() {
        // Linux: the window is its own process (ui --window); the tray host stays.
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.app.close_quits = true;
        r.close_click();
        assert!(r.app.quitting, "this window process ends");
        assert!(!r.link.guard_stopped.load(Ordering::Relaxed), "the guard does not");
    }

    #[test]
    fn minimizing_goes_to_the_tray_only_when_chosen() {
        let minimized = || egui::ViewportInfo { minimized: Some(true), ..Default::default() };
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.frame_with(minimized());
        assert!(r.app.shown, "an ordinary minimize");
        r.app.prefs.minimize_to_tray = true;
        r.frame_with(minimized());
        assert!(!r.app.shown, "to the tray");
        assert!(!r.app.quitting);
    }

    #[test]
    fn a_weaker_setting_opens_the_reduced_protection_confirmation() {
        let mut r = rig(35.0, false, Tab::Protection, "dark", None);
        r.frames(1, DEFAULT_SIZE);
        let patch = SettingsPatch { threshold_amps: Some(12.0), ..Default::default() };
        let warnings = vec!["Raising the threshold reduces protection".to_string()];
        finish(&mut r, Job::Check(patch.clone()), Ok(Response::Check { errors: vec![], warnings }));
        match &r.app.confirm {
            Some(Confirm::Warnings(ws, p)) => {
                assert_eq!(**p, patch, "the confirmation carries exactly the checked change");
                assert!(ws[0].starts_with("Raising the threshold"));
            }
            _ => panic!("the dashboard must ask before a weaker setting is applied"),
        }
    }

    impl Rig {
        /// The requests (by op name) that act on the guard, sent after `answer`, waiting for
        /// the backend thread to pass them on; the polling is left out.
        fn sent_after(&mut self, answer: impl FnOnce(&mut App, &egui::Context)) -> Vec<String> {
            self.sent.lock().unwrap().clear();
            let ctx = self.ctx.clone();
            answer(&mut self.app, &ctx);
            std::thread::sleep(Duration::from_millis(300));
            let ops = |r: &Request| serde_json::to_value(r).unwrap()["op"].as_str().unwrap().to_string();
            let sent: Vec<String> = self.sent.lock().unwrap().iter().map(ops).collect();
            let acts = ["set_paused", "calibrate_sag", "reset_defaults", "check", "apply", "exit", "scan_sensor"];
            sent.into_iter().filter(|op| acts.contains(&op.as_str())).collect()
        }
    }

    #[test]
    fn a_confirmation_does_its_thing_only_on_yes() {
        let mut r = rig(35.0, false, Tab::Protection, "dark", None);
        r.frames(2, DEFAULT_SIZE);
        let patch = SettingsPatch { threshold_amps: Some(12.0), ..Default::default() };
        let cases: [(Confirm, &[&str]); 5] = [
            (Confirm::Pause, &["set_paused"]),
            (Confirm::Calibrate, &["calibrate_sag"]),
            (Confirm::Reset, &["reset_defaults"]),
            (Confirm::Warnings(vec!["weaker".into()], Box::new(patch)), &["apply"]),
            (Confirm::Exit, &["exit"]),
        ];
        for (confirm, expect) in cases {
            let name = format!("{confirm:?}");
            r.app.confirm = Some(confirm.clone());
            let no = r.sent_after(|app, ctx| app.answer(ctx, false));
            assert!(no.is_empty(), "{name}: Cancel sent {no:?}");
            assert!(r.app.confirm.is_none(), "{name}: closed");
            r.app.confirm = Some(confirm);
            let yes = r.sent_after(|app, ctx| app.answer(ctx, true));
            assert_eq!(yes, expect, "{name}");
        }
        assert!(r.app.exit_pending, "Exit waits for the service to stop before the window goes");
        assert!(!r.app.quitting);
    }

    #[test]
    fn a_confirmed_pause_asks_for_pause_not_resume() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.frames(1, DEFAULT_SIZE);
        r.app.confirm = Some(Confirm::Pause);
        r.sent_after(|app, ctx| app.answer(ctx, true));
        let paused: Vec<bool> = r
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|q| match q {
                Request::SetPaused { paused } => Some(*paused),
                _ => None,
            })
            .collect();
        assert_eq!(paused, [true]);
    }

    #[test]
    fn exit_without_the_service_just_closes_the_window() {
        let mut r = rig(35.0, true, Tab::Live, "dark", None);
        r.frames(1, DEFAULT_SIZE);
        assert!(!r.app.connected);
        r.app.confirm = Some(Confirm::Exit);
        let sent = r.sent_after(|app, ctx| app.answer(ctx, true));
        assert!(!sent.contains(&"exit".to_string()), "{sent:?}");
        assert!(r.app.quitting);
    }

    #[test]
    fn escape_cancels_a_confirmation() {
        let mut r = rig(35.0, false, Tab::Live, "dark", Some("pause"));
        r.frames(1, DEFAULT_SIZE);
        r.sent.lock().unwrap().clear();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, DEFAULT_SIZE)),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
            ..Default::default()
        };
        let app = &mut r.app;
        let mut out = r.ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            app.tick(&ctx);
            app.draw(ui);
            app.modals(&ctx);
        });
        out.textures_delta.clear();
        assert!(r.app.confirm.is_none(), "closed");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!r.sent.lock().unwrap().iter().any(|q| matches!(q, Request::SetPaused { .. })), "and not paused");
    }

    fn finish(r: &mut Rig, job: Job, result: Result<Response, String>) {
        r.link.shared.lock().unwrap().done.push((job, result));
        r.frames(1, DEFAULT_SIZE);
    }

    #[test]
    fn finished_jobs_show_their_outcome() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        finish(&mut r, Job::Calibrate, Ok(Response::Ok));
        assert!(r.app.flash.as_ref().unwrap().0.starts_with("Calibrating"));
        finish(&mut r, Job::SetPaused(true), Err("Access is denied".into()));
        assert_eq!(r.app.flash.as_ref().unwrap().0, "Access is denied");

        r.app.scanning = true;
        let report = ScanReport { found: true, message: "saved".into(), lines: vec![] };
        finish(&mut r, Job::ScanSensor, Ok(Response::Scan { report }));
        assert!(!r.app.scanning);
        assert!(matches!(&r.app.confirm, Some(Confirm::ScanResult(rep)) if rep.found));
        r.app.confirm = None;
        r.app.scanning = true;
        finish(&mut r, Job::ScanSensor, Err("timed out".into()));
        assert!(!r.app.scanning, "the button comes back even when the scan failed");
        assert_eq!(r.app.flash.as_ref().unwrap().0, "timed out");

        finish(&mut r, Job::Exit, Ok(Response::Ok));
        assert!(r.app.quitting && r.link.guard_stopped.load(Ordering::Relaxed), "Exit stopped the guard: quit too");
    }

    #[test]
    fn the_overview_draws_every_period_and_asks_for_the_trend_only_for_the_long_ones() {
        for m in live::PERIODS {
            let mut r = rig(35.0, false, Tab::Live, "dark", None);
            r.app.prefs.history_minutes = m;
            r.frames(5, DEFAULT_SIZE);
            let asked = r.sent.lock().unwrap().iter().filter(|q| matches!(q, Request::PinTrend)).count();
            if m > live::FINE_MINUTES {
                assert_eq!(asked, 1, "{m} min: once, then every 5 s");
                assert!(!r.app.trend.is_empty(), "{m} min: the demo's hour arrived");
            } else {
                assert_eq!(asked, 0, "{m} min: the live history is enough");
            }
        }
    }

    #[test]
    fn clicking_a_period_switches_the_chart_and_fetches_the_hour_at_once() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.frames(2, DEFAULT_SIZE);
        assert_eq!(r.app.prefs.history_minutes, 5);
        let buttons = live::DRAWN.with(|d| d.borrow().buttons.clone());
        assert_eq!(buttons.iter().map(|b| b.0).collect::<Vec<_>>(), live::PERIODS, "one button per period");
        assert!(buttons.windows(2).all(|w| w[0].1.max.x <= w[1].1.min.x), "side by side, not overlapping");
        let hour = buttons.iter().find(|b| b.0 == 60).unwrap().1;
        r.click(hour.center());
        assert_eq!(r.app.prefs.history_minutes, 60, "the choice is kept for next time (ui.json)");
        r.frames(3, DEFAULT_SIZE);
        assert_eq!(r.trend_asks(), 1, "asked for at once, not after the 5 s wait");
        assert!(!r.app.trend.is_empty());

        // a click next to the buttons changes nothing
        r.click(hour.right_center() + Vec2::new(200.0, 0.0));
        assert_eq!(r.app.prefs.history_minutes, 60);
        let one = live::DRAWN.with(|d| d.borrow().buttons.clone()).into_iter().find(|b| b.0 == 1).unwrap().1;
        r.click(one.center());
        assert_eq!(r.app.prefs.history_minutes, 1);
    }

    #[test]
    fn the_hour_is_asked_for_again_every_five_seconds_while_shown() {
        let mut r = rig(35.0, false, Tab::Live, "dark", None);
        r.app.prefs.history_minutes = 30;
        r.frames(3, DEFAULT_SIZE);
        assert_eq!(r.trend_asks(), 1);
        r.frames(2, DEFAULT_SIZE);
        assert_eq!(r.trend_asks(), 1, "not every frame");
        r.app.trend_at = Instant::now().checked_sub(TREND_POLL + Duration::from_millis(100));
        r.frames(2, DEFAULT_SIZE);
        assert_eq!(r.trend_asks(), 2, "again after 5 s");
        // hidden, or on another tab: not at all
        r.app.trend_at = Instant::now().checked_sub(TREND_POLL * 2);
        r.app.tab = Tab::Imu;
        r.frames(2, DEFAULT_SIZE);
        assert_eq!(r.trend_asks(), 2, "only while the Overview is on screen");
    }

    #[test]
    fn the_peak_dot_sits_in_the_plot_and_the_legend_names_it() {
        for m in [5, 60] {
            let mut r = rig(35.0, false, Tab::Live, "dark", None);
            r.app.prefs.history_minutes = m;
            r.frames(5, DEFAULT_SIZE);
            let d = live::DRAWN.with(|d| d.borrow().clone());
            let (plot, dot) = (d.plot.expect("a plot"), d.peak_dot.expect("a peak in the demo's history"));
            assert!(plot.expand(0.5).contains(dot), "{m} min: {dot:?} outside {plot:?}");
            let legend = d.legend.expect("a legend entry");
            assert!(legend.starts_with("peak ") && legend.contains(" A · Pin"), "{legend}");
            // the demo's cycle tops out above tier 1 at every period: the dot is on the high side
            assert!(dot.y < plot.center().y, "{m} min: the peak is the top of the chart, {dot:?} in {plot:?}");
        }
    }

    #[test]
    fn every_tab_draws_without_the_service() {
        for tab in Tab::ALL {
            let mut r = rig(35.0, true, tab, "light", None);
            r.frames(3, DEFAULT_SIZE);
            assert!(!r.app.connected, "{tab:?}");
        }
    }
}
