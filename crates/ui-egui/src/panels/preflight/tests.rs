// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
use super::*;
// PLAN: assumed `crate::tests::panel_harness::Panel` (object-panels-w8, op.A15)
use crate::tests::panel_harness::Panel;
use lantern_vector_engine::Session;

#[test]
fn preflight_report_cache_reuses_row_index_and_rejects_stale_keys() {
    let key = ReportKey { uid: 1, revision: 2, output: 0, board: None, ppi: 300.0_f64.to_bits(), fonts: 3 };
    let report = json!({ "checks": [{"kind": "fonts"}, {"kind": "links"}], "findings": [{"kind": "links"}, {"kind": "fonts"}] });
    let cache = Cache::from_result(key, 0.0, Ok(report));
    let current = cache.for_key(key).unwrap();
    assert!(Arc::ptr_eq(&cache.entries, &current.entries));
    assert_eq!(*current.entries, [Entry_::Heading(0), Entry_::Finding(1), Entry_::Heading(1), Entry_::Finding(0)]);
    assert!(cache.for_key(ReportKey { revision: 3, ..key }).is_none());
    assert!(cache.for_key(ReportKey { uid: 9, ..key }).is_none());
    assert!(cache.for_key(ReportKey { board: Some(0), ..key }).is_none());
    assert!(cache.for_key(ReportKey { fonts: 4, ..key }).is_none());
}

#[test]
fn preflight_jobs_debounce_edits_and_discard_completed_work_from_an_old_revision() {
    let mut app = LanternVectorApp::new(Session::new(), Default::default());
    app.run("file.new", json!({ "width": 500, "height": 400 })).unwrap();
    let jobs = Arc::new(lantern::host::ManualJobs::new());
    crate::tests_background::with_jobs(&mut app, jobs.clone());
    let ctx = app.ui_ctx.clone().unwrap();
    let st = app.session.active().unwrap();
    let key = ReportKey { uid: st.uid, revision: st.revision, output: 0, board: None, ppi: 300.0_f64.to_bits(), fonts: 0 };

    assert!(cached_background(&mut app, &ctx, key, 0.0, false, || json!({})).key.is_none());
    assert!(!jobs.run_next(), "an edit starts the debounce window");
    assert!(cached_background(&mut app, &ctx, key, 0.25, false, || json!({})).key.is_none());
    assert!(jobs.run_next(), "the first report finished on the job service");

    app.session.doc_mut().unwrap().revision += 1;
    let edited = ReportKey { revision: key.revision + 1, ..key };
    assert!(cached_background(&mut app, &ctx, edited, 0.30, false, || json!({})).key.is_none());
    assert!(app.ui.preflight_panel.cache.key.is_none(), "the stale report was discarded");
    assert!(!jobs.run_next(), "the later revision has its own debounce window");
    assert!(cached_background(&mut app, &ctx, edited, 0.50, false, || json!({})).key.is_none());
    assert!(jobs.run_next());
    let fresh = cached_background(&mut app, &ctx, edited, 0.50, false, || json!({}));
    assert_eq!(fresh.key, Some(edited));
    assert_eq!(fresh.report["output"], "pdf");
}

fn app() -> (LanternVectorApp, Value) {
    let mut app = LanternVectorApp::new(Session::new(), Default::default());
    app.run("file.new", json!({ "width": 500, "height": 400 })).unwrap();
    let id = app.run("text.create", json!({ "x": 10, "y": 10, "text": "Ab\nCd\nEf\nGh", "font": "Preflight UI Missing 917", "size": 12, "area": { "width": 100, "height": 20 } })).unwrap()["id"].clone();
    app.run("object.setProps", json!({ "ids": [id], "name": "Delivery headline" })).unwrap();
    (app, id)
}

