//! crossc-tray: an icon in the notification area that shows what crossc
//! is sending to the Galaxy Buds, and a flyout with the details.
//!
//! It runs as the logged-on user, not elevated. On Windows everything it
//! shows comes from the service over the status pipe (`crossc-status`); it
//! never touches the driver, the service or HKEY_LOCAL_MACHINE. On Linux
//! there is no service: crossc is a codec plugin inside PipeWire, and what
//! is shown is read off the PipeWire graph (`crossc-pipewire`).
//!
//! * `view`: state in, text out (which icon, tooltip, cards, clipboard
//!   text, where the flyout goes). Pure, and the one place that words
//!   things, per platform.
//! * `icon`: the icon's pixels, drawn in code.
//! * `tray`: the icon, its menu, starting the flyout (Win32, or a
//!   StatusNotifierItem on Linux).
//! * `flyout`: the details window (GPUI), a process of its own that lives
//!   only while it is open.
//! * `source`: where the states come from (the service's pipe, or the
//!   PipeWire graph).
//! * `click`: what a click on the icon does to the flyout.
//! * `autostart`: starting at logon (HKCU Run value, or XDG autostart).
//! * `demo`: made-up states for looking at all of it without buds.
//! * `args`: the command line (see there for the hidden switches).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// The pure modules are complete on every platform; what only the other one's windows use is unused here.
#![cfg_attr(not(windows), allow(dead_code))]

mod args;
mod autostart;
mod click;
mod demo;
#[cfg(any(windows, target_os = "linux"))]
mod flyout;
mod icon;
#[cfg(windows)]
mod source;
#[cfg(target_os = "linux")]
#[path = "source_linux.rs"]
mod source;
#[cfg(windows)]
mod tray;
#[cfg(target_os = "linux")]
#[path = "tray_linux.rs"]
mod tray;
mod view;

/// In the release build (GUI subsystem) stdout goes nowhere; reuse the console of the shell that started us.
#[cfg(windows)]
fn attach_parent_console() {
    #[cfg(not(debug_assertions))]
    // SAFETY: plain call.
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// The state `--print-once` prints: a demo state, or what the source says
/// right now.
#[cfg(any(windows, target_os = "linux"))]
fn feed_once(args: &args::Args) -> view::Feed {
    if args.demo {
        let name = args.demo_state.as_deref().unwrap_or("uhq");
        return demo::state(view::Platform::HOST, name, 0).unwrap_or(view::Feed::Connecting);
    }
    #[cfg(windows)]
    {
        use crossc_status::pipe::read_once;
        use std::time::Duration;
        let trust = source::trust(args.pipe.as_deref());
        let pipe = args.pipe.as_deref().unwrap_or(crossc_status::PIPE_NAME);
        match read_once(pipe, Duration::from_secs(5), trust) {
            Ok(s) => view::Feed::Live(Box::new(s)),
            Err(p) => match source::outage(&p) {
                Some(o) => view::Feed::Down(o),
                None => view::Feed::Connecting,
            },
        }
    }
    #[cfg(target_os = "linux")]
    source::read_once()
}

/// `--print-once`: one status as text. 0: there was one.
#[cfg(any(windows, target_os = "linux"))]
fn print_once(args: &args::Args) -> i32 {
    #[cfg(windows)]
    attach_parent_console();
    let feed = feed_once(args);
    print!("{}", view::report(view::Platform::HOST, &feed));
    i32::from(!matches!(feed, view::Feed::Live(_)))
}

/// `--autostart on|off`: 0 when the start at login is as asked.
#[cfg(any(windows, target_os = "linux"))]
fn set_autostart(on: bool) -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        return 1;
    };
    #[cfg(windows)]
    let done = autostart::set(autostart::RUN_KEY, &exe, on);
    #[cfg(target_os = "linux")]
    let done = autostart::dir()
        .ok_or_else(|| "no home directory to put the autostart entry in".to_string())
        .and_then(|dir| autostart::set(&dir, &exe, on));
    match done {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("crossc-tray: {e}");
            1
        }
    }
}

/// `--dump-icons FILE`: every icon state at three sizes, on a dark and a
/// light strip, as a .bmp.
fn dump_icons(path: &str) -> i32 {
    use view::{Glyph, Quality};
    let glyphs = [
        Glyph::Off,
        Glyph::Problem,
        Glyph::Waiting,
        Glyph::Ready(Quality::Ssc),
        Glyph::Ready(Quality::Hifi),
        Glyph::Ready(Quality::Uhq),
        Glyph::Streaming(Quality::Ssc),
        Glyph::Streaming(Quality::Hifi),
        Glyph::Streaming(Quality::Uhq),
    ];
    let strip = |dark: bool| {
        let pics: Vec<icon::Bitmap> = [16, 24, 32]
            .into_iter()
            .flat_map(|size| glyphs.iter().map(move |g| icon::render(*g, size, dark)))
            .collect();
        let bg = if dark {
            icon::Rgba(0x1c, 0x1c, 0x1c, 255)
        } else {
            icon::Rgba(0xee, 0xee, 0xee, 255)
        };
        icon::sheet(&pics, bg, 8)
    };
    let dark = std::fs::write(path, strip(true));
    let light = std::fs::write(format!("{path}.light.bmp"), strip(false));
    i32::from(dark.is_err() || light.is_err())
}

#[cfg(any(windows, target_os = "linux"))]
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = args::parse(&argv);
    let code = match args.role.clone() {
        args::Role::Tray => tray::run(args),
        args::Role::Flyout => flyout::run(args),
        args::Role::PrintOnce => print_once(&args),
        args::Role::DumpIcons(path) => dump_icons(&path),
        args::Role::Autostart(on) => set_autostart(on),
    };
    std::process::exit(code);
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if let args::Role::DumpIcons(path) = args::parse(&argv).role {
        std::process::exit(dump_icons(&path));
    }
    eprintln!("crossc-tray runs on Windows and Linux only");
    std::process::exit(1);
}
