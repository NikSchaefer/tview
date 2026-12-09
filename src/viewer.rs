use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use crossterm::{cursor, queue, terminal};
use hayro::hayro_syntax::Pdf;

use crate::keys::{Command, HELP};
use crate::kitty;
use crate::mode::Mode;
use crate::render::{Job, OnRendered, Renderer, Strip};
use crate::term::Grid;

/// Where a page sits in the continuous strip, in cells.
struct Slot {
    top_row: i64,
    rows: i64,
    scale: f32,
}

/// How the zoom-1.0 page width is chosen.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Fit {
    /// Narrow enough that the tallest page fits on screen whole.
    Page,
    /// The full terminal width.
    Width,
}

impl Fit {
    fn label(self) -> &'static str {
        match self {
            Fit::Page => "fit-page",
            Fit::Width => "fit-width",
        }
    }
}

/// Pages are sent to the terminal as horizontal strips of this many rows. Small images keep
/// first paint fast and let the memory budget evict at a fine grain.
const TILE_ROWS: i64 = 12;

/// Upper bound on decoded image bytes we keep inside the terminal. Kitty-protocol terminals
/// silently drop old images past roughly 320 MB, which shows up as blank pages.
const TERMINAL_BUDGET: usize = 128 << 20;

/// (page, strip index within the page)
type Tile = (usize, i64);

pub(crate) struct Viewer {
    path: PathBuf,
    pdf: Arc<Pdf>,
    pub(crate) grid: Grid,
    /// Multiplies `fit_cols`.
    pub(crate) zoom: f32,
    pub(crate) fit: Fit,
    /// Page width at zoom 1.0, in cells.
    fit_cols: u32,
    pub(crate) mode: Mode,
    pub(crate) scroll: i64,
    /// Width of every page, in cells.
    cols: u32,
    slots: Vec<Slot>,
    renderer: Renderer,
    /// Bumped by every change that makes rendered strips wrong: layout, mode or document.
    generation: u64,
    /// Rendered strips for the current generation, keyed by page. Only pages near the view are kept.
    encoded: HashMap<usize, Vec<Strip>>,
    /// The terminal still holds images from an older generation. They stay on screen until every
    /// visible page has re-rendered, then are swapped out in one write so the view never flashes blank.
    stale: bool,
    /// Strips the terminal currently holds, with their decoded size in bytes.
    resident: HashMap<Tile, usize>,
    placed: HashSet<Tile>,
    pub(crate) message: String,
    status_visible: bool,
    /// The status row has text on it that must be cleared once the bar is hidden.
    status_drawn: bool,
    help_open: bool,
    /// Where the help box was drawn, as (col, row, width, height), so it can be erased.
    help_drawn: Option<(u16, u16, u16, u16)>,
}

fn load_pdf(path: &Path) -> Result<Pdf> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    match Pdf::new(data) {
        Ok(pdf) => Ok(pdf),
        Err(e) => bail!("could not parse PDF: {e:?}"),
    }
}

fn image_id((page, strip): Tile) -> u32 {
    (page as u32) * 1024 + strip as u32 + 1
}

impl Viewer {
    pub(crate) fn new(path: PathBuf, grid: Grid, on_rendered: OnRendered) -> Result<Self> {
        let mut v = Viewer {
            pdf: Arc::new(load_pdf(&path)?),
            path,
            grid,
            zoom: 1.0,
            fit: Fit::Page,
            fit_cols: 0,
            mode: Mode::GlassInverted,
            scroll: 0,
            cols: 0,
            slots: Vec::new(),
            renderer: Renderer::new(on_rendered),
            generation: 0,
            encoded: HashMap::new(),
            stale: false,
            resident: HashMap::new(),
            placed: HashSet::new(),
            message: String::new(),
            status_visible: false,
            status_drawn: false,
            help_open: false,
            help_drawn: None,
        };
        v.layout();
        Ok(v)
    }

