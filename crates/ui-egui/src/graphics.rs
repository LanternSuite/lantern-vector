// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Losing the graphics device, and the textures uploaded to it (#369).
//!
//! A window can lose its graphics device: a driver reset or a GPU hang on the desktop, the browser
//! dropping the page's WebGPU device or WebGL context. Everything uploaded to it is gone and
//! nothing it draws reaches the screen any more, while the app itself goes on.
//!
//! - The host reports the loss through a [`GraphicsLoss`] (from wgpu's device-lost callback, the
//!   canvas's `webglcontextlost` event), and the app keeps recovery copies of the modified
//!   documents at once ([`LanternVectorApp::graphics_lost`]).
//! - The web host then starts again with new graphics and a new egui context, handing it the same
//!   app. The app notices the new context and makes everything it uploaded to the old one again:
//!   its fonts and theme, the canvas, and every texture cache ([`TexCache`]).
//! - The desktop host can't give the window a new device. egui-wgpu hears of the loss through the
//!   same callback and keeps the lost device's surfaces when the window closes, since releasing a
//!   swapchain that still holds a frame the lost device couldn't present panics in the graphics
//!   driver layer (#6374).

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lantern::ui::primitives::textures::{LoadedPicture, ThumbRender};

use crate::LanternVectorApp;

/// Raised by the host when the window's graphics device is lost (from any thread), read on the UI
/// thread. Cheap to clone; the clones share the report.
#[derive(Clone, Default)]
pub struct GraphicsLoss(Arc<Mutex<Option<String>>>);

impl GraphicsLoss {
    /// The graphics device was lost (`why`, for the log): the next frame of `ctx` handles it. A
    /// second report before then adds nothing.
    pub fn report(&self, ctx: &egui::Context, why: impl Into<String>) {
        let why = why.into();
        log::error!("lantern-vector: the graphics device was lost: {why}");
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(why);
        ctx.request_repaint();
    }

    /// The loss reported since the last call, if any.
    pub fn take(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// A number naming egui context `ctx`, the same every call and different from every other
/// context's.
pub(crate) fn context_tag(ctx: &egui::Context) -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = egui::Id::unique("lantern-vector-context-tag");
    if let Some(tag) = ctx.data(|d| d.get_temp::<u64>(id)) {
        return tag;
    }
    ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(id, || NEXT.fetch_add(1, Ordering::Relaxed)))
}

thread_local! {
    /// Bumped when the UI moves to a new egui context: [`TexCache`]s made before are emptied.
    static EPOCH: Cell<u64> = const { Cell::new(0) };
}

/// The UI moved to a new egui context: every [`TexCache`] of this thread empties at its next use.
pub(crate) fn forget_textures() {
    EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
}

/// A per-thread cache holding textures (thumbnails, previews, samples). Textures belong to the
/// egui context they were uploaded to, so the cache goes back to `T::default()` when the UI moves
/// to another one ([`forget_textures`]). Used like the `RefCell` it wraps.
#[derive(Default)]
pub(crate) struct TexCache<T> {
    epoch: Cell<u64>,
    value: RefCell<T>,
}

impl<T: Default> TexCache<T> {
    /// Empty the cache if it was filled for another context.
    fn refresh(&self) {
        let now = EPOCH.with(Cell::get);
        if self.epoch.replace(now) != now {
            *self.value.borrow_mut() = T::default();
        }
    }

    pub(crate) fn borrow(&self) -> Ref<'_, T> {
        self.refresh();
        self.value.borrow()
    }

    pub(crate) fn borrow_mut(&self) -> RefMut<'_, T> {
        self.refresh();
        self.value.borrow_mut()
    }
}

impl LanternVectorApp {
    /// The window's graphics device was lost (`why`, from [`GraphicsLoss::take`]): recovery copies
    /// of the modified documents are written now, since the window may never draw again (even
    /// with Data Recovery turned off: they go when the documents are saved or closed) → whether
    /// every modified document has an up-to-date copy (none modified counts).
    pub fn graphics_lost(&mut self, why: &str) -> bool {
        if let Err(e) = self.session.execute("file.recovery.save", &serde_json::json!({})) {
            log::warn!("lantern-vector: no recovery copies after losing the graphics ({why}): {e}");
        }
        self.session.documents().iter().filter(|st| st.is_dirty()).all(|st| st.recovery.as_ref().is_some_and(|c| st.same_content(&c.doc)))
    }

