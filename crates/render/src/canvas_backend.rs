// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Optional raster providers for full interactive canvas frames.

use lantern_vector_doc::{ColorMode, Document};
use lantern_vector_geom::Affine;

use crate::{FrameStats, RenderOptions, Rendered, Renderer, clock, options::MAX_CONTEXT_SIDE};

/// The inputs to a full canvas render, before monitor profile conversion.
#[derive(Clone, Copy)]
pub struct CanvasFrame<'a> {
    pub doc: &'a Document,
    pub width: u32,
    pub height: u32,
    pub view: Affine,
    pub opts: &'a RenderOptions,
}

/// A provider for full canvas frames, used on the calling render thread.
pub trait CanvasBackend {
    /// Return the requested extent in row-major, premultiplied RGBA8 words as in
    /// [`Renderer::render_words`]. Return `None` for an unavailable or software device,
    /// unsupported artwork or options, or a failed render. The CPU draws the whole frame then.
    fn render(&mut self, frame: CanvasFrame<'_>) -> Option<Rendered<Vec<u32>>>;
}

impl Renderer {
    /// Draw a full canvas frame. With no provider this uses the existing CPU renderer. CMYK,
    /// soft proofing, Overprint Preview and Separations Preview always use the CPU.
    ///
    /// Callers using a provider must request full frames rather than copying from a previous
    /// frame or rendering a CPU patch. A provider frame is marked view-sized so it cannot be
    /// patched or kept for incremental composition by the canvas.
    pub fn render_canvas_words(&mut self, frame: CanvasFrame<'_>, backend: Option<&mut dyn CanvasBackend>) -> Rendered<Vec<u32>> {
        let CanvasFrame { doc, width, height, view, opts } = frame;
        if let Some(backend) = backend
            && doc.color_mode == ColorMode::Rgb
            && opts.proof.is_none()
            && !opts.overprint_preview
            && (1..=MAX_CONTEXT_SIDE).contains(&width)
            && (1..=MAX_CONTEXT_SIDE).contains(&height)
        {
            let start = clock::now();
            if let Some(img) = backend.render(frame)
                && (img.width, img.height) == (width, height)
                && img.pixels.len() == width as usize * height as usize
            {
                self.finish_measurement_only();
                self.stats = FrameStats::default();
                self.stats.view_sized = 1;
                self.stats.micros = clock::now().saturating_sub(start);
                return img;
            }
        }
        self.render_words(doc, width, height, view, opts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockBackend {
        calls: usize,
        output: Option<Rendered<Vec<u32>>>,
    }

    impl CanvasBackend for MockBackend {
        fn render(&mut self, frame: CanvasFrame<'_>) -> Option<Rendered<Vec<u32>>> {
            self.calls += 1;
            assert_eq!((frame.width, frame.height, frame.view), (3, 2, Affine::IDENTITY));
            self.output.take()
        }
    }

    fn frame<'a>(doc: &'a Document, opts: &'a RenderOptions) -> CanvasFrame<'a> {
        CanvasFrame { doc, width: 3, height: 2, view: Affine::IDENTITY, opts }
    }

    fn assert_cpu(frame: CanvasFrame<'_>, backend: Option<&mut dyn CanvasBackend>) {
        let mut renderer = Renderer::new();
        renderer.threads = 0;
        let expected = renderer.render_words(frame.doc, frame.width, frame.height, frame.view, frame.opts);
        let actual = renderer.render_canvas_words(frame, backend);
        assert_eq!((actual.width, actual.height, actual.pixels), (expected.width, expected.height, expected.pixels));
    }

    #[test]
    fn canvas_accepts_a_complete_provider_frame() {
        let mut renderer = Renderer::new();
        let doc = Document::new(3.0, 2.0);
        let opts = RenderOptions::default();
        let pixels = vec![u32::from_ne_bytes([32, 64, 128, 255]); 6];
        let mut backend = MockBackend { calls: 0, output: Some(Rendered { width: 3, height: 2, pixels: pixels.clone() }) };

        let actual = renderer.render_canvas_words(frame(&doc, &opts), Some(&mut backend));

        assert_eq!(backend.calls, 1);
        assert_eq!((actual.width, actual.height, actual.pixels), (3, 2, pixels));
        assert_eq!(renderer.stats.view_sized, 1);
        assert!(renderer.stats.view_sized_bounds().is_none());
    }

    #[test]
    fn absent_failed_or_malformed_provider_falls_back_to_cpu() {
        let doc = Document::new(3.0, 2.0);
        let opts = RenderOptions { background: Some([30, 50, 70, 255]), artboards: false, ..Default::default() };
        let frame = frame(&doc, &opts);
        assert_cpu(frame, None);
        let mut backend = MockBackend::default();
        assert_cpu(CanvasFrame { width: 0, ..frame }, Some(&mut backend));
        assert_eq!(backend.calls, 0);
        for output in [
            None,
            Some(Rendered { width: 2, height: 3, pixels: vec![0; 6] }),
            Some(Rendered { width: 3, height: 2, pixels: vec![0; 5] }),
        ] {
            let mut backend = MockBackend { calls: 0, output };
            assert_cpu(frame, Some(&mut backend));
            assert_eq!(backend.calls, 1);
        }
    }

    #[test]
    fn cmyk_and_print_previews_bypass_the_provider() {
        let mut doc = Document::new(3.0, 2.0);
        let mut backend = MockBackend::default();
        for opts in [
            RenderOptions { overprint_preview: true, ..Default::default() },
            RenderOptions { proof: Some(crate::proof::ProofSetup::default()), ..Default::default() },
            RenderOptions {
                proof: Some(crate::proof::ProofSetup { separations: Some(vec![]), ..Default::default() }),
                ..Default::default()
            },
        ] {
            assert_cpu(frame(&doc, &opts), Some(&mut backend));
        }
        doc.color_mode = ColorMode::Cmyk;
        assert_cpu(frame(&doc, &RenderOptions::default()), Some(&mut backend));
        assert_eq!(backend.calls, 0);
    }
}
