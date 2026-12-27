//! The icon on Linux: a StatusNotifierItem on the session bus (KDE, COSMIC
//! and most panels; GNOME with the AppIndicator extension), with its menu.
//! The details window is another process of the same exe (`--flyout`, see
//! `flyout`), started on a click and gone when it closes.
//!
//! Threads: the item's (`ksni` answers the panel on it and calls into
//! [`Icon`]), the source's, and the main one, which sleeps on a channel.
//! Everything that changes the icon from outside a panel's call goes
//! through that channel, and so does anything slow: a UHQ switch restarts
//! WirePlumber the first time and may wait for the buds to come back.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossc_pipewire::uhq::{self, Mode};
use crossc_status::CodecMode;
use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem};

use crate::args::{Args, flyout_args};
use crate::click::{Click, click, menu_open};
use crate::view::{self, Feed, Platform};
use crate::{autostart, demo, icon, source};

const P: Platform = Platform::Linux;
/// The demo's states change at most this often.
const DEMO_TICK: Duration = Duration::from_millis(500);
/// How long a flyout that was asked to close is given before it is killed.
const CLOSE_WAIT: Duration = Duration::from_millis(500);
/// The sizes the icon is offered in; the panel takes the one that fits.
const SIZES: [usize; 6] = [16, 22, 24, 32, 48, 64];

/// What the UHQ entries of the menu ask for, in the order they are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Uhq {
    Auto,
    On,
    Off,
}

const UHQ_ENTRIES: [(Uhq, &str); 3] = [
    (Uhq::Auto, "Auto: UHQ for audio above 48 kHz"),
    (Uhq::On, "UHQ 96 kHz"),
    (Uhq::Off, "HiFi 48 kHz"),
];

/// What the main thread is woken for.
enum Event {
    Feed(Feed),
    Switch(Uhq),
    Switched(Result<(), String>),
    Quit,
}

/// The entry that is in effect: auto while its service runs, else what the
/// buds are on. `None`: no buds on SSC, so neither.
pub fn uhq_now(auto: bool, feed: &Feed) -> Option<Uhq> {
    if auto {
        return Some(Uhq::Auto);
    }
    let Feed::Live(s) = feed else {
        return None;
    };
    let mut modes = s
        .devices
        .iter()
        .filter_map(|d| d.link.as_ref())
        .map(|l| l.mode);
    let any_uhq = modes.clone().any(|m| m == CodecMode::Uhq);
    modes
        .next()
        .map(|_| if any_uhq { Uhq::On } else { Uhq::Off })
}

/// Whether the panel the icon sits on is dark. `scheme` is the desktop's
/// `color-scheme` setting (1: dark, 2: light, 0: no preference). GNOME's
/// top bar is dark whatever the setting says.
pub fn panel_is_dark(desktop: &str, scheme: Option<u32>) -> bool {
    desktop.to_ascii_uppercase().contains("GNOME") || scheme != Some(2)
}

/// The `color-scheme` setting, asked of the desktop portal. `None`: no
/// portal, or no `busctl` to ask with.
fn color_scheme() -> Option<u32> {
    let out = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
            "Read",
            "ss",
            "org.freedesktop.appearance",
            "color-scheme",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    // "v v u 1"
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

fn dark_panel() -> bool {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    panel_is_dark(&desktop, color_scheme())
}

/// `crossc-cli`, whose `uhq watch` the auto mode's service runs: next to
/// this program, else on the PATH.
fn find_cli(exe: &Path) -> Option<PathBuf> {
    let beside = exe.parent().map(|d| d.join("crossc-cli"));
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join("crossc-cli"));
    beside.into_iter().chain(on_path).find(|p| p.is_file())
}

fn switch(exe: &Path, to: Uhq) -> Result<(), String> {
    match to {
        Uhq::On => uhq::apply(Mode::On),
        Uhq::Off => uhq::apply(Mode::Off),
        Uhq::Auto => {
            let cli = find_cli(exe).ok_or(
                "auto mode needs crossc-cli, which is neither next to crossc-tray nor on the PATH",
            )?;
            uhq::apply(Mode::Auto { watcher: &cli })
        }
    }
}

