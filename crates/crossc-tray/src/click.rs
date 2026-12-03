//! What a click on the icon does to the flyout: open it, close it, or
//! nothing because this click is the one that just closed or opened it.

use std::time::Duration;

/// A click this soon after the flyout closed is the click that closed it
/// (the flyout closes when it loses focus, and clicking the icon takes the
/// focus away): it must not open the flyout again.
pub const REOPEN_GUARD: Duration = Duration::from_millis(400);

/// What a click on the icon does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    /// The flyout is open: close it.
    Close,
    /// The flyout closed this very moment, because of this click: nothing.
    Nothing,
    Open,
}

/// `running`: the flyout's process lives, and since when. `closed_ago`:
/// how long ago the last one ended, if one did.
pub fn click(running: Option<Duration>, closed_ago: Option<Duration>) -> Click {
    if let Some(since) = running {
        // The second click of a double click (or a key that repeats) must
        // not close what the first one just opened.
        if since < REOPEN_GUARD {
            Click::Nothing
        } else {
            Click::Close
        }
    } else if closed_ago.is_some_and(|d| d < REOPEN_GUARD) {
        Click::Nothing
    } else {
        Click::Open
    }
}

/// The same for "Open details" in the menu, which means open and never
/// close: an open flyout stays, and one that just closed (the menu took
/// its focus) opens again.
pub fn menu_open(running: Option<Duration>) -> Click {
    match running {
        Some(_) => Click::Nothing,
        None => Click::Open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_opens_closes_or_is_the_click_that_closed() {
        let long = Some(Duration::from_secs(5));
        assert_eq!(click(None, None), Click::Open);
        assert_eq!(click(long, None), Click::Close);
        assert_eq!(click(long, Some(Duration::ZERO)), Click::Close);
        // A double click: the second one finds the flyout just started.
        assert_eq!(
            click(Some(Duration::from_millis(120)), None),
            Click::Nothing
        );
        assert_eq!(click(Some(REOPEN_GUARD), None), Click::Close);
        assert_eq!(click(None, Some(Duration::from_millis(30))), Click::Nothing);
        assert_eq!(click(None, Some(REOPEN_GUARD)), Click::Open);
        assert_eq!(click(None, Some(Duration::from_secs(60))), Click::Open);
    }

    #[test]
    fn the_menu_only_ever_opens() {
        assert_eq!(menu_open(None), Click::Open);
        assert_eq!(menu_open(Some(Duration::ZERO)), Click::Nothing);
        assert_eq!(menu_open(Some(Duration::from_secs(5))), Click::Nothing);
    }
}