    fn layout(&mut self) {
        let g = self.grid;
        let dims: Vec<(f32, f32)> = self.pdf.pages().iter().map(|p| p.render_dimensions()).collect();
        self.fit_cols = match self.fit {
            Fit::Width => g.cols,
            Fit::Page => {
                let view_px = (self.view_rows() * g.cell_h as i64) as f32;
                let width_px = dims.iter().map(|&(w, h)| view_px * w / h).fold(f32::INFINITY, f32::min);
                ((width_px / g.cell_w as f32) as u32).clamp(1, g.cols)
            }
        };
        self.cols = ((self.fit_cols as f32 * self.zoom).round() as u32).clamp(1, g.cols);
        let width_px = (self.cols * g.cell_w) as f32;
        let mut top_row = 0;
        self.slots.clear();
        for (w_pt, h_pt) in dims {
            let scale = width_px / w_pt;
            let height_px = (h_pt * scale) as u32;
            let rows = height_px.div_ceil(g.cell_h) as i64;
            self.slots.push(Slot { top_row, rows, scale });
            top_row += rows + 1;
        }
        self.clamp_scroll();
    }

    /// Rows pages can use: everything but the status bar, when it is shown.
    pub(crate) fn view_rows(&self) -> i64 {
        self.grid.rows as i64 - i64::from(self.status_visible)
    }

    pub(crate) fn help_open(&self) -> bool {
        self.help_open
    }

    fn total_rows(&self) -> i64 {
        self.slots.last().map_or(0, |s| s.top_row + s.rows)
    }

    pub(crate) fn clamp_scroll(&mut self) {
        let max = (self.total_rows() - self.view_rows()).max(0);
        self.scroll = self.scroll.clamp(0, max);
    }

    pub(crate) fn current_page(&self) -> usize {
        let probe = self.scroll + self.view_rows() / 3;
        self.slots.iter().rposition(|s| s.top_row <= probe).unwrap_or(0)
    }

    /// Position as (page, fraction into page) so it survives relayout and reload.
    fn anchor(&self) -> (usize, f64) {
        let p = self.current_page();
        match self.slots.get(p) {
            Some(s) => (p, (self.scroll - s.top_row) as f64 / s.rows.max(1) as f64),
            None => (0, 0.0),
        }
    }

    fn restore(&mut self, (page, frac): (usize, f64)) {
        if let Some(s) = self.slots.get(page.min(self.slots.len().saturating_sub(1))) {
            self.scroll = s.top_row + (frac * s.rows as f64) as i64;
        }
        self.clamp_scroll();
    }

    /// Drop everything rendered so far. What the terminal shows stays up until replacements are ready.
    fn invalidate(&mut self) {
        self.generation += 1;
        self.encoded.clear();
        self.stale = true;
    }

    fn job(&self, page: usize) -> Job {
        let slot = &self.slots[page];
        Job {
            pdf: self.pdf.clone(),
            generation: self.generation,
            page,
            scale: slot.scale,
            width: self.cols * self.grid.cell_w,
            height: slot.rows as u32 * self.grid.cell_h,
            strip_height: TILE_ROWS as u32 * self.grid.cell_h,
            mode: self.mode,
        }
    }

    /// Tiles on screen, and tiles worth having ready: the next screen, then half a screen back.
    fn wanted(&self) -> (Vec<Tile>, Vec<Tile>) {
        let view = self.view_rows();
        let visible = self.tiles_in(self.scroll, self.scroll + view);
        let mut nearby = self.tiles_in(self.scroll + view, self.scroll + 2 * view);
        nearby.extend(self.tiles_in(self.scroll - view / 2, self.scroll));
        (visible, nearby)
    }

    /// Queue renders for pages the view needs, most urgent first, and collect finished ones.
    /// Returns true when a visible page arrived, so the caller should redraw.
    pub(crate) fn sync(&mut self) -> bool {
        let (visible, nearby) = self.wanted();
        let mut pages = Vec::new();
        for &(page, strip) in visible.iter().chain(&nearby) {
            let missing = self.stale || !self.resident.contains_key(&(page, strip));
            if missing && !self.encoded.contains_key(&page) && !pages.contains(&page) {
                pages.push(page);
            }
        }
        let jobs = pages.into_iter().map(|p| self.job(p)).collect();
        let mut redraw = false;
        for done in self.renderer.exchange(jobs) {
            if done.generation == self.generation {
                redraw |= visible.iter().any(|t| t.0 == done.page);
                self.encoded.insert(done.page, done.strips);
            }
        }
        redraw
    }

