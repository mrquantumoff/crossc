//! The details window: one card per pair of buds, updated with every state.
//! A borderless GPUI popup next to the notification area on Windows; on
//! Linux an ordinary small window, which the compositor places (a Wayland
//! client cannot say where its window goes).
//!
//! It is a process of its own (`crossc-tray --flyout`), started by the
//! icon's process on a click and ended when the window loses the focus or
//! Esc is pressed. Why not a window of the icon's process: GPUI ends its
//! message loop when its last window closes, and while it runs it keeps a
//! thread that wakes at the display's refresh rate, and a GPU device. As a
//! process of its own the flyout costs that only while it is open, and
//! the icon's process stays small.
//!
//! This file only draws: what is shown comes from `view`.

use std::time::Duration;

use gpui::{
    App, AppContext, Application, Bounds, Context, Div, FocusHandle, FontWeight, IntoElement,
    KeyDownEvent, Render, SharedString, Subscription, Task, TitlebarOptions, Window, WindowBounds,
    WindowKind, WindowOptions, div, prelude::*, px, rgb, size,
};

use crate::args::Args;
use crate::view::{self, Card, Feed, Platform, Row, Section, Stat, Tone};
use crate::{demo, source};

#[cfg(windows)]
#[path = "flyout_win.rs"]
mod win;

const P: Platform = Platform::HOST;

mod color {
    // The installer's palette.
    pub const BG: u32 = 0x16181d;
    pub const PANEL: u32 = 0x1e2128;
    pub const BORDER: u32 = 0x2c313a;
    pub const TEXT: u32 = 0xd7dae0;
    pub const MUTED: u32 = 0x8b929e;
    pub const GOOD: u32 = 0x4cc38a;
    pub const WARN: u32 = 0xe5b04a;
    pub const WARN_BG: u32 = 0x2b2414;
    pub const BAD: u32 = 0xe5534b;
    pub const BAD_BG: u32 = 0x2e1a19;
    pub const BADGE: u32 = 0x2d3440;
}

/// The demo's states change at most this often.
const DEMO_TICK: Duration = Duration::from_millis(500);

/// The system's interface font.
const FONT: &str = if cfg!(windows) {
    "Segoe UI"
} else {
    ".SystemUIFont"
};

fn tone_color(tone: Tone) -> u32 {
    match tone {
        Tone::Normal => color::TEXT,
        Tone::Muted => color::MUTED,
        Tone::Good => color::GOOD,
        Tone::Warn => color::WARN,
        Tone::Bad => color::BAD,
    }
}

// ---------------------------------------------------------------------------
// the view
// ---------------------------------------------------------------------------

struct Flyout {
    feed: Feed,
    /// Stay open whatever happens to the focus (`--pin`).
    pinned: bool,
    /// The window has had the focus (it closes on losing it, not on never
    /// having had it).
    was_active: bool,
    focus: FocusHandle,
    _feed_task: Task<()>,
    _activation: Subscription,
}

impl Flyout {
    fn set_feed(&mut self, feed: Feed, cx: &mut Context<Self>) {
        if feed == self.feed {
            return;
        }
        self.feed = feed;
        cx.notify();
    }