/// Cancelling a highlighted output must keep the custom threshold and the report made for it.
/// A deliberate choice still takes that output's default threshold.
#[test]
fn cancelling_output_choices_preserves_custom_ppi_and_the_diagnostic_report() {
    use lantern::ui::contract::Role;
    use egui::{Key, Modifiers};

    let mut app = LanternVectorApp::new(Session::new(), Default::default());
    app.run("file.new", json!({"width": 200, "height": 200})).unwrap();
    app.run("shape.rectangle", json!({"x": 10, "y": 10, "width": 40, "height": 40})).unwrap();
    let mut panel = Panel::new(app, show);
    panel.type_into("Minimum PPI:", "240");
    let (doc, undo, key, report) = {
        let app = panel.app();
        let st = app.session.active().unwrap();
        assert_eq!((app.ui.preflight_panel.options.output, app.ui.preflight_panel.options.min_ppi), (0, 240.0));
        assert_eq!(app.ui.preflight_panel.cache.report["minPpi"], 240.0);
        (st.doc.clone(), st.history.undo.len(), app.ui.preflight_panel.cache.key, app.ui.preflight_panel.cache.report.clone())
    };
    let output_name = if panel.shows("Output") { "Output" } else { "Output:" };
    panel.click_role(output_name, Role::COMBO_BOX);
    panel.key(Key::ArrowDown, Modifiers::NONE);
    panel.key(Key::ArrowDown, Modifiers::NONE);
    panel.key(Key::Escape, Modifiers::NONE);
    panel.frame();
    {
        let app = panel.app();
        assert_eq!((app.ui.preflight_panel.options.output, app.ui.preflight_panel.options.min_ppi), (0, 240.0));
        // The font database is process-wide: a scan finishing (or a parallel test) moves its generation, which
        // re-keys the report without the choices having changed. The cancel must keep every other part of the key.
        let kept = |k: Option<ReportKey>| k.map(|k| ReportKey { fonts: 0, ..k });
        assert_eq!(kept(app.ui.preflight_panel.cache.key), kept(key));
        assert_eq!(app.ui.preflight_panel.cache.report, report);
        assert_eq!(*app.session.active().unwrap().doc, *doc);
        assert_eq!(app.session.active().unwrap().history.undo.len(), undo);
    }
    panel.click_role(output_name, Role::COMBO_BOX);
    panel.key(Key::ArrowDown, Modifiers::NONE);
    panel.key(Key::ArrowDown, Modifiers::NONE);
    panel.key(Key::Enter, Modifiers::NONE);
    panel.frame();
    {
        let app = panel.app();
        assert_eq!((app.ui.preflight_panel.options.output, app.ui.preflight_panel.options.min_ppi), (2, 96.0));
        assert_eq!(app.ui.preflight_panel.cache.report["output"], "screen");
        assert_eq!(app.ui.preflight_panel.cache.report["minPpi"], 96.0);
    }
    panel.type_into("Minimum PPI:", "120");
    panel.click_role(output_name, Role::COMBO_BOX);
    panel.key(Key::ArrowUp, Modifiers::NONE);
    panel.key(Key::Escape, Modifiers::NONE);
    panel.frame();
    {
        let app = panel.app();
        assert_eq!((app.ui.preflight_panel.options.output, app.ui.preflight_panel.options.min_ppi), (2, 120.0));
    }
    panel.click_role(output_name, Role::COMBO_BOX);
    panel.key(Key::ArrowUp, Modifiers::NONE);
    panel.key(Key::Enter, Modifiers::NONE);
    panel.frame();
    {
        let app = panel.app();
        assert_eq!((app.ui.preflight_panel.options.output, app.ui.preflight_panel.options.min_ppi), (1, 300.0));
    }
    assert_eq!(panel.app().session.active().unwrap().history.undo.len(), undo);
}