    /// Textures live in one egui context. When the host hands the app a new one (it started again
    /// after losing its graphics), everything uploaded to the old one is made again: the fonts and
    /// theme, the canvas, the place cursor's thumbnails and every [`TexCache`]. The host hands it
    /// the window's context when it creates the app, so the first frame's input has the app's
    /// commands.
    pub fn adopt_context(&mut self, ctx: &egui::Context) {
        let tag = context_tag(ctx);
        self.ui_ctx = Some(ctx.clone());
        if self.context == tag {
            return;
        }
        if self.context != 0 {
            log::info!("lantern-vector: new graphics context: uploading the UI again");
            forget_textures();
            // The IME tracker's pass numbers are per context. A new context starts at pass 0; only
            // an explicit teardown guarantees it cannot look continuous with the old context's
            // last observed pass and reuse its owner/baseline generation.
            self.ime_context.end_viewport(ctx.viewport_id());
            self.canvas.texture = None;
            self.canvas.key = None;
        }
        self.context = tag;
    }
}

thread_local! {
    /// The one renderer of the small renders below.
    static RENDERER: RefCell<lantern_vector_render::Renderer> = RefCell::new(lantern_vector_render::Renderer::new());
}

/// A small document rendered at one pixel to the point (the tile previews of Brush Options),
/// transparent where nothing paints. `build` makes the document of `size_px` pixels, as points.
pub(crate) fn doc_image(size_px: [usize; 2], build: impl FnOnce(f64, f64) -> Option<lantern_vector_doc::Document>) -> Option<egui::ColorImage> {
    let doc = build(size_px[0] as f64, size_px[1] as f64)?;
    Some(RENDERER.with(|r| sized_image(&mut r.borrow_mut(), &doc, size_px)))
}

/// `doc`, a document of `size_px` pixels as points, rendered by `r` at one pixel to the point, transparent where
/// nothing paints.
pub(crate) fn sized_image(r: &mut lantern_vector_render::Renderer, doc: &lantern_vector_doc::Document, size_px: [usize; 2]) -> egui::ColorImage {
    let page = lantern_vector_geom::Rect::new(0.0, 0.0, size_px[0] as f64, size_px[1] as f64);
    crate::canvas::color_image_owned(r.render_region_words(doc, page, 1.0, false))
}

/// `region` of `doc` rendered by `r` on white, its longest side `px` pixels (artboard and page
/// thumbnails).
pub(crate) fn region_image(
    r: &mut lantern_vector_render::Renderer,
    doc: &lantern_vector_doc::Document,
    region: lantern_vector_geom::Rect,
    px: u32,
) -> egui::ColorImage {
    let scale = f64::from(px) / region.width().max(region.height()).max(1.0);
    crate::canvas::color_image_owned(r.render_region_words(doc, region, scale, true))
}

/// Whether [`picture`] renders as it is asked for: in unit tests (they look at the interface right after the frame that
/// asks) and with `LANTERN_VECTOR_SYNC_RENDER` set, as [`crate::thumb_worker::ThumbWorker::spawn`].
fn renders_at_once() -> bool {
    #[cfg(test)]
    if counters::IN_BACKGROUND.with(Cell::get) {
        return false;
    }
    cfg!(test) || std::env::var_os("LANTERN_VECTOR_SYNC_RENDER").is_some()
}

/// The picture `render` makes, on a background job, through the color settings that are active now, so a heavy one
/// never stalls a frame; no picture when it makes none. `render` owns what it reads.
pub(crate) fn picture(render: impl FnOnce(&mut lantern_vector_render::Renderer) -> Option<egui::ColorImage> + Send + 'static) -> ThumbRender {
    if renders_at_once() {
        #[cfg(test)]
        counters::UI_RENDERS.with(|n| n.set(n.get() + 1));
        return RENDERER.with(|r| render(&mut r.borrow_mut())).map_or(ThumbRender::Blank, ThumbRender::Ready);
    }
    let cms = lantern_vector_color::cms::active();
    ThumbRender::Later(Box::new(move |_| {
        let image = lantern_vector_color::cms::with_active(cms, || RENDERER.with(|r| render(&mut r.borrow_mut())));
        Ok(image.map_or(LoadedPicture::Blank, LoadedPicture::Image))
    }))
}

/// Where the pictures of [`picture`] were rendered, for the tests that check none is rendered on the UI thread.
#[cfg(test)]
pub(crate) mod counters {
    use std::cell::Cell;

    thread_local! {
        /// While set, [`super::picture`] gives this thread's pictures to background jobs, as the app does.
        pub(super) static IN_BACKGROUND: Cell<bool> = const { Cell::new(false) };
        /// The pictures rendered on this thread as they were asked for.
        pub(crate) static UI_RENDERS: Cell<usize> = const { Cell::new(0) };
    }

