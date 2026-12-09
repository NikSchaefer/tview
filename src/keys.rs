//! Turns key presses into viewer commands, including vim-style counts like `12G`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Command {
    Quit,
    Scroll(i64),
    ScrollToEnd,
    JumpToPage(usize),
    NextPage,
    PrevPage,
    ZoomIn,
    ZoomOut,
    FitWidth,
    ToggleFit,
    CycleMode,
    Reload,
    ToggleStatus,
    ToggleHelp,
}

/// The `?` screen, as (keys, action). `help_lists_only_bound_keys` checks it against the parser.
pub(crate) const HELP: &[(&str, &str)] = &[
    ("j k ↓ ↑", "scroll"),
    ("d u", "half screen down / up"),
    ("space b", "full screen down / up"),
    ("J K", "next / previous page"),
    ("gg G", "first / last page"),
    ("12G", "go to page 12"),
    ("+ - w", "zoom in / out / fit width"),
    ("z", "toggle fit page / fit width"),
    ("i", "cycle color mode"),
    ("r", "reload"),
    ("tab", "toggle status bar"),
    ("?", "toggle this help"),
    ("q", "quit"),
];

/// Keys typed so far that don't form a command yet: a count prefix and the first `g` of `gg`.
#[derive(Default)]
pub(crate) struct KeyParser {
    count: Option<usize>,
    pending_g: bool,
}

impl KeyParser {
    /// `view` is the visible height in rows, which sets how far screen-wise scrolls move.
    pub(crate) fn feed(&mut self, KeyEvent { code, modifiers, .. }: KeyEvent, view: i64) -> Option<Command> {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        if code != KeyCode::Char('g') {
            self.pending_g = false;
        }
        let cmd = match code {
            KeyCode::Char('q') | KeyCode::Esc => Command::Quit,
            KeyCode::Char('c') if ctrl => Command::Quit,
            KeyCode::Char(c @ '0'..='9') => {
                self.count = Some(self.count.unwrap_or(0) * 10 + c.to_digit(10).unwrap() as usize);
                return None;
            }
            KeyCode::Char('j') | KeyCode::Down => Command::Scroll(3),
            KeyCode::Char('k') | KeyCode::Up => Command::Scroll(-3),
            KeyCode::Char('d') => Command::Scroll(view / 2),
            KeyCode::Char('u') => Command::Scroll(-(view / 2)),
            KeyCode::Char(' ') | KeyCode::PageDown => Command::Scroll(view * 9 / 10),
            KeyCode::Char('b') | KeyCode::PageUp => Command::Scroll(-(view * 9 / 10)),
            KeyCode::Char('J') => Command::NextPage,
            KeyCode::Char('K') => Command::PrevPage,
            KeyCode::Char('g') if self.pending_g => {
                self.pending_g = false;
                Command::JumpToPage(self.count.take().map_or(0, |n| n.saturating_sub(1)))
            }
            KeyCode::Char('g') => {
                self.pending_g = true;
                return None;
            }
            KeyCode::Char('G') => match self.count.take() {
                Some(n) => Command::JumpToPage(n.saturating_sub(1)),
                None => Command::ScrollToEnd,
            },
            KeyCode::Char('+') | KeyCode::Char('=') => Command::ZoomIn,
            KeyCode::Char('-') => Command::ZoomOut,
            KeyCode::Char('w') => Command::FitWidth,
            KeyCode::Char('z') => Command::ToggleFit,
            KeyCode::Char('i') => Command::CycleMode,
            KeyCode::Char('r') => Command::Reload,
            KeyCode::Tab => Command::ToggleStatus,
            KeyCode::Char('?') => Command::ToggleHelp,
            _ => return None,
        };
        self.count = None;
        Some(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(keys: &str) -> Vec<Option<Command>> {
        let mut parser = KeyParser::default();
        keys.chars().map(|c| parser.feed(KeyEvent::from(KeyCode::Char(c)), 40)).collect()
    }

    fn last(keys: &str) -> Option<Command> {
        *feed_all(keys).last().unwrap()
    }

    #[test]
    fn scroll_amounts_follow_view_height() {
        assert_eq!(last("j"), Some(Command::Scroll(3)));
        assert_eq!(last("k"), Some(Command::Scroll(-3)));
        assert_eq!(last("d"), Some(Command::Scroll(20)));
        assert_eq!(last("u"), Some(Command::Scroll(-20)));
        assert_eq!(last(" "), Some(Command::Scroll(36)));
        assert_eq!(last("b"), Some(Command::Scroll(-36)));
    }

    #[test]
    fn gg_and_g_with_counts() {
        assert_eq!(feed_all("gg"), vec![None, Some(Command::JumpToPage(0))]);
        assert_eq!(last("G"), Some(Command::ScrollToEnd));
        assert_eq!(last("12G"), Some(Command::JumpToPage(11)));
        assert_eq!(last("12gg"), Some(Command::JumpToPage(11)));
        assert_eq!(last("0G"), Some(Command::JumpToPage(0)));
    }

    #[test]
    fn count_is_consumed_by_any_command() {
        assert_eq!(last("5jG"), Some(Command::ScrollToEnd));
    }

    #[test]
    fn count_survives_unknown_keys_but_pending_g_does_not() {
        assert_eq!(last("12xG"), Some(Command::JumpToPage(11)));
        assert_eq!(feed_all("gxg"), vec![None, None, None]);
    }

    #[test]
    fn help_lists_only_bound_keys() {
        for (keys, action) in HELP {
            for token in keys.split_whitespace() {
                let mut parser = KeyParser::default();
                let codes: Vec<KeyCode> = match token {
                    "space" => vec![KeyCode::Char(' ')],
                    "tab" => vec![KeyCode::Tab],
                    "↓" => vec![KeyCode::Down],
                    "↑" => vec![KeyCode::Up],
                    _ => token.chars().map(KeyCode::Char).collect(),
                };
                let last = codes.into_iter().map(|c| parser.feed(KeyEvent::from(c), 40)).last().unwrap();
                assert!(last.is_some(), "`{token}` ({action}) does nothing");
            }
        }
    }

    #[test]
    fn toggles() {
        assert_eq!(last("?"), Some(Command::ToggleHelp));
        let mut parser = KeyParser::default();
        assert_eq!(parser.feed(KeyEvent::from(KeyCode::Tab), 40), Some(Command::ToggleStatus));
    }

    #[test]
    fn quit_keys() {
        assert_eq!(last("q"), Some(Command::Quit));
        let mut parser = KeyParser::default();
        assert_eq!(parser.feed(KeyEvent::from(KeyCode::Esc), 40), Some(Command::Quit));
        assert_eq!(parser.feed(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 40), Some(Command::Quit));
        assert_eq!(parser.feed(KeyEvent::from(KeyCode::Char('c')), 40), None);
    }
}