/// The accessible name of the row of the first finding with `code`, as the list words it.
fn row(app: &mut LanternVectorApp, code: &str) -> String {
    let report = app.session.execute("document.preflight", &json!({})).unwrap();
    let finding = report["findings"].as_array().unwrap().iter().find(|f| f["code"] == code).unwrap();
    format!("{}, {}, Warning", finding["name"].as_str().unwrap(), reason(code))
}

/// Whole-app frames in a window wide enough for a canvas that zooms in on the art, where the canvas, once laid out,
/// takes the view request a zoom to the selection made.
fn app_frame(app: &mut LanternVectorApp) {
    let ctx = app.ui_ctx.get_or_insert_with(crate::testing::ui_context).clone();
    for _ in 0..2 {
        let time = ctx.input(|i| i.time) + 0.05;
        let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(2400.0, 1600.0)));
        crate::testing::app_frame(app, &ctx, egui::RawInput { screen_rect, time: Some(time), focused: true, ..Default::default() });
    }
}

fn big_canvas(app: &mut LanternVectorApp) {
    app.view_mut().unwrap().rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
}

#[test]
fn preflight_panel_rechecks_edits_undo_and_document_switches() {
    let (mut app, id) = app();
    let (font, overflow) = (row(&mut app, "missingFont"), row(&mut app, "overflow"));
    let mut panel = Panel::new(app, show);
    panel.frame();
    assert!(panel.shows(&font) && panel.shows(&overflow));
    panel.app().run("text.areaOptions", json!({ "ids": [id], "height": 150 })).unwrap();
    panel.frame();
    assert!(!panel.shows(&overflow), "revision rechecks before the timer");
    panel.app().run("edit.undo", json!({})).unwrap();
    panel.frame();
    assert!(panel.shows(&overflow));
    panel.app().run("file.new", json!({ "width": 500, "height": 400 })).unwrap();
    panel.frame();
    assert!(!panel.shows(&font));
}

#[test]
fn clicking_a_preflight_finding_selects_and_zooms_to_its_artwork() {
    let (mut app, id) = app();
    app.run("select.set", json!({ "ids": [] })).unwrap();
    big_canvas(&mut app);
    let overflow = row(&mut app, "overflow");
    let mut panel = Panel::new(app, show);
    panel.frame();
    panel.click(&overflow);
    app_frame(&mut panel.app());
    let app = panel.app();
    assert_eq!(app.session.active().unwrap().selection.objects, vec![lantern_vector_doc::NodeId(id.as_u64().unwrap())]);
    assert!(app.view().unwrap().fitted);
    assert!(app.view().unwrap().zoom > 1.0);
}

#[test]
fn a_finding_menu_can_be_opened_dismissed_and_run_from_the_keyboard() {
    use egui::{Key, Modifiers};

    let (mut app, id) = app();
    app.run("select.set", json!({ "ids": [] })).unwrap();
    big_canvas(&mut app);
    let overflow = row(&mut app, "overflow");
    let mut panel = Panel::new(app, show);
    panel.focus(&overflow);
    assert!(panel.focused(&overflow));

    panel.key(Key::F10, Modifiers::SHIFT);
    panel.frame();
    panel.frame();
    assert!(panel.focused("Select and Zoom"));
    assert!(panel.app().session.active().unwrap().selection.objects.is_empty());

    panel.key(Key::Escape, Modifiers::NONE);
    panel.frame();
    panel.frame();
    assert!(!panel.shows("Select and Zoom"));
    assert!(panel.focused(&overflow));

    panel.key(Key::F10, Modifiers::SHIFT);
    panel.frame();
    panel.frame();
    panel.key(Key::Enter, Modifiers::NONE);
    app_frame(&mut panel.app());
    let app = panel.app();
    assert_eq!(app.session.active().unwrap().selection.objects, vec![lantern_vector_doc::NodeId(id.as_u64().unwrap())]);
    assert!(app.view().unwrap().fitted);
}