/// Put `text` on the clipboard with the first clipboard tool there is
/// (a tray icon has no window to own a selection with).
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    const TOOLS: [&[&str]; 3] = [
        &["wl-copy"],
        &["xclip", "-selection", "clipboard"],
        &["xsel", "--clipboard", "--input"],
    ];
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    for tool in TOOLS.iter().skip(usize::from(!wayland)) {
        let Ok(mut child) = Command::new(tool[0])
            .args(&tool[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        // wl-copy and xclip stay behind as the selection's owner; the
        // process that is waited for is the one that hands over to them.
        if wrote && child.wait().is_ok_and(|s| s.success()) {
            return Ok(());
        }
    }
    Err("copying needs wl-copy (wl-clipboard), xclip or xsel".into())
}

/// The flyout's process, and when it ended.
struct Flyout {
    child: Child,
    started: Instant,
    /// Set by a thread that waits for the process's stdout to close.
    ended: Arc<Mutex<Option<Instant>>>,
}

struct Icon {
    args: Args,
    exe: PathBuf,
    feed: Feed,
    dark: bool,
    /// The UHQ auto service runs.
    auto: bool,
    /// A UHQ switch is under way.
    switching: bool,
    /// What the last menu action could not do.
    problem: Option<String>,
    autostart: bool,
    flyout: Option<Flyout>,
    /// When the demo started, Unix ms.
    demo_epoch: u64,
    events: Sender<Event>,
}

impl Icon {
    /// (for how long the flyout's process has lived, if it does; how long
    /// ago the last one ended)
    fn flyout_state(&mut self) -> (Option<Duration>, Option<Duration>) {
        let Some(f) = &mut self.flyout else {
            return (None, None);
        };
        match f.child.try_wait() {
            Ok(None) => (Some(f.started.elapsed()), None),
            _ => {
                let ended = f.ended.lock().ok().and_then(|e| *e);
                (None, ended.map(|t| t.elapsed()))
            }
        }
    }

    /// Close the flyout by closing its stdin, which it ends on (see
    /// `flyout::quit_when_stdin_closes`); killed only if it does not.
    fn close_flyout(&mut self) {
        let Some(mut f) = self.flyout.take() else {
            return;
        };
        drop(f.child.stdin.take());
        let asked = Instant::now();
        while asked.elapsed() < CLOSE_WAIT {
            if !matches!(f.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = f.child.kill();
        let _ = f.child.wait();
    }

    /// A click on the icon, or "Open details".
    fn toggle_flyout(&mut self, from_menu: bool) {
        let (running, closed_ago) = self.flyout_state();
        let what = if from_menu {
            menu_open(running)
        } else {
            click(running, closed_ago)
        };
        match what {
            Click::Close => self.close_flyout(),
            Click::Nothing => {}
            Click::Open => {
                // No anchor: the compositor places the window.
                let spawned = Command::new(&self.exe)
                    .args(flyout_args(&self.args, None, self.demo_epoch))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn();
                let Ok(mut child) = spawned else {
                    return;
                };
                let ended = Arc::new(Mutex::new(None));
                if let Some(mut stdout) = child.stdout.take() {
                    let ended = ended.clone();
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut stdout.by_ref(), &mut std::io::sink());
                        if let Ok(mut e) = ended.lock() {
                            *e = Some(Instant::now());
                        }
                    });
                }
                self.flyout = Some(Flyout {
                    child,
                    started: Instant::now(),
                    ended,
                });
            }
        }
    }

    fn refresh_settings(&mut self) {
        self.auto = !self.args.demo && uhq::auto_active();
        self.autostart = autostart::dir().is_some_and(|d| autostart::enabled(&d, &self.exe));
    }
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        "crossc-tray".into()
    }

    fn title(&self) -> String {
        "crossc".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let glyph = view::glyph(&self.feed);
        SIZES
            .iter()
            .map(|&size| ksni::Icon {
                width: size as i32,
                height: size as i32,
                data: icon::render(glyph, size, self.dark).to_argb(),
            })
            .collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "crossc".into(),
            description: view::tooltip(P, &self.feed),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.toggle_flyout(false);
    }

    fn menu_about_to_show(&mut self) {
        self.refresh_settings();
        self.dark = dark_panel();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, activate: fn(&mut Icon)| -> MenuItem<Self> {
            StandardItem {
                label: label.into(),
                activate: Box::new(activate),
                ..Default::default()
            }
            .into()
        };
        let note = |label: String| -> MenuItem<Self> {
            StandardItem {
                label,
                enabled: false,
                ..Default::default()
            }
            .into()
        };
        let now = uhq_now(self.auto, &self.feed);
        let can_switch = !self.switching && !self.args.demo;
        let mut menu = vec![
            item("Open details", |t| t.toggle_flyout(true)),
            item("Copy details", |t| {
                t.problem = copy_to_clipboard(&view::report(P, &t.feed)).err();
            }),
            MenuItem::Separator,
        ];
        if self.switching {
            menu.push(note("Switching…".into()));
        }
        if let Some(problem) = &self.problem {
            menu.push(note(problem.clone()));
        }
        menu.push(
            RadioGroup {
                // Past the end: none of them.
                selected: UHQ_ENTRIES
                    .iter()
                    .position(|(u, _)| Some(*u) == now)
                    .unwrap_or(UHQ_ENTRIES.len()),
                select: Box::new(|t: &mut Icon, i| {
                    if let Some((to, _)) = UHQ_ENTRIES.get(i) {
                        t.switching = true;
                        t.problem = None;
                        let _ = t.events.send(Event::Switch(*to));
                    }
                }),
                options: UHQ_ENTRIES
                    .iter()
                    .map(|(_, label)| RadioItem {
                        label: (*label).into(),
                        enabled: can_switch,
                        ..Default::default()
                    })
                    .collect(),
            }
            .into(),
        );
        menu.extend([
            MenuItem::Separator,
            CheckmarkItem {
                label: "Start on login".into(),
                checked: self.autostart,
                activate: Box::new(|t: &mut Icon| {
                    let done = autostart::dir()
                        .ok_or_else(|| "no home directory to put the autostart entry in".into())
                        .and_then(|d| autostart::set(&d, &t.exe, !t.autostart));
                    t.problem = done.err();
                    t.refresh_settings();
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item("Exit", |t| {
                let _ = t.events.send(Event::Quit);
            }),
        ]);
        menu
    }

    /// Stay when the panel's tray goes away: it may come back.
    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        true
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Take the single-instance lock. `None`: another tray of this kind runs
/// in this session. Without a runtime directory there is nothing to lock
/// in, and the lock is taken for granted.
fn single_instance(demo: bool) -> Option<Option<File>> {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        return Some(None);
    };
    let name = if demo {
        "crossc-tray-demo.lock"
    } else {
        "crossc-tray.lock"
    };
    let Ok(file) = File::create(dir.join(name)) else {
        return Some(None);
    };
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => None,
        _ => Some(Some(file)),
    }
}

/// Run the tray icon until "Exit". Returns the process's exit code.
pub fn run(args: Args) -> i32 {
    let Some(_instance) = single_instance(args.demo) else {
        return 0; // already running: nothing to do
    };
    let Ok(exe) = std::env::current_exe() else {
        return 1;
    };
    let (events, inbox) = mpsc::channel();
    let demo = args.demo;
    let demo_epoch = args.demo_epoch.unwrap_or_else(unix_ms);
    let mut icon = Icon {
        args,
        exe: exe.clone(),
        feed: Feed::Connecting,
        dark: dark_panel(),
        auto: false,
        switching: false,
        problem: None,
        autostart: false,
        flyout: None,
        demo_epoch,
        events: events.clone(),
    };
    icon.refresh_settings();
    let demo_state = icon.args.demo_state.clone();
    // The panel may not be up yet at login: wait for it rather than give up.
    let handle = match icon.assume_sni_available(true).spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("crossc-tray: cannot put an icon in the panel: {e}");
            return 1;
        }
    };

    // Where the states come from.
    let _client = if demo {
        let events = events.clone();
        std::thread::spawn(move || {
            loop {
                let elapsed = unix_ms().saturating_sub(demo_epoch);
                let feed = match &demo_state {
                    Some(name) => demo::state(P, name, elapsed),
                    None => Some(demo::feed_at(P, elapsed)),
                };
                if let Some(feed) = feed
                    && events.send(Event::Feed(feed)).is_err()
                {
                    return;
                }
                std::thread::sleep(DEMO_TICK);
            }
        });
        None
    } else {
        let events = events.clone();
        Some(source::connect(move |feed| {
            let _ = events.send(Event::Feed(feed));
        }))
    };

    for event in inbox {
        match event {
            Event::Feed(feed) => {
                handle.update(|t| {
                    if t.feed != feed {
                        t.feed = feed;
                    }
                });
            }
            Event::Switch(to) => {
                let (events, exe) = (events.clone(), exe.clone());
                std::thread::spawn(move || {
                    let _ = events.send(Event::Switched(switch(&exe, to)));
                });
            }
            Event::Switched(done) => {
                handle.update(|t| {
                    t.switching = false;
                    t.problem = done.err();
                    t.refresh_settings();
                });
            }
            Event::Quit => break,
        }
    }
    handle.update(Icon::close_flyout);
    handle.shutdown().wait();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_uhq_entry_in_effect() {
        let live = |name| demo::state(P, name, 0).unwrap();
        assert_eq!(uhq_now(true, &live("hifi")), Some(Uhq::Auto));
        assert_eq!(uhq_now(true, &Feed::Connecting), Some(Uhq::Auto));
        assert_eq!(uhq_now(false, &live("uhq")), Some(Uhq::On));
        assert_eq!(uhq_now(false, &live("hifi")), Some(Uhq::Off));
        assert_eq!(uhq_now(false, &live("idle")), Some(Uhq::Off));
        assert_eq!(uhq_now(false, &live("two")), Some(Uhq::On));
        for none in ["off", "nobuds", "other"] {
            assert_eq!(uhq_now(false, &live(none)), None, "{none}");
        }
    }

    #[test]
    fn the_icon_is_drawn_for_the_panel_it_sits_on() {
        assert!(panel_is_dark("COSMIC", None));
        assert!(panel_is_dark("KDE", Some(0)));
        assert!(panel_is_dark("KDE", Some(1)));
        assert!(!panel_is_dark("KDE", Some(2)));
        assert!(!panel_is_dark("COSMIC", Some(2)));
        assert!(panel_is_dark("ubuntu:GNOME", Some(2)));
    }
}
