mod keys;
mod kitty;
mod mode;
mod render;
mod term;
mod viewer;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, MouseEventKind};
use crossterm::{execute, terminal};
use notify::Watcher;

use crate::keys::{Command, KeyParser};
use crate::mode::Mode;
use crate::term::{TerminalGuard, measure_grid, query_terminal};
use crate::viewer::Viewer;

/// Everything the event loop waits on, delivered through one channel so it sleeps until one happens.
enum Wake {
    Input(io::Result<Event>),
    FileChanged(notify::Event),
    Rendered,
}

fn main() -> Result<()> {
    let path: PathBuf = std::env::args().nth(1).context("usage: tview <file.pdf>")?.into();
    let path = path.canonicalize().with_context(|| format!("opening {}", path.display()))?;

    let _guard = TerminalGuard::enter()?;
    let info = query_terminal();
    let (tx, rx) = mpsc::channel();
    let rendered = tx.clone();
    let on_rendered = Box::new(move || {
        let _ = rendered.send(Wake::Rendered);
    });
    let mut viewer = Viewer::new(path.clone(), measure_grid(&info)?, on_rendered)?;
    viewer.mode = match info.dark_background {
        Some(false) => Mode::Glass,
        _ => Mode::GlassInverted,
    };

    let changed = tx.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            let _ = changed.send(Wake::FileChanged(ev));
        }
    })?;
    watcher.watch(path.parent().unwrap_or(Path::new(".")), notify::RecursiveMode::NonRecursive)?;
    std::thread::spawn(move || {
        loop {
            let ev = event::read();
            let failed = ev.is_err();
            if tx.send(Wake::Input(ev)).is_err() || failed {
                break;
            }
        }
    });

    let mut out = io::BufWriter::with_capacity(1 << 20, io::stdout());
    viewer.draw(&mut out)?;

    let mut keys = KeyParser::default();
    let mut reload_at: Option<Instant> = None;
    loop {
        if reload_at.is_some_and(|t| Instant::now() >= t) {
            reload_at = None;
            viewer.reload();
            viewer.draw(&mut out)?;
        }
        if viewer.sync() {
            viewer.draw(&mut out)?;
        }
        let prefetching = viewer.prefetch(&mut out)?;

        let timeout = match reload_at {
            _ if prefetching => Duration::ZERO,
            Some(t) => t.saturating_duration_since(Instant::now()),
            None => Duration::MAX,
        };
        match rx.recv_timeout(timeout) {
            Ok(Wake::FileChanged(ev)) => {
                if ev.paths.iter().any(|p| p.file_name() == path.file_name()) {
                    reload_at = Some(Instant::now() + Duration::from_millis(120));
                }
            }
            Ok(Wake::Input(ev)) => {
                let acted = match ev? {
                    Event::Resize(..) => {
                        execute!(out, terminal::Clear(terminal::ClearType::All))?;
                        viewer.grid = measure_grid(&info)?;
                        viewer.relayout();
                        true
                    }
                    Event::Key(_) if viewer.help_open() => {
                        viewer.apply(Command::ToggleHelp);
                        true
                    }
                    Event::Mouse(_) if viewer.help_open() => false,
                    Event::Mouse(m) => match m.kind {
                        MouseEventKind::ScrollDown => {
                            viewer.apply(Command::Scroll(3));
                            true
                        }
                        MouseEventKind::ScrollUp => {
                            viewer.apply(Command::Scroll(-3));
                            true
                        }
                        _ => false,
                    },
                    Event::Key(key) => match keys.feed(key, viewer.view_rows()) {
                        Some(Command::Quit) => break,
                        Some(cmd) => {
                            viewer.apply(cmd);
                            true
                        }
                        None => false,
                    },
                    _ => false,
                };
                if acted {
                    viewer.message.clear();
                    viewer.clamp_scroll();
                    viewer.draw(&mut out)?;
                }
            }
            Ok(Wake::Rendered) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}
