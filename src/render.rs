//! Page rasterizing and compression on background threads, so input never waits on a render.

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::sync::{Arc, Condvar, Mutex};

use base64::Engine;
use flate2::{Compression, write::ZlibEncoder};
use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::page::Page;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

use crate::mode::{Mode, apply_mode};

/// One page to render, carrying everything a worker needs so it never touches viewer state.
pub(crate) struct Job {
    pub(crate) pdf: Arc<Pdf>,
    /// The viewer's generation when the job was made. Results from older generations are dropped.
    pub(crate) generation: u64,
    pub(crate) page: usize,
    pub(crate) scale: f32,
    /// Output size in pixels, padded to a whole number of cells.
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) strip_height: u32,
    pub(crate) mode: Mode,
}

/// One horizontal strip of a page, zlib-compressed and base64-encoded for the terminal.
pub(crate) struct Strip {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) payload: String,
}

pub(crate) struct Rendered {
    pub(crate) generation: u64,
    pub(crate) page: usize,
    pub(crate) strips: Vec<Strip>,
}

/// Rasterize a page, padded with transparency to exactly fill its cells.
fn rasterize<'a>(page: &'a Page<'a>, cache: &RenderCache<'a>, job: &Job) -> Vec<u8> {
    let pixmap = hayro::render(
        page,
        cache,
        &Default::default(),
        &RenderSettings::default(),
        &PixmapSettings { x_scale: job.scale, y_scale: job.scale, bg_color: WHITE },
    );
    let (src_w, src_h) = (pixmap.width() as usize, pixmap.height() as usize);
    let (w, h) = (job.width as usize, job.height as usize);
    // Rendered over opaque white, so premultiplied and straight alpha are identical.
    let src = pixmap.data_as_u8_slice();
    let mut rgba = vec![0u8; w * h * 4];
    let copy_w = src_w.min(w) * 4;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let band_rows = src_h.min(h).div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        for (band, dst) in rgba[..src_h.min(h) * w * 4].chunks_mut(band_rows * w * 4).enumerate() {
            scope.spawn(move || {
                for (i, row) in dst.chunks_mut(w * 4).enumerate() {
                    let y = band * band_rows + i;
                    let row = &mut row[..copy_w];
                    row.copy_from_slice(&src[y * src_w * 4..][..copy_w]);
                    apply_mode(row, job.mode);
                }
            });
        }
    });
    rgba
}

fn encode_strip(rgba: &[u8], width: u32, row_bytes: usize) -> Strip {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(rgba).expect("writing to a Vec cannot fail");
    Strip {
        width,
        height: (rgba.len() / row_bytes) as u32,
        payload: base64::engine::general_purpose::STANDARD.encode(z.finish().expect("writing to a Vec cannot fail")),
    }
}

fn render_strips<'a>(page: &'a Page<'a>, cache: &RenderCache<'a>, job: &Job) -> Vec<Strip> {
    let rgba = rasterize(page, cache, job);
    let row_bytes = job.width as usize * 4;
    std::thread::scope(|scope| {
        let handles: Vec<_> = rgba
            .chunks(job.strip_height as usize * row_bytes)
            .map(|chunk| scope.spawn(move || encode_strip(chunk, job.width, row_bytes)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

#[derive(Default)]
struct Queue {
    /// Most urgent first.
    jobs: VecDeque<Job>,
    /// (generation, page) of jobs a worker has taken but not finished.
    busy: HashSet<(u64, usize)>,
    done: Vec<Rendered>,
}

/// Called on a worker thread whenever a page finishes, so the event loop can collect it.
pub(crate) type OnRendered = Box<dyn Fn() + Send + Sync>;

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    on_rendered: OnRendered,
}

impl Shared {
    fn next_job(&self) -> Job {
        let mut q = self.queue.lock().unwrap();
        loop {
            if let Some(job) = q.jobs.pop_front() {
                q.busy.insert((job.generation, job.page));
                return job;
            }
            q = self.wake.wait(q).unwrap();
        }
    }

    fn finish(&self, rendered: Rendered) {
        let mut q = self.queue.lock().unwrap();
        q.busy.remove(&(rendered.generation, rendered.page));
        q.done.push(rendered);
        drop(q);
        (self.on_rendered)();
    }
}

/// A pool of render workers fed through one shared queue.
pub(crate) struct Renderer {
    shared: Arc<Shared>,
}

impl Renderer {
    /// Leaves one core for the input loop and the terminal writes.
    pub(crate) fn new(on_rendered: OnRendered) -> Self {
        let shared = Arc::new(Shared { queue: Mutex::default(), wake: Condvar::new(), on_rendered });
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1)).clamp(1, 4);
        for _ in 0..threads {
            let shared = shared.clone();
            std::thread::spawn(move || work(&shared));
        }
        Renderer { shared }
    }

    /// Replace the queue with `jobs`, most urgent first, and collect what finished since the last
    /// call. Jobs a worker is already on, or that just finished, are not queued again.
    pub(crate) fn exchange(&self, jobs: Vec<Job>) -> Vec<Rendered> {
        let mut q = self.shared.queue.lock().unwrap();
        let done = std::mem::take(&mut q.done);
        let fresh: VecDeque<Job> = jobs
            .into_iter()
            .filter(|j| {
                let key = (j.generation, j.page);
                !q.busy.contains(&key) && !done.iter().any(|r| (r.generation, r.page) == key)
            })
            .collect();
        q.jobs = fresh;
        if !q.jobs.is_empty() {
            self.shared.wake.notify_all();
        }
        done
    }

    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        let q = self.shared.queue.lock().unwrap();
        q.jobs.is_empty() && q.busy.is_empty() && q.done.is_empty()
    }
}

/// The render cache borrows from its document, so each document gets its own scope and cache.
fn work(shared: &Shared) {
    let mut job = shared.next_job();
    loop {
        let pdf = job.pdf.clone();
        let pages = pdf.pages();
        let cache = RenderCache::new();
        while Arc::ptr_eq(&job.pdf, &pdf) {
            let strips = render_strips(&pages[job.page], &cache, &job);
            shared.finish(Rendered { generation: job.generation, page: job.page, strips });
            job = shared.next_job();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn job(pdf: &Arc<Pdf>, page: usize) -> Job {
        let (w_pt, h_pt) = pdf.pages()[page].render_dimensions();
        let scale = 1000.0 / w_pt;
        Job {
            pdf: pdf.clone(),
            generation: 0,
            page,
            scale,
            width: 1000,
            height: ((h_pt * scale) as u32).div_ceil(20) * 20,
            strip_height: 240,
            mode: Mode::GlassInverted,
        }
    }

    #[test]
    fn reused_cache_renders_identical_pixels() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("sample/13_Concurrency_Bugs.pdf");
        let pdf = Arc::new(Pdf::new(std::fs::read(path).unwrap()).unwrap());
        let pages = pdf.pages();
        let shared = RenderCache::new();
        for _ in 0..2 {
            for page in 0..pages.len() {
                let j = job(&pdf, page);
                assert!(rasterize(&pages[page], &shared, &j) == rasterize(&pages[page], &RenderCache::new(), &j), "page {page}");
            }
        }
    }
}