    /// While it lives, this thread's pictures are made by background jobs; [`UI_RENDERS`] starts at 0.
    pub(crate) struct Background(());

    impl Background {
        pub(crate) fn new() -> Self {
            IN_BACKGROUND.with(|b| b.set(true));
            UI_RENDERS.with(|n| n.set(0));
            Self(())
        }
    }

    impl Drop for Background {
        fn drop(&mut self) {
            IN_BACKGROUND.with(|b| b.set(false));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use lantern_vector_engine::Session;
    use lantern_vector_engine::cmd::recovery::{MemoryStore, RecoveryStore};

    use super::*;
    use crate::Services;

    /// One headless frame of the whole window (800×600) in `ctx`.
    fn frame(app: &mut LanternVectorApp, ctx: &egui::Context) {
        let raw = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))), ..Default::default() };
        crate::testing::app_frame(app, ctx, raw);
    }

    /// The name of texture `id` in `ctx`, if `ctx` has it.
    fn texture_name(ctx: &egui::Context, id: egui::TextureId) -> Option<String> {
        ctx.tex_manager().read().meta(id).map(|m| m.name.clone())
    }

    fn app() -> LanternVectorApp {
        let mut app = LanternVectorApp::new(Session::new(), Services::default());
        app.run("file.new", json!({"width": 200, "height": 100})).unwrap();
        app.run("shape.rectangle", json!({"x": 10, "y": 10, "width": 50, "height": 20})).unwrap();
        app
    }

    #[test]
    fn a_loss_is_reported_once_from_any_thread() {
        let (loss, ctx) = (GraphicsLoss::default(), crate::testing::ui_context());
        let (l, c) = (loss.clone(), ctx.clone());
        std::thread::spawn(move || {
            l.report(&c, "Unknown: driver reset");
            l.report(&c, "Destroyed");
        })
        .join()
        .unwrap();
        assert_eq!(loss.take().as_deref(), Some("Unknown: driver reset"), "the first report wins");
        assert_eq!(loss.take(), None, "handled once");
    }

    #[test]
    fn a_tex_cache_empties_when_the_ui_moves_to_a_new_context() {
        thread_local! {
            static CACHE: TexCache<Vec<u32>> = TexCache::default();
        }
        CACHE.with(|c| c.borrow_mut().push(7));
        assert_eq!(CACHE.with(|c| c.borrow().clone()), [7]);
        forget_textures();
        assert!(CACHE.with(|c| c.borrow().is_empty()), "emptied for the new context");
        CACHE.with(|c| c.borrow_mut().push(8));
        assert_eq!(CACHE.with(|c| c.borrow().clone()), [8], "and filled again");
    }

    /// After the graphics are lost, the app uploads its canvas to the new context.
    #[test]
    fn the_app_uploads_everything_again_in_a_new_context() {
        let mut app = app();
        app.canvas.worker_started = true; // render on this thread
        let old = crate::testing::ui_context();
        for _ in 0..3 {
            frame(&mut app, &old);
        }
        let canvas = app.canvas.texture.as_ref().map(egui::TextureHandle::id).expect("the canvas is drawn");
        assert_eq!(texture_name(&old, canvas).as_deref(), Some("canvas"));

        // The host lost its graphics and started again: same app, new context.
        let new = crate::testing::ui_context();
        for _ in 0..3 {
            frame(&mut app, &new);
        }
        let canvas = app.canvas.texture.as_ref().map(egui::TextureHandle::id).expect("the canvas is drawn again");
        assert_eq!(texture_name(&new, canvas).as_deref(), Some("canvas"), "uploaded to the new context");
    }

    #[test]
    fn losing_the_graphics_keeps_recovery_copies_at_once() {
        let store = Arc::new(MemoryStore::default());
        let mut app = LanternVectorApp::new(Session::new(), Services { recovery_store: Some(store.clone()), ..Default::default() });
        assert!(app.graphics_lost("test"), "nothing modified: nothing to lose");
        app.run("file.new", json!({"width": 200, "height": 100})).unwrap();
        app.run("shape.rectangle", json!({"x": 10, "y": 10, "width": 50, "height": 20})).unwrap();
        app.session.prefs.autosave_recovery = false;
        assert!(app.graphics_lost("test"), "copied even with Data Recovery off");
        assert_eq!(store.list().unwrap().iter().filter(|n| n.ends_with(".vectorcraft")).count(), 1);
        // Without a store the work isn't safe.
        assert!(!self::app().graphics_lost("test"));
    }
}