    /// Upload a strip unless the terminal already has it. Returns false while its page is still rendering.
    fn send(&mut self, out: &mut impl Write, tile: Tile) -> io::Result<bool> {
        if self.resident.contains_key(&tile) {
            return Ok(true);
        }
        let Some(strips) = self.encoded.get(&tile.0) else {
            return Ok(false);
        };
        let strip = &strips[tile.1 as usize];
        kitty::transmit(out, image_id(tile), strip.width, strip.height, strip.payload.as_bytes())?;
        self.resident.insert(tile, (strip.width * strip.height * 4) as usize);
        Ok(true)
    }

    /// Strips overlapping document rows `lo..hi`.
    fn tiles_in(&self, lo: i64, hi: i64) -> Vec<Tile> {
        let mut tiles = Vec::new();
        for (page, s) in self.slots.iter().enumerate() {
            if s.top_row >= hi || s.top_row + s.rows <= lo {
                continue;
            }
            let first = (lo - s.top_row).max(0) / TILE_ROWS;
            let last = ((hi - s.top_row).min(s.rows) - 1) / TILE_ROWS;
            tiles.extend((first..=last).map(|t| (page, t)));
        }
        tiles
    }

    /// Document rows a strip covers, as (top, rows).
    fn tile_rows(&self, (page, strip): Tile) -> (i64, i64) {
        let s = &self.slots[page];
        let top = strip * TILE_ROWS;
        (s.top_row + top, TILE_ROWS.min(s.rows - top))
    }

    pub(crate) fn draw(&mut self, out: &mut impl Write) -> Result<()> {
        if self.help_open {
            return self.draw_help(out);
        }
        self.erase_help(out)?;
        if self.status_drawn && !self.status_visible {
            queue!(out, cursor::MoveTo(0, self.grid.rows as u16 - 1), terminal::Clear(terminal::ClearType::CurrentLine))?;
            self.status_drawn = false;
        }
        let g = self.grid;
        let view = self.view_rows();
        let visible = self.tiles_in(self.scroll, self.scroll + view);
        if self.stale {
            if !visible.iter().all(|t| self.encoded.contains_key(&t.0)) {
                self.draw_status(out)?;
                out.flush()?;
                return Ok(());
            }
            kitty::free_all(out)?;
            self.resident.clear();
            self.placed.clear();
            self.stale = false;
        }
        let mut ready = Vec::new();
        for &t in &visible {
            if self.send(out, t)? {
                ready.push(t);
            }
        }
        for t in self.placed.clone() {
            if !visible.contains(&t) {
                kitty::unplace(out, image_id(t))?;
                self.placed.remove(&t);
            }
        }
        for &t in &ready {
            let (doc_top, rows) = self.tile_rows(t);
            let top = doc_top - self.scroll;
            let row = top.max(0);
            let crop = row - top;
            let vis = (top + rows).min(view) - row;
            let cols = self.cols;
            queue!(out, cursor::MoveTo(((g.cols - cols) / 2) as u16, row as u16))?;
            kitty::place(out, image_id(t), crop * g.cell_h as i64, cols * g.cell_w, vis * g.cell_h as i64, cols, vis)?;
            self.placed.insert(t);
        }
        self.evict(out)?;
        self.draw_status(out)?;
        out.flush()?;
        Ok(())
    }

