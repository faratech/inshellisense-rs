//! Suggestion renderers.
//!
//! Three modes:
//! - `ghost` (PSReadLine-style): grey inline text after the cursor.
//! - `popup` (upstream inshellisense-style): boxed popup below/above.
//! - `hybrid` (default): both at once — ghost for the top suggestion,
//!   popup for the alternatives.
//!
//! All renderer state is owned by `Renderer`; actual I/O is done via
//! a `&mut impl Write` parameter passed into each draw/clear call.
//! This means the caller (pty.rs) controls stdout locking and there's
//! no risk of interleaved ANSI sequences from multiple Stdout handles.

pub mod ghost;
pub mod popup;

use crate::config::UiMode;
use crate::spec::model::Suggestion;
use std::io;

pub use popup::Direction;

/// Make untrusted text safe to paint on the user's terminal.
///
/// Suggestion names and descriptions come from filenames, `package.json`,
/// `cargo metadata` and other generator output — text whoever authored the
/// current directory controls. Written raw, an embedded ESC/CSI/OSC sequence
/// is executed by the terminal emulator (retitle the window, clear or repaint
/// the screen, write the clipboard over OSC 52). Every control character
/// (C0, DEL, C1) is shown as `?`, the way `ls` prints such names on a
/// terminal. So is every character that reorders the text around it or takes
/// up no space: with one of those a name reads as another one (#196). The
/// replacement is one cell wide, so width math done afterwards stays exact.
pub fn printable(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(is_deceptive) {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(
        s.chars()
            .map(|c| if is_deceptive(c) { '?' } else { c })
            .collect(),
    )
}

/// Control, bidirectional and invisible characters. The two joiners stay:
/// emoji and several scripts are written with them.
fn is_deceptive(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
        )
}

/// Split text into the units a terminal draws as one: a character with its
/// combining marks and variation selectors, a joined emoji, a flag.
pub(crate) fn clusters(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        let regional = |c: char| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
        let mut previous = first;
        let mut flag = regional(first);
        let end = chars
            .find(|&(_, c)| {
                let joined = previous == '\u{200d}'
                    || unicode_width::UnicodeWidthChar::width(c) == Some(0)
                    || ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
                    || (flag && regional(c));
                flag = false;
                previous = c;
                !joined
            })
            .map_or(rest.len(), |(at, _)| at);
        let (cluster, tail) = rest.split_at(end);
        rest = tail;
        Some(cluster)
    })
}

/// The longest prefix of `s` whose clusters measure at most `cells`.
///
/// Adding up single characters counts an emoji with a variation selector one
/// cell short, which lets a line run over its edge, and cuts joined emoji
/// apart (#197).
pub(crate) fn fit(s: &str, cells: usize, measure: impl Fn(&str) -> usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for cluster in clusters(s) {
        used += measure(cluster);
        if used > cells {
            break;
        }
        end += cluster.len();
    }
    &s[..end]
}

pub fn pick_top(suggestions: &[Suggestion], partial: &str) -> Option<String> {
    let top = suggestions.first()?;
    if top.name.len() <= partial.len() || !top.name.starts_with(partial) {
        return None;
    }
    Some(top.name[partial.len()..].to_string())
}

pub enum Renderer {
    Ghost(ghost::GhostRenderer),
    Popup(popup::PopupRenderer),
    Hybrid {
        ghost: ghost::GhostRenderer,
        popup: popup::PopupRenderer,
    },
}

impl Renderer {
    pub fn new(mode: UiMode, max_suggestions: u8, icons: popup::IconSet) -> Self {
        match mode {
            UiMode::Ghost => Renderer::Ghost(ghost::GhostRenderer::new()),
            UiMode::Popup => Renderer::Popup(popup::PopupRenderer::new(max_suggestions, icons)),
            UiMode::Hybrid => Renderer::Hybrid {
                ghost: ghost::GhostRenderer::new(),
                popup: popup::PopupRenderer::new(max_suggestions, icons),
            },
        }
    }

    pub fn with_config(cfg: &crate::config::Config, icons: popup::IconSet) -> Self {
        match cfg.ui {
            UiMode::Ghost => Renderer::Ghost(ghost::GhostRenderer::new()),
            UiMode::Popup => Renderer::Popup(popup::PopupRenderer::with_config(cfg, icons)),
            UiMode::Hybrid => Renderer::Hybrid {
                ghost: ghost::GhostRenderer::new(),
                popup: popup::PopupRenderer::with_config(cfg, icons),
            },
        }
    }