    fn render_row(row: &Row) -> Div {
        let mut value = div().flex().flex_col().flex_1().min_w_0().child(
            div()
                .h(px(view::ROW as f32))
                .flex()
                .items_center()
                .overflow_hidden()
                .text_color(rgb(tone_color(row.tone)))
                .child(SharedString::from(row.value.clone())),
        );
        if let Some(detail) = &row.detail {
            value = value.child(
                div()
                    .h(px((view::DETAIL * view::detail_lines(row)) as f32))
                    .mt(px(-3.))
                    .mb(px(3.))
                    .overflow_hidden()
                    .text_xs()
                    .line_height(px(view::DETAIL as f32))
                    .text_color(rgb(color::MUTED))
                    .child(SharedString::from(detail.clone())),
            );
        }
        div()
            .flex()
            .items_start()
            .text_sm()
            .child(
                div()
                    .h(px(view::ROW as f32))
                    .w(px(122.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .text_color(rgb(color::MUTED))
                    .child(row.label),
            )
            .child(value)
    }

    fn render_section(section: &Section) -> Div {
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(view::SECTION_TITLE as f32))
                    .flex()
                    .items_end()
                    .pb(px(3.))
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(color::MUTED))
                    .child(section.title.to_uppercase()),
            )
            .children(section.rows.iter().map(Self::render_row))
    }

    fn render_note(tone: Tone, text: &str) -> Div {
        let (fg, bg) = match tone {
            Tone::Bad => (color::BAD, color::BAD_BG),
            _ => (color::WARN, color::WARN_BG),
        };
        div().pt(px(8.)).child(
            div()
                .h(px((view::CARD_NOTE - 8) as f32))
                .px_2()
                .flex()
                .items_center()
                .overflow_hidden()
                .rounded_md()
                .bg(rgb(bg))
                .text_xs()
                .line_height(px(16.))
                .text_color(rgb(fg))
                // A block of its own, so that the text wraps (a flex
                // item's text does not).
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .max_h(px(32.))
                        .overflow_hidden()
                        .child(SharedString::from(text.to_string())),
                ),
        )
    }

    fn render_card(card: &Card) -> Div {
        let mut body = div()
            .w(px(view::COLUMN_WIDTH as f32))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .p(px(12.))
            .rounded_lg()
            .bg(rgb(color::PANEL))
            .border_1()
            .border_color(rgb(color::BORDER))
            .child(
                div()
                    .h(px(view::CARD_HEAD as f32))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(24.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(card.title.clone())),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_2()
                                    .rounded_full()
                                    .bg(rgb(color::BADGE))
                                    .text_xs()
                                    .text_color(rgb(tone_color(card.badge_tone)))
                                    .child(SharedString::from(card.badge.clone())),
                            ),
                    )
                    .child(
                        div()
                            .h(px(20.))
                            .overflow_hidden()
                            .text_sm()
                            .text_color(rgb(color::MUTED))
                            .child(SharedString::from(card.summary.clone())),
                    ),
            );
        if !card.stats.is_empty() {
            body = body.child(
                div()
                    .h(px(view::CARD_STATS as f32))
                    .pt(px(8.))
                    .flex()
                    .gap(px(6.))
                    .children(card.stats.iter().map(Self::render_stat)),
            );
        }
        body = body.children(card.sections.iter().map(Self::render_section));
        if let Some((tone, text)) = &card.note {
            // At the bottom, also of a card stretched to its neighbour's
            // height.
            body = body.child(Self::render_note(*tone, text).mt_auto());
        }
        body
    }

    /// One of the large numbers at the top of a card.
    fn render_stat(stat: &Stat) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .justify_center()
            .px(px(8.))
            .overflow_hidden()
            .rounded_md()
            .bg(rgb(color::BG))
            .border_1()
            .border_color(rgb(color::BORDER))
            .child(
                div()
                    .h(px(15.))
                    .overflow_hidden()
                    .text_size(px(10.5))
                    .line_height(px(15.))
                    .text_color(rgb(color::MUTED))
                    .child(stat.label.to_uppercase()),
            )
            .child(
                div()
                    .h(px(21.))
                    .overflow_hidden()
                    .text_sm()
                    .line_height(px(21.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(tone_color(stat.tone)))
                    .child(SharedString::from(stat.value.clone())),
            )
    }

    fn render_headline(tone: Tone, title: &str, text: &str) -> Div {
        div()
            .h(px(view::HEADLINE as f32))
            .flex()
            .flex_col()
            .gap_2()
            .p(px(14.))
            .overflow_hidden()
            .rounded_lg()
            .bg(rgb(color::PANEL))
            .border_1()
            .border_color(rgb(color::BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(10.)).rounded_full().bg(rgb(tone_color(tone))))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(title.to_string())),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(color::MUTED))
                    .child(SharedString::from(text.to_string())),
            )
    }
}

impl Render for Flyout {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cards = view::cards(P, &self.feed);
        let columns = (cards.len() as u32).clamp(1, view::MAX_COLUMNS) as usize;
        let mut body = div()
            .id("body")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap(px(view::GAP as f32));
        if let Some((tone, title, text)) = view::headline(P, &self.feed) {
            body = body.child(Self::render_headline(tone, title, &text));
        }
        for row in cards.chunks(columns) {
            body = body.child(
                // Not `items_start`: the cards of a row are all as high
                // as the highest.
                div()
                    .flex()
                    .gap(px(view::GAP as f32))
                    .children(row.iter().map(Self::render_card)),
            );
        }
        if let Some((tone, text)) = view::service_note(&self.feed) {
            body = body.child(Self::render_note(tone, &text));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !this.pinned {
                    cx.quit();
                }
            }))
            .p(px(view::PADDING as f32))
            .bg(rgb(color::BG))
            .text_color(rgb(color::TEXT))
            .font_family(FONT)
            .child(body)
            .child(
                div()
                    .h(px(view::FOOTER as f32))
                    .flex_shrink_0()
                    .flex()
                    .items_end()
                    .overflow_hidden()
                    .text_xs()
                    .text_color(rgb(color::MUTED))
                    .child(view::footer(P, &self.feed)),
            )
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn demo_feed(args: &Args, epoch: u64) -> Feed {
    let elapsed = unix_ms().saturating_sub(epoch);
    match &args.demo_state {
        Some(name) => demo::state(P, name, elapsed).unwrap_or_else(|| demo::feed_at(P, elapsed)),
        None => demo::feed_at(P, elapsed),
    }
}

/// The window's size for a state, as GPUI takes it.
fn wanted(feed: &Feed) -> gpui::Size<gpui::Pixels> {
    let (w, h) = view::flyout_size(P, feed);
    size(px(w as f32), px(h as f32))
}