    /// Drop the strips farthest from the view until the terminal is back under budget, and
    /// forget rendered pages that have left the neighborhood of the view.
    fn evict(&mut self, out: &mut impl Write) -> io::Result<()> {
        let (visible, nearby) = self.wanted();
        let center = self.scroll + self.view_rows() / 2;
        let mut by_distance: Vec<Tile> = self.resident.keys().filter(|t| !visible.contains(t)).copied().collect();
        by_distance.sort_by_key(|&t| {
            let (top, rows) = self.tile_rows(t);
            std::cmp::Reverse((top + rows / 2 - center).abs())
        });
        let mut total: usize = self.resident.values().sum();
        for t in by_distance {
            if total <= TERMINAL_BUDGET {
                break;
            }
            kitty::free(out, image_id(t))?;
            total -= self.resident.remove(&t).unwrap_or(0);
            self.placed.remove(&t);
        }
        let near: HashSet<usize> = visible.iter().chain(&nearby).map(|t| t.0).collect();
        self.encoded.retain(|p, _| near.contains(p));
        Ok(())
    }

    fn draw_status(&mut self, out: &mut impl Write) -> io::Result<()> {
        if !self.status_visible {
            return Ok(());
        }
        self.status_drawn = true;
        let name = self.path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        let line = format!(
            " {name}  {}/{}  {} {:.0}%  {}  {}",
            self.current_page() + 1,
            self.slots.len(),
            self.fit.label(),
            self.zoom * 100.0,
            self.mode.label(),
            self.message
        );
        let line: String = line.chars().take(self.grid.cols as usize).collect();
        queue!(
            out,
            cursor::MoveTo(0, self.grid.rows as u16 - 1),
            terminal::Clear(terminal::ClearType::CurrentLine)
        )?;
        write!(out, "\x1b[2m{line}\x1b[0m")
    }