    /// `ghost_cells` is the number of columns left on the cursor's row; the
    /// ghost tail is truncated to fit so it never wraps.
    pub fn draw(
        &mut self,
        out: &mut impl io::Write,
        tail: Option<&str>,
        all: &[Suggestion],
        ghost_cells: usize,
    ) -> io::Result<()> {
        match self {
            Renderer::Ghost(g) => g.draw(out, tail, ghost_cells),
            Renderer::Popup(p) => p.draw(out, tail, all),
            Renderer::Hybrid { ghost, popup } => {
                ghost.draw(out, tail, ghost_cells)?;
                popup.draw(out, tail, all)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_popup_interactive(
        &mut self,
        out: &mut impl io::Write,
        tail: Option<&str>,
        all: &[Suggestion],
        cursor: usize,
        direction: Direction,
        cursor_col: u16,
        term_cols: u16,
    ) -> io::Result<()> {
        self.draw_popup_interactive_with_rows(
            out,
            tail,
            all,
            cursor,
            direction,
            cursor_col,
            term_cols,
            usize::MAX,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_popup_interactive_with_rows(
        &mut self,
        out: &mut impl io::Write,
        tail: Option<&str>,
        all: &[Suggestion],
        cursor: usize,
        direction: Direction,
        cursor_col: u16,
        term_cols: u16,
        available_rows: usize,
    ) -> io::Result<()> {
        self.draw_popup_interactive_with_gap(
            out,
            tail,
            all,
            cursor,
            direction,
            cursor_col,
            term_cols,
            available_rows,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_popup_interactive_with_gap(
        &mut self,
        out: &mut impl io::Write,
        tail: Option<&str>,
        all: &[Suggestion],
        cursor: usize,
        direction: Direction,
        cursor_col: u16,
        term_cols: u16,
        available_rows: usize,
        gap_rows: u16,
    ) -> io::Result<()> {
        self.draw_popup_with_hint(
            out,
            tail,
            all,
            None,
            cursor,
            direction,
            cursor_col,
            term_cols,
            available_rows,
            gap_rows,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_popup_with_hint(
        &mut self,
        out: &mut impl io::Write,
        tail: Option<&str>,
        all: &[Suggestion],
        argument_hint: Option<&str>,
        cursor: usize,
        direction: Direction,
        cursor_col: u16,
        term_cols: u16,
        available_rows: usize,
        gap_rows: u16,
    ) -> io::Result<()> {
        let ghost_cells = term_cols.saturating_sub(cursor_col) as usize;
        match self {
            Renderer::Ghost(g) => g.draw(out, tail, ghost_cells),
            Renderer::Popup(p) => p.draw_with_argument_hint(
                out,
                all,
                argument_hint,
                cursor,
                direction,
                cursor_col,
                term_cols,
                available_rows,
                gap_rows,
            ),
            Renderer::Hybrid { ghost, popup } => {
                ghost.draw(out, tail, ghost_cells)?;
                popup.draw_with_argument_hint(
                    out,
                    all,
                    argument_hint,
                    cursor,
                    direction,
                    cursor_col,
                    term_cols,
                    available_rows,
                    gap_rows,
                )
            }
        }
    }

    pub fn clear(&mut self, out: &mut impl io::Write) -> io::Result<()> {
        match self {
            Renderer::Ghost(g) => g.clear(out),
            Renderer::Popup(p) => p.clear(out),
            Renderer::Hybrid { ghost, popup } => {
                ghost.clear(out)?;
                popup.clear(out)
            }
        }
    }

    /// Limit ghost text to the columns before a right-hand prompt, and leave
    /// that prompt alone when erasing. `None`: the rest of the row is free.
    pub fn set_ghost_room(&mut self, room: Option<usize>) {
        match self {
            Renderer::Ghost(g) | Renderer::Hybrid { ghost: g, .. } => g.set_room(room),
            Renderer::Popup(_) => {}
        }
    }

    pub fn ghost_visible(&self) -> bool {
        match self {
            Renderer::Ghost(g) => g.is_visible(),
            Renderer::Popup(_) => false,
            Renderer::Hybrid { ghost, .. } => ghost.is_visible(),
        }
    }

    pub fn popup_visible(&self) -> bool {
        match self {
            Renderer::Ghost(_) => false,
            Renderer::Popup(p) => p.is_visible(),
            Renderer::Hybrid { popup, .. } => popup.is_visible(),
        }
    }

    /// Remember what the visible popup covers so `clear` can repaint it.
    /// `row` returns one screen row as terminal bytes (#211).
    pub fn capture_popup_underlay(&mut self, cursor_row: u16, row: impl Fn(u16) -> Vec<u8>) {
        let popup = match self {
            Renderer::Popup(p) => p,
            Renderer::Hybrid { popup, .. } => popup,
            Renderer::Ghost(_) => return,
        };
        if !popup.needs_underlay() {
            return;
        }
        let rows = popup
            .covered_rows(cursor_row)
            .map(|(first, count)| (first..first + count).map(&row).collect())
            .unwrap_or_default();
        popup.set_underlay(rows);
    }

    /// Drop the recorded underlay: after a resize the terminal has reflowed
    /// and the saved rows no longer describe the screen.
    pub fn forget_popup_underlay(&mut self) {
        match self {
            Renderer::Popup(p) | Renderer::Hybrid { popup: p, .. } => p.set_underlay(Vec::new()),
            Renderer::Ghost(_) => {}
        }
    }

    pub fn clear_ghost(&mut self, out: &mut impl io::Write) -> io::Result<()> {
        match self {
            Renderer::Ghost(g) => g.clear(out),
            Renderer::Popup(_) => Ok(()),
            Renderer::Hybrid { ghost, .. } => ghost.clear(out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #196: a name must read as what it is.
    #[test]
    fn printable_shows_reordering_and_invisible_characters() {
        for (text, shown) in [
            ("bidi\u{202e}txt.exe", "bidi?txt.exe"),
            ("a\u{2066}b\u{2069}c\u{200f}", "a?b?c?"),
            ("in\u{200b}visi\u{feff}ble\u{2060}", "in?visi?ble?"),
            ("\x1b[2J\u{9b}", "?[2J?"),
        ] {
            assert_eq!(printable(text), shown);
        }
        for text in [
            "plain",
            "日本語",
            "👨\u{200d}👩\u{200d}👧",
            "❤\u{fe0f}",
            "می\u{200c}خواهم",
            "e\u{301}",
        ] {
            assert_eq!(printable(text), text);
        }
    }

    /// #197: never half an emoji, never more cells than there are.
    #[test]
    fn text_is_cut_between_whole_characters() {
        use unicode_width::UnicodeWidthStr;
        for (text, expected) in [
            ("ab", vec!["a", "b"]),
            ("e\u{301}x", vec!["e\u{301}", "x"]),
            ("❤\u{fe0f}x", vec!["❤\u{fe0f}", "x"]),
            (
                "👨\u{200d}👩\u{200d}👧x",
                vec!["👨\u{200d}👩\u{200d}👧", "x"],
            ),
            ("👍\u{1f3fd}👍", vec!["👍\u{1f3fd}", "👍"]),
            ("🇩🇪🇫🇷", vec!["🇩🇪", "🇫🇷"]),
            ("", vec![]),
        ] {
            assert_eq!(clusters(text).collect::<Vec<_>>(), expected, "{text}");
            for cells in 0..10 {
                let cut = fit(text, cells, UnicodeWidthStr::width);
                assert!(UnicodeWidthStr::width(cut) <= cells, "{text} in {cells}");
                let whole: Vec<_> = clusters(cut).collect();
                assert_eq!(whole, expected[..whole.len()], "{text} in {cells}");
            }
        }
        assert_eq!(fit("❤\u{fe0f}xyz", 2, UnicodeWidthStr::width), "❤\u{fe0f}");
    }

    #[test]
    fn hybrid_keeps_ghost_when_popup_cannot_fit_vertically() {
        let mut renderer = Renderer::new(UiMode::Hybrid, 5, popup::IconSet::Emoji);
        let mut out = Vec::new();
        renderer
            .draw_popup_interactive_with_rows(
                &mut out,
                Some("status"),
                &[Suggestion {
                    name: "status".into(),
                    ..Default::default()
                }],
                0,
                Direction::Below,
                5,
                80,
                2,
            )
            .unwrap();
        assert!(renderer.ghost_visible());
        assert!(!renderer.popup_visible());
        assert!(String::from_utf8_lossy(&out).contains("status"));
        assert!(!String::from_utf8_lossy(&out).contains('┌'));
    }
}
