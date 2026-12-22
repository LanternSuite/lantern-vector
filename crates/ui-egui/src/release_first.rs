// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! A click on the canvas and the keys typed right after it: the canvas takes the click's release before the keys.
//!
//! The runtime ends a frame's input at a press, so the release of a click and the keys typed after it come in the
//! frame after the press. The keys are routed at the start of a frame, before the canvas is drawn, and the tool takes
//! the release when the canvas is drawn: the Type tool starts its edit at the release, so the first letter typed with
//! it went to the keys of no edit ("Hizli" typed as "izli"), and a Delete after a click acted before the click's
//! release. [`cut_after_release`] holds back the events after such a release, so the frame carries the release alone
//! and the frame after it the keys, to an edit that has the keyboard by then.

use egui::{Event, PointerButton, ViewportId};

use crate::LanternVectorApp;

/// Whether `event` is typing, a key press or a clipboard command.
fn is_key(event: &Event) -> bool {
    matches!(event, Event::Key { pressed: true, .. } | Event::Text(_) | Event::Ime(_) | Event::Paste(_) | Event::Copy | Event::Cut)
}

/// The main window's raw input, in the app's input hook before the runtime reads it: the events of an earlier frame
/// that were held come first, and the keys after the release of a press on the canvas, with the release in the same
/// frame, wait for the frames after it.
///
/// A press and its release in one frame reach the runtime a frame apart (it ends the frame at the press), so the keys
/// then wait one frame more: the frame of the release has no keys.
pub(crate) fn cut_after_release(app: &mut LanternVectorApp, ctx: &egui::Context, raw: &mut egui::RawInput) {
    if raw.viewport_id != ViewportId::ROOT {
        return;
    }
    if !app.canvas.held_input.is_empty() {
        if app.canvas.held_frames > 1 {
            // What comes meanwhile comes after the events held.
            app.canvas.held_frames -= 1;
            let mut later = std::mem::take(&mut raw.events);
            app.canvas.held_input.append(&mut later);
            ctx.request_repaint();
            return;
        }
        let mut events = std::mem::take(&mut app.canvas.held_input);
        events.append(&mut raw.events);
        raw.events = events;
        app.canvas.held_frames = 0;
    }
    let canvas = app.view().map(|view| view.rect);
    let mut pressed_here = false;
    let mut cut = None;
    for (at, event) in raw.events.iter().enumerate() {
        let Event::PointerButton { pos, button: PointerButton::Primary, pressed, .. } = event else { continue };
        if *pressed {
            app.canvas.press_on_canvas = canvas.is_some_and(|rect| rect.contains(*pos));
            pressed_here |= app.canvas.press_on_canvas;
        } else if std::mem::take(&mut app.canvas.press_on_canvas) && raw.events[at + 1..].iter().any(is_key) {
            cut = Some(at + 1);
            break;
        }
    }
    if let Some(at) = cut {
        app.canvas.held_input = raw.events.split_off(at);
        app.canvas.held_frames = if pressed_here { 2 } else { 1 };
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use egui::{Event, Key, Modifiers, PointerButton, Pos2};
    use serde_json::json;

    use crate::LanternVectorApp;
    use lantern_vector_doc::NodeKind;
    use lantern_vector_engine::Session;
    use lantern_vector_geom::Point;

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
    }

    fn typed(text: &str) -> Event {
        Event::Text(text.to_owned())
    }

    /// An app with an empty document, in a window that has laid the canvas out.
    fn laid_out() -> (LanternVectorApp, egui::Context) {
        let mut app = LanternVectorApp::new(Session::new(), Default::default());
        app.session.prefs.placeholder_text = false;
        app.session.execute("file.new", &json!({"width": 400, "height": 300})).unwrap();
        let ctx = crate::testing::ui_context();
        for _ in 0..3 {
            frame(&mut app, &ctx, vec![]);
        }
        (app, ctx)
    }

    /// One frame of the whole app with `events` as its raw input.
    fn frame(app: &mut LanternVectorApp, ctx: &egui::Context, events: Vec<Event>) {
        let screen = egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0));
        crate::testing::app_frame(app, ctx, egui::RawInput { screen_rect: Some(screen), events, ..Default::default() });
    }

    /// The text of every type object in the active document, in order.
    fn texts(app: &LanternVectorApp) -> Vec<String> {
        let mut found = Vec::new();
        app.session.active().unwrap().doc.walk(|node| {
            if let NodeKind::Text(text) = &node.kind {
                found.push(text.plain_text());
            }
        });
        found
    }

    /// Clicks with the Type tool at the document point (100, 100) and types "Hizli yazi" with the release and the
    /// characters in the frames `frames` lists after the press (the press is the first frame's last event).
    fn click_and_type(frames: &[&[&str]]) -> Vec<String> {
        let (mut app, ctx) = laid_out();
        app.select_tool("type");
        let at = app.canvas_view().unwrap().to_screen(Point::new(100.0, 100.0));
        let mut steps: Vec<Vec<Event>> = vec![vec![Event::PointerMoved(at), button(at, true)]];
        for words in frames {
            steps.push(words.iter().map(|w| if *w == "<up>" { button(at, false) } else { typed(w) }).collect());
        }
        for events in steps {
            frame(&mut app, &ctx, events);
        }
        for _ in 0..6 {
            frame(&mut app, &ctx, vec![]);
        }
        texts(&app)
    }

    /// The first letter typed in the frame of the click's release goes into the new text with the others.
    #[test]
    fn the_type_tool_takes_the_letters_typed_in_the_frame_of_the_release() {
        // The release and every letter in one frame after the press.
        assert_eq!(click_and_type(&[&["<up>", "H", "i", "z", "l", "i", " ", "y", "a", "z", "i"]]), ["Hizli yazi"]);
        // The release with the first letter, the others one to a frame.
        assert_eq!(click_and_type(&[&["<up>", "H"], &["i"], &["z"], &["l"], &["i"]]), ["Hizli"]);
        // The release alone, then the letters.
        assert_eq!(click_and_type(&[&["<up>"], &["H"], &["i"]]), ["Hi"]);
        // The press and the release in the first frame, the letters in it too.
        let (mut app, ctx) = laid_out();
        app.select_tool("type");
        let at = app.canvas_view().unwrap().to_screen(Point::new(100.0, 100.0));
        frame(&mut app, &ctx, vec![Event::PointerMoved(at), button(at, true), button(at, false), typed("H"), typed("i")]);
        for _ in 0..6 {
            frame(&mut app, &ctx, vec![]);
        }
        assert_eq!(texts(&app), ["Hi"]);
    }

    /// A Delete in the frame of the release of a click on an object deletes the object the click selected.
    #[test]
    fn a_delete_in_the_frame_of_the_release_deletes_the_clicked_object() {
        for same_frame in [true, false] {
            let (mut app, ctx) = laid_out();
            let id = app.session.execute("shape.rectangle", &json!({"x": 50, "y": 50, "width": 100, "height": 100})).unwrap()["id"].as_u64().unwrap();
            app.run("select.none", json!({})).unwrap();
            app.select_tool("selection");
            frame(&mut app, &ctx, vec![]);
            let at = app.canvas_view().unwrap().to_screen(Point::new(100.0, 100.0));
            let delete = |pressed| Event::Key { key: Key::Delete, physical_key: None, pressed, repeat: false, modifiers: Modifiers::NONE };
            let node = |app: &LanternVectorApp| app.session.active().unwrap().doc.node(lantern_vector_doc::NodeId(id)).is_some();
            assert!(node(&app), "the rectangle is there before the click");
            if same_frame {
                frame(&mut app, &ctx, vec![Event::PointerMoved(at), button(at, true), button(at, false), delete(true), delete(false)]);
            } else {
                frame(&mut app, &ctx, vec![Event::PointerMoved(at), button(at, true)]);
                frame(&mut app, &ctx, vec![button(at, false), delete(true), delete(false)]);
            }
            for _ in 0..6 {
                frame(&mut app, &ctx, vec![]);
            }
            assert!(!node(&app), "the clicked rectangle is deleted, one frame {same_frame}");
        }
    }
}