    /// Images draw over text, so the page comes off screen while the help box is up.
    fn draw_help(&mut self, out: &mut impl Write) -> Result<()> {
        for t in self.placed.drain() {
            kitty::unplace(out, image_id(t))?;
        }
        self.erase_help(out)?;
        let key_w = HELP.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0);
        let lines: Vec<String> = HELP.iter().map(|(k, a)| format!("{k}{}  {a}", " ".repeat(key_w - k.chars().count()))).collect();
        let (cols, rows) = (self.grid.cols as usize, self.grid.rows as usize);
        let inner = (lines.iter().map(|l| l.chars().count()).max().unwrap_or(0) + 2).min(cols.saturating_sub(2));
        let height = (lines.len() + 2).min(rows);
        let (x, y) = ((cols - (inner + 2).min(cols)) / 2, (rows - height) / 2);
        let title = " keys ";
        let top = format!("╭─{title}{}╮", "─".repeat(inner.saturating_sub(title.len() + 1)));
        let bottom = format!("╰{}╯", "─".repeat(inner));
        let body = lines.iter().take(height.saturating_sub(2)).map(|l| {
            let text: String = format!(" {l}").chars().take(inner).collect();
            let pad = inner - text.chars().count();
            format!("│{text}{}│", " ".repeat(pad))
        });
        for (i, line) in std::iter::once(top).chain(body).chain(std::iter::once(bottom)).take(height).enumerate() {
            queue!(out, cursor::MoveTo(x as u16, (y + i) as u16))?;
            write!(out, "{line}")?;
        }
        self.help_drawn = Some((x as u16, y as u16, (inner + 2) as u16, height as u16));
        self.draw_status(out)?;
        out.flush()?;
        Ok(())
    }

    fn erase_help(&mut self, out: &mut impl Write) -> io::Result<()> {
        if let Some((x, y, w, h)) = self.help_drawn.take() {
            for row in y..y + h {
                queue!(out, cursor::MoveTo(x, row))?;
                write!(out, "{}", " ".repeat(w as usize))?;
            }
        }
        Ok(())
    }

    /// Upload one rendered strip from just outside the view. Returns false when none is waiting.
    pub(crate) fn prefetch(&mut self, out: &mut impl Write) -> io::Result<bool> {
        if self.stale {
            return Ok(false);
        }
        let (_, nearby) = self.wanted();
        for t in nearby {
            if !self.resident.contains_key(&t) && self.send(out, t)? {
                out.flush()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn reload(&mut self) {
        let anchor = self.anchor();
        match load_pdf(&self.path) {
            Ok(pdf) => {
                self.pdf = Arc::new(pdf);
                self.invalidate();
                self.layout();
                self.restore(anchor);
                self.message = "reloaded".into();
            }
            Err(e) => self.message = format!("reload failed: {e}"),
        }
    }

    pub(crate) fn relayout(&mut self) {
        let anchor = self.anchor();
        self.invalidate();
        self.layout();
        self.restore(anchor);
    }

    pub(crate) fn jump_to_page(&mut self, page: usize) {
        self.restore((page, 0.0));
    }

    /// `Quit` is the caller's to handle, since it ends the event loop.
    pub(crate) fn apply(&mut self, cmd: Command) {
        match cmd {
            Command::Quit => {}
            Command::Scroll(rows) => self.scroll += rows,
            Command::ScrollToEnd => self.scroll = i64::MAX,
            Command::JumpToPage(page) => self.jump_to_page(page),
            Command::NextPage => self.jump_to_page(self.current_page() + 1),
            Command::PrevPage => self.jump_to_page(self.current_page().saturating_sub(1)),
            Command::ZoomIn => {
                let max = self.grid.cols as f32 / self.fit_cols as f32;
                self.zoom = (self.zoom + 0.1).min(max);
                self.relayout();
            }
            Command::ZoomOut => {
                self.zoom = (self.zoom - 0.1).max(0.2);
                self.relayout();
            }
            Command::FitWidth => {
                self.fit = Fit::Width;
                self.zoom = 1.0;
                self.relayout();
            }
            Command::ToggleFit => {
                self.fit = match self.fit {
                    Fit::Page => Fit::Width,
                    Fit::Width => Fit::Page,
                };
                self.zoom = 1.0;
                self.relayout();
            }
            Command::CycleMode => {
                self.mode = self.mode.next();
                self.invalidate();
            }
            Command::Reload => self.reload(),
            Command::ToggleStatus => {
                self.status_visible = !self.status_visible;
                // The status bar takes a row, which changes how wide a whole page can be.
                if self.fit == Fit::Page {
                    self.relayout();
                }
            }
            Command::ToggleHelp => self.help_open = !self.help_open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const GRID: Grid = Grid { cols: 100, rows: 40, cell_w: 10, cell_h: 20 };

    fn sample_fit_page(name: &str) -> Viewer {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("sample").join(name);
        Viewer::new(path, GRID, Box::new(|| {})).unwrap()
    }

    /// Most tests pin full-width layout numbers.
    fn sample(name: &str) -> Viewer {
        let mut v = sample_fit_page(name);
        v.apply(Command::FitWidth);
        v
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf29ce484222325, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
    }

    /// Run the main loop's render steps until the workers have nothing left to do.
    fn settle(v: &mut Viewer, out: &mut Vec<u8>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let redraw = v.sync();
            if redraw {
                v.draw(out).unwrap();
            }
            let sent = v.prefetch(out).unwrap();
            if !redraw && !sent && v.renderer.is_idle() {
                return;
            }
            assert!(Instant::now() < deadline, "renderer never went idle");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn act(v: &mut Viewer, out: &mut Vec<u8>, cmd: Command) {
        v.apply(cmd);
        v.clamp_scroll();
        v.draw(out).unwrap();
        settle(v, out);
    }

    /// Replays terminal output and reduces it to what is on screen: each placed image with its
    /// cursor position, placement parameters and pixel payload, plus the status line text.
    fn screen(out: &[u8]) -> u64 {
        use std::collections::BTreeMap;
        let s = String::from_utf8_lossy(out);
        let mut images: HashMap<String, String> = HashMap::new();
        let mut placements: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut uploading = String::new();
        let mut cursor = String::new();
        let mut status = String::new();
        let mut rest = &s[..];
        while !rest.is_empty() {
            if let Some(body) = rest.strip_prefix("\x1b_G") {
                let end = body.find("\x1b\\").unwrap();
                let (ctrl, payload) = body[..end].split_once(';').unwrap_or((&body[..end], ""));
                let keys: HashMap<&str, &str> = ctrl.split(',').filter_map(|kv| kv.split_once('=')).collect();
                match (keys.get("a").copied(), keys.get("d").copied()) {
                    (Some("t"), _) => {
                        uploading = keys["i"].to_string();
                        images.insert(uploading.clone(), payload.to_string());
                    }
                    (None, _) => images.get_mut(&uploading).unwrap().push_str(payload),
                    (Some("p"), _) => {
                        placements.insert(keys["i"].to_string(), (cursor.clone(), ctrl.to_string()));
                    }
                    (Some("d"), Some("i")) => {
                        placements.remove(keys["i"]);
                    }
                    (Some("d"), Some("I")) => {
                        placements.remove(keys["i"]);
                        images.remove(keys["i"]);
                    }
                    (Some("d"), Some("A")) => {
                        placements.clear();
                        images.clear();
                    }
                    other => panic!("unexpected command {other:?}"),
                }
                rest = &body[end + 2..];
            } else if let Some(body) = rest.strip_prefix("\x1b[") {
                let end = body.find(|c: char| c.is_ascii_alphabetic()).unwrap();
                if body[end..].starts_with('H') {
                    cursor = body[..end].to_string();
                }
                if &body[..=end] == "2m" {
                    let text_end = body.find("\x1b[0m").unwrap();
                    status = body[end + 1..text_end].to_string();
                    rest = &body[text_end + 4..];
                    continue;
                }
                rest = &body[end + 1..];
            } else {
                let next = rest.find('\x1b').unwrap_or(rest.len());
                rest = &rest[next..];
            }
        }
        let mut canon = format!("status {status}\n");
        for (id, (at, ctrl)) in &placements {
            canon += &format!("{id} at {at} {ctrl} data {:x}\n", fnv1a(images[id].as_bytes()));
        }
        fnv1a(canon.as_bytes())
    }

    #[test]
    fn pages_stack_with_one_row_gap() {
        let v = sample("13_Concurrency_Bugs.pdf");
        assert!(v.slots.len() > 1);
        for pair in v.slots.windows(2) {
            assert_eq!(pair[1].top_row, pair[0].top_row + pair[0].rows + 1);
        }
        assert_eq!(v.slots[0].rows, 65);
        assert_eq!(v.cols, GRID.cols);
    }

    #[test]
    fn fit_page_by_default_and_z_toggles_to_full_width() {
        let mut v = sample_fit_page("13_Concurrency_Bugs.pdf");
        assert!(v.slots.iter().all(|s| s.rows <= v.view_rows()));
        assert!(v.cols < GRID.cols);
        v.apply(Command::ToggleStatus);
        assert!(v.slots.iter().all(|s| s.rows <= v.view_rows()), "still fits with the status bar");
        v.apply(Command::ToggleFit);
        assert_eq!(v.cols, GRID.cols);
        v.apply(Command::ToggleFit);
        assert!(v.slots.iter().all(|s| s.rows <= v.view_rows()));
    }

    #[test]
    fn zoom_in_from_fit_page_stops_at_full_width() {
        let mut v = sample_fit_page("13_Concurrency_Bugs.pdf");
        for _ in 0..50 {
            v.apply(Command::ZoomIn);
        }
        assert_eq!(v.cols, GRID.cols);
    }

    #[test]
    fn tiles_cover_only_overlapping_strips() {
        let v = sample("13_Concurrency_Bugs.pdf");
        assert_eq!(v.tiles_in(0, 39), vec![(0, 0), (0, 1), (0, 2), (0, 3)]);
        assert_eq!(v.tiles_in(60, 70), vec![(0, 5), (1, 0)]);
        assert_eq!(v.tiles_in(65, 66), Vec::<Tile>::new());
        assert_eq!(v.tile_rows((0, 5)), (60, 5));
        assert_eq!(v.tile_rows((1, 0)), (66, 12));
    }

    #[test]
    fn anchor_survives_zoom() {
        let mut v = sample("13_Concurrency_Bugs.pdf");
        v.jump_to_page(2);
        v.scroll += 20;
        let page = v.current_page();
        v.zoom = 0.5;
        v.relayout();
        assert_eq!(v.current_page(), page);
    }

    /// The same session the synchronous viewer was pinned with; the final screen must match it.
    #[test]
    fn session_ends_on_the_same_screen_as_the_synchronous_viewer() {
        let mut v = sample("13_Concurrency_Bugs.pdf");
        v.status_visible = true;
        let mut out = Vec::new();
        v.draw(&mut out).unwrap();
        settle(&mut v, &mut out);
        act(&mut v, &mut out, Command::Scroll(50));
        act(&mut v, &mut out, Command::JumpToPage(3));
        v.zoom = 0.6;
        v.relayout();
        v.draw(&mut out).unwrap();
        settle(&mut v, &mut out);
        act(&mut v, &mut out, Command::CycleMode);
        act(&mut v, &mut out, Command::ScrollToEnd);
        assert!(!v.placed.is_empty());
        assert_eq!(screen(&out), 9571644868379042263);
    }

    #[test]
    fn old_images_stay_until_every_visible_page_is_ready() {
        let mut v = sample("13_Concurrency_Bugs.pdf");
        let mut out = Vec::new();
        v.draw(&mut out).unwrap();
        settle(&mut v, &mut out);
        v.apply(Command::CycleMode);
        let mark = out.len();
        v.draw(&mut out).unwrap();
        assert!(!out[mark..].windows(3).any(|w| w == b"\x1b_G"), "no image commands before replacements exist");

        let mark = out.len();
        settle(&mut v, &mut out);
        let swap = &out[mark..];
        let free_all = swap.windows(9).position(|w| w == b"a=d,d=A,q").expect("old images freed");
        let first_upload = swap.windows(4).position(|w| w == b"a=t,").expect("new images sent");
        assert!(free_all < first_upload);
        assert_eq!(swap.windows(9).filter(|w| *w == b"a=d,d=A,q").count(), 1);
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    #[test]
    fn status_bar_hidden_by_default_and_pages_use_every_row() {
        let mut v = sample("13_Concurrency_Bugs.pdf");
        let mut out = Vec::new();
        v.draw(&mut out).unwrap();
        settle(&mut v, &mut out);
        assert_eq!(v.view_rows(), GRID.rows as i64);
        assert!(!contains(&out, "13_Concurrency_Bugs.pdf"));
        assert!(contains(&out, ",r=4,"), "bottom strip reaches the last row");
    }

    #[test]
    fn tab_shows_then_clears_the_status_bar() {
        let mut v = sample("13_Concurrency_Bugs.pdf");
        let mut out = Vec::new();
        settle(&mut v, &mut out);
        act(&mut v, &mut out, Command::ToggleStatus);
        assert!(contains(&out, "13_Concurrency_Bugs.pdf  1/8"));
        let mark = out.len();
        act(&mut v, &mut out, Command::ToggleStatus);
        assert!(contains(&out[mark..], "\x1b[40;1H\x1b[2K"), "status row cleared");
        assert!(!contains(&out[mark..], "13_Concurrency_Bugs.pdf"));
    }

    #[test]
    fn help_takes_the_page_off_screen_and_puts_it_back() {
        let mut v = sample("13_Concurrency_Bugs.pdf");
        let mut out = Vec::new();
        settle(&mut v, &mut out);
        let placed = v.placed.len();
        assert!(placed > 0);

        let mark = out.len();
        act(&mut v, &mut out, Command::ToggleHelp);
        let help = &out[mark..];
        assert!(v.placed.is_empty());
        assert_eq!(help.windows(9).filter(|w| *w == b"a=d,d=i,i").count(), placed);
        assert!(contains(help, "toggle this help") && contains(help, "╭─ keys"));

        let mark = out.len();
        act(&mut v, &mut out, Command::ToggleHelp);
        assert_eq!(v.placed.len(), placed);
        assert!(!contains(&out[mark..], "a=t,"), "page comes back without re-sending image data");
    }
}
