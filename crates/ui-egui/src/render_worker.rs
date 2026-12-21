// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Background rendering (native): heavy documents render off the UI thread while the canvas shows
//! the previous frame reprojected to the current view. A second worker renders a low-resolution
//! frame for the parts that frame does not reach (`canvas::fill_uncovered`). Light documents
//! render synchronously so edits never lag behind overlays, after a first frame that renders here
//! too: the UI thread waits for it only briefly (`canvas::raster::FIRST_FRAME_GRACE`).

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use lantern::platform::clock::monotonic_ms;
use lantern_vector_doc::Document;
use lantern_vector_engine::file_access::ScopeHandle;
use lantern_vector_geom::Affine;
use lantern_vector_render::{RenderOptions, Rendered, Renderer};

use crate::CacheKey;

pub struct Job {
    pub key: CacheKey,
    pub doc: Arc<Document>,
    pub w: u32,
    pub h: u32,
    pub view: Affine,
    pub opts: RenderOptions,
    /// The automation roots in force where the job was made: the render reads linked files under
    /// them, as it would on that thread.
    pub scope: ScopeHandle,
    /// The document's deferred live-effect plug-in stages and first-view budget: the render runs
    /// inside their view ([`lantern_vector_plugins::deferred::Deferrals::view`]).
    pub effects: lantern_vector_plugins::deferred::Deferrals,
    /// The render may copy pixels from the worker's last frame ([`crate::canvas::render_job`]).
    /// Off: it renders the whole frame.
    pub may_copy: bool,
    /// The worker may keep the frame for its next frame to copy from
    /// ([`crate::canvas::render_job`]). Off: the worker holds no frame after this one.
    pub may_keep: bool,
    /// The display profile the finished frame is converted into ([`crate::display_profile`]).
    /// The frame the worker keeps stays sRGB.
    pub display: Option<Arc<lantern::color_ui::display::DisplayTransform>>,
}

pub struct Done {
    pub key: CacheKey,
    /// The document rendered, and the options it was rendered with.
    pub doc: Arc<Document>,
    pub opts: RenderOptions,
    /// The frame's pixels, a pixel a word ([`Renderer::render_words`]).
    pub img: Rendered<Vec<u32>>,
    pub ms: f64,
    /// [`lantern_vector_render::FrameStats::moved`] of the frame.
    pub moved: usize,
    /// The frame holds pixels copied from the worker's last frame ([`crate::canvas::render_job`]),
    /// and `ms` is the time of the copy and of the parts rendered.
    pub reused: bool,
    /// The frame drew art in a way that depends on its size
    /// ([`lantern_vector_render::FrameStats::view_sized`]): a part of it drawn on its own may differ.
    pub view_sized: bool,
}

/// Render `job` as the worker thread does: inside the job's automation roots and deferred
/// effects, with the worker's renderer `r` and its last frame `kept`.
pub(crate) fn render(r: &mut Renderer, kept: &mut Option<crate::canvas::KeptFrame>, job: Job) -> Done {
    let t0 = monotonic_ms();
    let frame = job.scope.clone().run(|| job.effects.view(|| crate::canvas::render_job(r, kept, &job)));
    let ms = monotonic_ms() - t0;
    Done { key: job.key, doc: job.doc, opts: job.opts, img: frame.img, ms, moved: frame.moved, reused: frame.reused, view_sized: frame.view_sized }
}

pub struct Worker {
    tx: Sender<Job>,
    rx: Receiver<Done>,
    pub pending: Option<CacheKey>,
    /// What starts the thread again when it has stopped ([`Worker::submit`]); none for a controlled worker.
    respawn: Option<egui::Context>,
}

/// The frame a job whose render panicked gives: its size, nothing drawn. The canvas shows it as it shows a frame, so the
/// panic costs one frame and not the worker.
pub(crate) fn blank(job: &Job) -> Done {
    Done {
        key: job.key.clone(),
        doc: Arc::clone(&job.doc),
        opts: job.opts.clone(),
        img: Rendered { width: job.w, height: job.h, pixels: vec![0u32; (job.w as usize).saturating_mul(job.h as usize)] },
        ms: 0.0,
        moved: 0,
        reused: false,
        view_sized: false,
    }
}

