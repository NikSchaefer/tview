use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;
use crossterm::{cursor, event, execute, terminal};

use crate::kitty;

/// Terminal geometry. Everything on screen is laid out in whole cells; pixels only matter
/// for how sharply a page is rasterized before the terminal scales it into its cells.
#[derive(Clone, Copy)]
pub(crate) struct Grid {
    pub(crate) cols: u32,
    pub(crate) rows: u32,
    /// Device pixels per cell: reported cell size times the HiDPI factor.
    pub(crate) cell_w: u32,
    pub(crate) cell_h: u32,
}

/// What the terminal reports about itself, gathered in one round trip.
#[derive(Default)]
pub(crate) struct TermInfo {
    pub(crate) cell_px: Option<(u32, u32)>,
    pub(crate) dark_background: Option<bool>,
}

/// Ask for cell size (CSI 16 t) and background color (OSC 11). DA1 is sent last because every
/// terminal answers it, so the reader thread always finishes and never steals later keys.
pub(crate) fn query_terminal() -> TermInfo {
    let mut out = io::stdout();
    if write!(out, "\x1b[16t\x1b]11;?\x1b\\\x1b[c").and_then(|_| out.flush()).is_err() {
        return TermInfo::default();
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut byte = [0u8];
        while io::stdin().read_exact(&mut byte).is_ok() {
            buf.push(byte[0]);
            if buf.ends_with(b"c") && buf.windows(3).any(|w| w == b"\x1b[?") {
                break;
            }
        }
        let _ = tx.send(buf);
    });
    let Ok(reply) = rx.recv_timeout(Duration::from_millis(500)) else {
        return TermInfo::default();
    };
    let reply = String::from_utf8_lossy(&reply);
    TermInfo { cell_px: parse_cell_size(&reply), dark_background: parse_dark_background(&reply) }
}

/// Reply looks like `ESC[6;<height>;<width>t`.
fn parse_cell_size(reply: &str) -> Option<(u32, u32)> {
    let body = reply.split("\x1b[6;").nth(1)?.split('t').next()?;
    let (h, w) = body.split_once(';')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Reply looks like `ESC]11;rgb:RRRR/GGGG/BBBB`, each channel 1 to 4 hex digits.
fn parse_dark_background(reply: &str) -> Option<bool> {
    let body = reply.split("]11;rgb:").nth(1)?;
    let mut lum = 0.0;
    for (part, weight) in body.splitn(3, '/').zip([0.299, 0.587, 0.114]) {
        let hex: String = part.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        let max = (16f64).powi(hex.len() as i32) - 1.0;
        lum += weight * u32::from_str_radix(&hex, 16).ok()? as f64 / max;
    }
    Some(lum < 0.5)
}

/// The ioctl reports device pixels when a terminal fills it in. The CSI 16 t fallback often
/// reports logical points (or placeholder defaults before the pane is laid out), so that path
/// renders at 2x to stay sharp on HiDPI screens.
pub(crate) fn measure_grid(info: &TermInfo) -> Result<Grid> {
    let (cols, rows) = terminal::size()?;
    let (cw, ch, default_scale) = match terminal::window_size() {
        Ok(ws) if ws.width > 0 && ws.height > 0 => (ws.width as u32 / cols as u32, ws.height as u32 / rows as u32, 1),
        _ => {
            let (w, h) = info.cell_px.unwrap_or((8, 16));
            (w, h, 2)
        }
    };
    let scale = std::env::var("TVIEW_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(default_scale);
    Ok(Grid { cols: cols as u32, rows: rows as u32, cell_w: cw * scale, cell_h: ch * scale })
}

pub(crate) struct TerminalGuard;

impl TerminalGuard {
    pub(crate) fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        execute!(
            io::stdout(),
            terminal::EnterAlternateScreen,
            cursor::Hide,
            event::EnableMouseCapture,
            terminal::Clear(terminal::ClearType::All)
        )?;
        Ok(TerminalGuard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = kitty::free_all(&mut out);
        let _ = execute!(out, event::DisableMouseCapture, cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_size_is_width_then_height() {
        assert_eq!(parse_cell_size("\x1b[6;20;10t"), Some((10, 20)));
        assert_eq!(parse_cell_size("\x1b]11;rgb:0/0/0\x1b\\\x1b[6;34;16t\x1b[?62c"), Some((16, 34)));
    }

    #[test]
    fn cell_size_missing_or_malformed() {
        assert_eq!(parse_cell_size("\x1b[?62c"), None);
        assert_eq!(parse_cell_size("\x1b[6;20t"), None);
        assert_eq!(parse_cell_size("\x1b[6;x;10t"), None);
    }

    #[test]
    fn background_luminance() {
        assert_eq!(parse_dark_background("\x1b]11;rgb:0000/0000/0000\x1b\\"), Some(true));
        assert_eq!(parse_dark_background("\x1b]11;rgb:ffff/ffff/ffff\x1b\\"), Some(false));
        assert_eq!(parse_dark_background("\x1b]11;rgb:1e1e/1e1e/2e2e\x07"), Some(true));
        assert_eq!(parse_dark_background("\x1b]11;rgb:ff/ff/ff\x1b\\"), Some(false));
        assert_eq!(parse_dark_background("\x1b]11;rgb:f/f/f\x1b\\"), Some(false));
    }

    #[test]
    fn background_missing_or_malformed() {
        assert_eq!(parse_dark_background("\x1b[?62c"), None);
        assert_eq!(parse_dark_background("\x1b]11;rgb:zz/00/00"), None);
    }
}