#[test]
fn a_finding_menu_stays_on_its_original_finding_after_recheck() {
    let (mut app, first) = app();
    let second = app.run("text.create", json!({ "x": 120, "y": 10, "text": "Ab\nCd\nEf\nGh", "font": "Preflight UI Missing 917", "size": 12, "area": { "width": 100, "height": 20 } })).unwrap()["id"].clone();
    app.run("object.setProps", json!({ "ids": [second], "name": "Back page" })).unwrap();
    app.run("select.set", json!({ "ids": [] })).unwrap();
    let overflow = |name: &str| format!("{name}, {}, Warning", reason("overflow"));
    let mut panel = Panel::new(app, show);
    panel.secondary_click(&overflow("Back page"));
    panel.frame();
    assert!(panel.shows("Select and Zoom"));

    panel.app().run("text.areaOptions", json!({ "ids": [first], "height": 150 })).unwrap();
    panel.frame();
    assert!(!panel.shows(&overflow("Delivery headline")));
    panel.click_menu_item("Select and Zoom");
    assert_eq!(panel.app().session.active().unwrap().selection.objects, vec![lantern_vector_doc::NodeId(second.as_u64().unwrap())]);
}

#[test]
fn switching_documents_dismisses_the_finding_menu() {
    let (mut app, _) = app();
    let font = row(&mut app, "missingFont");
    let mut panel = Panel::new(app, show);
    panel.secondary_click(&font);
    panel.frame();
    assert!(panel.shows_role("Find Font…", lantern::ui::contract::Role::MENU_ITEM));

    panel.app().run("file.new", json!({ "width": 500, "height": 400 })).unwrap();
    panel.frame();
    assert!(!panel.shows("Select and Zoom"));
    panel.app().run("document.activate", json!({ "index": 0 })).unwrap();
    panel.frame();
    assert!(panel.shows(&font));
    assert!(!panel.shows("Select and Zoom"));
}

#[test]
fn clicking_a_preflight_finding_on_a_locked_artboard_reports_the_problem() {
    let (mut app, id) = app();
    app.run("select.set", json!({ "ids": [] })).unwrap();
    app.run("artboard.setProps", json!({ "index": 0, "locked": true })).unwrap();
    big_canvas(&mut app);
    let before_view = *app.view().unwrap();
    let before_doc = app.session.active().unwrap().doc.clone();
    app.ui.status.clear();
    let overflow = row(&mut app, "overflow");
    let mut panel = Panel::new(app, show);
    panel.frame();
    panel.click(&overflow);
    {
        let app = panel.app();
        assert!(app.ui.status.contains("could not be selected"), "{}", app.ui.status);
        assert!(app.session.active().unwrap().selection.objects.is_empty());
        assert_eq!(app.view().unwrap().zoom, before_view.zoom);
        assert_eq!(*app.session.active().unwrap().doc, *before_doc);
    }
    panel.app().run("artboard.setProps", json!({ "index": 0, "locked": false })).unwrap();
    locate(&mut panel.app(), &json!({ "ids": [id] }));
    app_frame(&mut panel.app());
    let app = panel.app();
    assert!(app.ui.status.is_empty(), "successful navigation clears its previous warning: {}", app.ui.status);
    assert!(app.view().unwrap().fitted);
}

#[test]
fn preflight_navigation_reports_partial_selection_and_zooms_to_selectable_artwork() {
    let (mut app, locked) = app();
    app.run("artboard.new", json!({ "x": 600, "y": 0, "width": 500, "height": 400 })).unwrap();
    let free = app.run("text.create", json!({ "x": 610, "y": 30, "text": "Free", "font": "Preflight UI Missing 917" })).unwrap()["id"].clone();
    app.run("select.set", json!({ "ids": [] })).unwrap();
    app.run("artboard.setProps", json!({ "index": 0, "locked": true })).unwrap();
    app.view_mut().unwrap().rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let report = app.session.execute("document.preflight", &json!({})).unwrap();
    let finding = report["findings"].as_array().unwrap().iter().find(|f| f["code"] == "missingFont").unwrap();
    assert!(finding["ids"].as_array().unwrap().contains(&locked));
    locate(&mut app, finding);
    app_frame(&mut app);
    assert_eq!(app.session.active().unwrap().selection.objects, vec![lantern_vector_doc::NodeId(free.as_u64().unwrap())]);
    assert!(app.view().unwrap().fitted);
    assert!(app.view().unwrap().zoom > 1.0);
    assert!(app.ui.status.contains("could not be selected"), "{}", app.ui.status);
}