/// The worker thread's loop: take the newest job, render it with `render` (which is told when the job before it
/// panicked, so it starts from a fresh renderer) and send the frame; a job that panics sends a blank frame and the loop
/// goes on. Ends when either channel is closed.
pub(crate) fn run_jobs(jobs: Receiver<Job>, done_tx: Sender<Done>, ctx: egui::Context, mut render: impl FnMut(Job, bool) -> Done) {
    let mut panicked = false;
    while let Ok(mut job) = jobs.recv() {
        // Skip stale jobs: only the newest matters.
        while let Ok(newer) = jobs.try_recv() {
            job = newer;
        }
        let fallback = blank(&job);
        let done = match lantern_vector_engine::guard::catch_panic(|| render(job, std::mem::take(&mut panicked))) {
            Ok(done) => done,
            Err(message) => {
                log::error!("lantern-vector: a canvas render panicked: {message}");
                panicked = true;
                fallback
            }
        };
        if done_tx.send(done).is_err() {
            break;
        }
        ctx.request_repaint();
    }
}

impl Worker {
    /// Spawn the worker thread (None on wasm, where rendering stays synchronous).
    pub fn spawn(ctx: egui::Context) -> Option<Self> {
        if cfg!(target_arch = "wasm32") {
            return None;
        }
        let (tx, rx) = Self::start(&ctx)?;
        Some(Self { tx, rx, pending: None, respawn: Some(ctx) })
    }

    fn start(ctx: &egui::Context) -> Option<(Sender<Job>, Receiver<Done>)> {
        let (tx, jobs) = channel::<Job>();
        let (done_tx, rx) = channel::<Done>();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("lantern-vector-render".into())
            .spawn(move || {
                let mut r = Renderer::new();
                let mut kept = None;
                run_jobs(jobs, done_tx, ctx, move |job, after_panic| {
                    if after_panic {
                        // The state a panic stopped in is not trusted.
                        r = Renderer::new();
                        kept = None;
                    }
                    render(&mut r, &mut kept, job)
                });
            })
            .ok()?;
        Some((tx, rx))
    }

    /// A controlled worker: tests receive jobs and decide when a frame completes.
    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, Receiver<Job>, Sender<Done>) {
        let (tx, jobs) = channel();
        let (done_tx, rx) = channel();
        (Self { tx, rx, pending: None, respawn: None }, jobs, done_tx)
    }

    /// [`Worker::test_channel`] for a worker that starts a real thread when its jobs are not taken any more.
    #[cfg(test)]
    pub(crate) fn test_channel_respawning(ctx: egui::Context) -> (Self, Receiver<Job>, Sender<Done>) {
        let (mut worker, jobs, done_tx) = Self::test_channel();
        worker.respawn = Some(ctx);
        (worker, jobs, done_tx)
    }

    /// Queue `job`, unless the job pending is the same frame. Whether it was queued.
    pub fn submit(&mut self, job: Job) -> bool {
        if self.pending.as_ref() == Some(&job.key) {
            return false;
        }
        self.pending = Some(job.key.clone());
        match self.tx.send(job) {
            Ok(()) => true,
            // A worker that has stopped is started again; without one the canvas keeps the frame it shows.
            Err(std::sync::mpsc::SendError(job)) => match self.respawn.as_ref().and_then(Self::start) {
                Some((tx, rx)) => {
                    (self.tx, self.rx) = (tx, rx);
                    self.tx.send(job).is_ok()
                }
                None => false,
            },
        }
    }

    /// The newest finished frame, if any.
    pub fn poll(&mut self) -> Option<Done> {
        self.newest(None)
    }

    /// The newest finished frame, waiting up to `timeout` for one when none has finished yet.
    pub fn wait(&mut self, timeout: std::time::Duration) -> Option<Done> {
        let first = self.rx.try_recv().ok().or_else(|| self.rx.recv_timeout(timeout).ok())?;
        self.newest(Some(first))
    }

    /// The newest of `first` and the frames finished since, the pending job cleared when it is
    /// the one.
    fn newest(&mut self, first: Option<Done>) -> Option<Done> {
        let mut last = first;
        while let Ok(d) = self.rx.try_recv() {
            last = Some(d);
        }
        if let Some(d) = &last
            && self.pending.as_ref() == Some(&d.key)
        {
            self.pending = None;
        }
        last
    }
}