/// What the window is opened with for the first state.
#[cfg(windows)]
fn window_options(args: &Args, initial: &Feed, cx: &App) -> WindowOptions {
    use gpui::point;
    // GPUI takes logical pixels; on the monitor the window is meant for
    // these are the physical ones over its scale.
    let bounds = match win::placement(args.anchor, view::flyout_size(P, initial)) {
        Some(p) => Bounds::new(
            point(
                px(p.rect.left as f32 / p.scale),
                px(p.rect.top as f32 / p.scale),
            ),
            size(
                px(p.rect.width() as f32 / p.scale),
                px(p.rect.height() as f32 / p.scale),
            ),
        ),
        None => Bounds::centered(None, wanted(initial), cx),
    };
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // A system title bar, as far as GPUI is concerned: with a hidden
        // one it keeps a resize frame's width of the window out of the
        // client area. The caption itself is taken off in `win::adopt`.
        titlebar: Some(TitlebarOptions {
            title: Some("crossc".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        focus: true,
        show: true,
        // A popup: no taskbar button, not resizable.
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        ..Default::default()
    }
}

/// What the window is opened with for the first state.
#[cfg(not(windows))]
fn window_options(_args: &Args, initial: &Feed, cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            wanted(initial),
            cx,
        ))),
        // The compositor's own title bar where it draws one: its close
        // button works whatever happens to the focus, which a new window
        // is not always given.
        titlebar: Some(TitlebarOptions {
            title: Some("crossc".into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        window_decorations: Some(gpui::WindowDecorations::Server),
        focus: true,
        show: true,
        // Not a popup: on X11 GPUI makes that a notification window, which
        // never gets the keyboard.
        kind: WindowKind::Normal,
        is_resizable: false,
        is_minimizable: false,
        // What window rules match on (to float it on a tiling compositor).
        app_id: Some("crossc-tray".into()),
        ..Default::default()
    }
}

/// The icon's process holds the other end of this one's stdin and closes
/// it to close the flyout; it also closes when that process dies. Ending
/// here, rather than being killed, takes the source's `pw-dump` along.
/// Started by hand (a terminal, or no stdin at all) there is no such pipe.
#[cfg(not(windows))]
fn quit_when_stdin_closes(client: Option<std::sync::Arc<source::Client>>) {
    use std::os::unix::fs::FileTypeExt;
    if !std::fs::metadata("/dev/stdin").is_ok_and(|m| m.file_type().is_fifo()) {
        return;
    }
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        if let Some(client) = &client {
            client.stop();
        }
        std::process::exit(0);
    });
}

/// Run the flyout until it closes. Returns the process's exit code.
pub fn run(args: Args) -> i32 {
    let (tx, rx) = async_channel::unbounded::<Feed>();
    let epoch = args.demo_epoch.unwrap_or_else(unix_ms);
    let initial = if args.demo {
        demo_feed(&args, epoch)
    } else {
        Feed::Connecting
    };

    #[cfg(windows)]
    let placer = std::sync::Arc::new(win::Placer::new(
        args.anchor,
        view::flyout_size(P, &initial),
    ));

    // Where the states come from. Either way a thread that sends the state
    // into the channel; the window's task sleeps until something arrives.
    let deliver = {
        // On Windows the window is sized here, from this thread (see
        // `win::Placer` for why not from its own).
        #[cfg(windows)]
        let placer = placer.clone();
        move |feed: Feed| {
            #[cfg(windows)]
            placer.want(view::flyout_size(P, &feed));
            tx.send_blocking(feed).is_ok()
        }
    };
    let _client = if args.demo {
        let args = args.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(DEMO_TICK);
                if !deliver(demo_feed(&args, epoch)) {
                    return;
                }
            }
        });
        None
    } else {
        #[cfg(windows)]
        let client = source::connect(args.pipe.clone(), move |feed| {
            deliver(feed);
        });
        #[cfg(not(windows))]
        let client = Some(std::sync::Arc::new(source::connect(move |feed| {
            deliver(feed);
        })));
        client
    };
    #[cfg(not(windows))]
    quit_when_stdin_closes(_client.clone());

    Application::new().run(move |cx: &mut App| {
        let pinned = args.pin;
        let opened = cx.open_window(window_options(&args, &initial, cx), |window, cx| {
            #[cfg(windows)]
            win::adopt(window, &placer);
            cx.new(|cx| {
                let focus = cx.focus_handle();
                window.focus(&focus);
                let activation =
                    cx.observe_window_activation(window, |this: &mut Flyout, window, cx| {
                        if window.is_window_active() {
                            this.was_active = true;
                        } else if this.was_active && !this.pinned {
                            cx.quit();
                        }
                    });
                let feed_task = cx.spawn_in(window, async move |this, cx| {
                    while let Ok(feed) = rx.recv().await {
                        let updated = this.update_in(cx, |this: &mut Flyout, window, cx| {
                            // Elsewhere the window is asked to fit its
                            // content from here, its own thread.
                            if cfg!(not(windows))
                                && view::flyout_size(P, &feed) != view::flyout_size(P, &this.feed)
                            {
                                window.resize(wanted(&feed));
                            }
                            this.set_feed(feed, cx);
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                });
                Flyout {
                    feed: initial,
                    pinned,
                    was_active: false,
                    focus,
                    _feed_task: feed_task,
                    _activation: activation,
                }
            })
        });
        match opened {
            Ok(handle) => {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
            Err(_) => cx.quit(),
        }
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
    0
}