#[test]
fn preflight_panel_does_not_present_stale_results_during_a_drag() {
    let (mut app, _) = app();
    let overflow = row(&mut app, "overflow");
    let mut panel = Panel::new(app, show);
    panel.frame();
    assert!(panel.shows(&overflow));
    panel.app().session.begin_interaction("Preflight test").unwrap();
    panel.frame();
    assert!(panel.shows("Preflight updates when the edit finishes."));
    assert!(!panel.shows(&overflow));
    panel.app().session.cancel_interaction().unwrap();
    panel.frame();
    assert!(panel.shows(&overflow));
}

#[test]
fn preflight_panel_rechecks_missing_files_on_its_timer_and_on_request() {
    let dir = lantern_vector_testkit::temp_dir("ui-preflight-timer");
    let path = dir.join("picture.png");
    let image = lantern_image_codecs::Image::from_raw(2, 2, lantern_image_codecs::ChannelLayout::Rgba, lantern_image_codecs::SampleType::U8, vec![255; 16])
        .unwrap();
    let bytes = lantern_image_codecs::encode(&image, lantern_image_codecs::Format::Png, &Default::default()).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let mut app = LanternVectorApp::new(Session::new(), Default::default());
    app.run("file.new", json!({ "width": 500, "height": 400 })).unwrap();
    app.run("file.place", json!({ "path": path.to_string_lossy(), "at": [100, 100] })).unwrap();
    let mut panel = Panel::new(app, show);
    panel.frame();
    let rev = panel.app().session.active().unwrap().revision;
    std::fs::remove_file(&path).unwrap();
    let missing = row(&mut panel.app(), "missingLink");
    panel.advance(0.1);
    panel.frame();
    assert!(!panel.shows(&missing));
    // PLAN: assumed Panel::advance(&mut self, seconds: f64)
    panel.advance(2.0);
    panel.frame();
    assert!(panel.shows(&missing));
    assert_eq!(rev, panel.app().session.active().unwrap().revision);
    panel.secondary_click(&missing);
    panel.frame();
    assert!(panel.shows_role("Relink…", lantern::ui::contract::Role::MENU_ITEM));
    std::fs::write(&path, &bytes).unwrap();
    panel.advance(2.0);
    panel.frame();
    assert!(!panel.shows("Select and Zoom"), "the timer dismissed the menu for a resolved finding");
    assert!(!panel.shows(&missing));
    std::fs::remove_file(&path).unwrap();
    panel.click("Recheck");
    assert!(panel.shows(&missing), "Recheck notices a newly missing file before the timer");
}

/// The Screen output never shows the blend mode's translation of the plain "Screen" row: it shows
/// its own `preflight-output` row, or English without one.
#[test]
fn screen_output_does_not_borrow_the_blend_mode_translation() {
    use crate::i18n::{Lang, LangExt as _, tr, tr_ctx_row};
    let de = Lang::from_code("de").unwrap();
    assert_ne!(tr(de, "Screen"), "Screen", "the test language translates the plain row");
    for lang in Lang::all() {
        let shown = output_names(lang)[2];
        assert_eq!(shown, tr_ctx_row(lang, "preflight-output", "Screen").unwrap_or("Screen"), "{lang:?}");
    }
    assert_ne!(output_names(de)[2], tr(de, "Screen"));
}
