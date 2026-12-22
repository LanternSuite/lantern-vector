// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! What waits on a file dialog. The host's file service shows the picker and queues requests in
//! order; an ask files the continuation that handles the answer, and [`poll`] runs it once the
//! answer arrives, on the document it was asked for and under the access it was asked with.
// PLAN: this crate needs `lantern-host` and `lantern-dialogs` in its Cargo.toml (hub-w1 owns the manifest).

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

#[cfg(not(target_arch = "wasm32"))]
use lantern::dialogs::ui::UnavailableWords;
use lantern::host::{FileFilter, Files, Host, PickId, PickKind, PickRequest, Picked};
use lantern::ui::dialog::{DialogId, DialogResult, PromptChoice, StandardPrompt};
// PLAN: assumed re-export paths for `HostedParamDialog`, `PathRequest` and `Env`.
use lantern::ui::patterns::form_dialogs::HostedParamDialog;
#[cfg(not(target_arch = "wasm32"))]
use lantern::ui::runtime::env::Env;
use lantern::ui::runtime::requests::PathRequest;
use serde_json::{Map, Value, json};
use lantern_vector_engine::file_access::ScopeHandle;

use crate::LanternVectorApp;
use crate::dialogs::confirm::{ReplaceFiles, ReplaceFilesPrompt};

type Then = Box<dyn FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String>>;
/// Whether the part of the app that requested a pick is still waiting for it.
type PickGuard = Box<dyn FnOnce(&LanternVectorApp) -> bool>;
/// What proceeding past a replace question runs.
type Proceed = Box<dyn FnOnce(&mut LanternVectorApp) -> Result<Value, String>>;

/// Whose answer a continuation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The active document when asked, made active before the continuation runs. Closing or
    /// reverting it retires the request.
    Document,
    /// Acts on no document (an app preference, a library, a shortcut set): it goes on whatever is open.
    Free,
}

/// A pick asked for and not yet answered.
struct Waiting {
    ticket: PickId,
    /// The file service is writing bytes that the caller already prepared.
    saving: bool,
    /// The active drawing's UID and Revert counter when asked, if the request is document-owned.
    doc: Option<(u64, u64)>,
    /// The automation roots in force when asked: the continuation runs under them, not under the
    /// desktop's access of the frame the answer comes in.
    scope: ScopeHandle,
    /// Automation asked ([`LanternVectorApp::automation_asked`]): the continuation runs as its.
    automated: bool,
    current: Option<PickGuard>,
    /// The caller takes the picked file's bytes, at most this many ([`ask_to_read`]).
    read: Option<usize>,
    then: Then,
}

/// A picked file being read off the UI thread for the ask `waiting`.
struct Reading {
    waiting: Waiting,
    /// Its path, handed on as the name of its contents.
    path: String,
    done: Receiver<Result<Vec<u8>, String>>,
}

/// A replace question on the dialog host, and what proceeding runs.
struct Replacing {
    dialog: DialogId,
    /// The automation roots in force when asked, as [`Waiting::scope`].
    scope: ScopeHandle,
    /// Automation asked, as [`Waiting::automated`].
    automated: bool,
    then: Proceed,
}

/// The app's pending file asks ([`LanternVectorApp`]'s `file_asks`).
#[derive(Default)]
pub(crate) struct FileAsks {
    waiting: Vec<Waiting>,
    reading: Vec<Reading>,
    replacing: Vec<Replacing>,
    /// Numbers the replace questions so each is its own dialog.
    next_question: u64,
    automated: bool,
}

impl FileAsks {
    /// What runs now handles the answer of a file dialog automation opened ([`as_automated`]).
    pub(crate) fn automated(&self) -> bool {
        self.automated
    }

    /// A file dialog or a replace question is waiting to answer.
    pub(crate) fn asking(&self) -> bool {
        !self.waiting.is_empty() || !self.replacing.is_empty()
    }

    /// Whether the newest open replace question goes on confined to automation roots, and whether
    /// as automation.
    #[cfg(test)]
    pub(crate) fn replace_access(&self) -> Option<(bool, bool)> {
        let r = self.replacing.last()?;
        Some((r.scope.clone().run(lantern_vector_engine::file_access::current).is_some(), r.automated))
    }
}

// PLAN: callers use the function form of `BUSY` and `CLOSED`; `tl!` is a runtime lookup, so they are not consts.
/// What the status bar says when a file dialog is open and the app must not go on.
pub(crate) fn busy() -> &'static str {
    tl!("A file dialog is open: choose there first")
}

/// What the status bar says when the document a file dialog was asked for closed before it answered.
pub(crate) fn closed() -> &'static str {
    tl!("The document was closed while its file dialog was open")
}

/// Run `f` as the continuation of a dialog automation opened (`automated`), or as a person's.
pub(crate) fn as_automated<R>(app: &mut LanternVectorApp, automated: bool, f: impl FnOnce(&mut LanternVectorApp) -> R) -> R {
    let before = std::mem::replace(&mut app.file_asks.automated, automated);
    let r = f(app);
    app.file_asks.automated = before;
    r
}

/// Whether a dialog for `kind` can open: every kind on the desktop, only the opening ones on the web,
/// and none when the file service ([`LanternVectorApp::files_host`]) has no picker (every pick answers Cancelled).
pub(crate) fn can(app: &LanternVectorApp, kind: PickKind) -> bool {
    let host = app.files_host();
    let files = host.files();
    (files.can_pick() || files.browser_saves()) && (matches!(kind, PickKind::Open | PickKind::OpenMany) || !crate::io::is_web(app))
}

/// Show `request` and run `then` with the answer. Returns `{pending: "fileDialog"}`, or `Null` when
/// no file service is there to ask.
pub(crate) fn ask(
    app: &mut LanternVectorApp,
    request: PickRequest,
    owner: Owner,
    then: impl FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String> + 'static,
) -> Value {
    start(app, owner, |files| files.pick(request), false, None, then)
}

/// Like [`ask`], but drops a reply if its requester is gone, before choosing a document or reporting a picker error.
pub(crate) fn ask_while(
    app: &mut LanternVectorApp,
    request: PickRequest,
    owner: Owner,
    current: impl FnOnce(&LanternVectorApp) -> bool + 'static,
    then: impl FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String> + 'static,
) -> Value {
    start(app, owner, |files| files.pick(request), false, Some(Box::new(current)), then)
}

/// Like [`ask`] for a caller that takes the file's bytes, at most `limit` of them: where the app has threads, a picked path
/// is read off the UI thread first and `then` gets its contents under the path as the name ([`Picked::Contents`]), as a
/// browser answers. Elsewhere `then` gets the path and reads it. A longer file comes cut at `limit`, so pass one byte
/// past the caller's own limit.
pub(crate) fn ask_to_read(
    app: &mut LanternVectorApp,
    request: PickRequest,
    owner: Owner,
    limit: usize,
    then: impl FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String> + 'static,
) -> Value {
    ask_to_read_while(app, request, owner, limit, |_| true, then)
}

/// [`ask_to_read`] with the check of [`ask_while`], made once the file has been read.
pub(crate) fn ask_to_read_while(
    app: &mut LanternVectorApp,
    request: PickRequest,
    owner: Owner,
    limit: usize,
    current: impl FnOnce(&LanternVectorApp) -> bool + 'static,
    then: impl FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String> + 'static,
) -> Value {
    let filed = app.file_asks.waiting.len();
    let answer = ask_while(app, request, owner, current, then);
    if let Some(w) = app.file_asks.waiting.get_mut(filed) {
        w.read = Some(limit);
    }
    answer
}

/// Starts reading the file `picked` names off the UI thread when the ask `w` takes its bytes and the app can; gives both
/// back when `then` gets the answer as it is.
fn read_first(app: &mut LanternVectorApp, w: Waiting, picked: Picked) -> Option<(Waiting, Picked)> {
    let path = match &picked {
        Picked::Paths(paths) => paths.first().map(|path| path.to_string_lossy().into_owned()),
        _ => None,
    };
    // A `.kys` shortcut set is read by its own reader, from its path.
    let path = path.filter(|path| !crate::dialogs::shortcut_import::is_kys(path));
    let reader = app.services.read_shared.clone().filter(|_| crate::opening::available());
    let (Some(limit), Some(path), Some(read)) = (w.read, path, reader) else { return Some((w, picked)) };
    let (tx, done) = channel();
    let (name, scope, ctx) = (path.clone(), w.scope.clone(), app.ui_ctx.clone());
    app.jobs().spawn(
        "lantern-vector-picked-file",
        Box::new(move || {
            let bytes = scope.run(|| lantern_vector_engine::guard::catch_panic(|| read_at_most(&name, limit, &read)));
            // The app may have quit meanwhile: nothing to hand it to.
            let _ = tx.send(bytes.unwrap_or_else(|e| Err(format!("internal error: {e} (please report this bug)"))));
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        }),
    );
    app.file_asks.reading.push(Reading { waiting: w, path, done });
    None
}

/// The file at `path`, cut at `limit` bytes: one within the limit through the host's reader, a longer one only its start.
pub(crate) fn read_at_most(path: &str, limit: usize, read: &crate::services::SharedReadFn) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    lantern_vector_engine::file_access::check_read(path)?;
    if std::fs::metadata(path).is_ok_and(|m| m.len() > limit as u64) {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(limit as u64).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        return Ok(bytes);
    }
    read(path).map(|mut bytes| {
        bytes.truncate(limit);
        bytes
    })
}

/// Save `bytes` as the file service saves them (`Files::save`: the desktop asks where with `request` and
/// writes the file, the browser opens its save picker or downloads them) and run `then` with the answer.
/// Returns as [`ask`] does.
pub(crate) fn save(
    app: &mut LanternVectorApp,
    request: PickRequest,
    bytes: Vec<u8>,
    owner: Owner,
    then: impl FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String> + 'static,
) -> Value {
    start(app, owner, |files| files.save(request, bytes), true, None, then)
}

/// Asks the file service with `ask` and files `then` for its answer.
fn start(
    app: &mut LanternVectorApp,
    owner: Owner,
    ask: impl FnOnce(&dyn Files) -> PickId,
    saving: bool,
    current: Option<PickGuard>,
    then: impl FnOnce(&mut LanternVectorApp, Picked) -> Result<Value, String> + 'static,
) -> Value {
    let Some(host) = app.ui_ctx.as_ref().and_then(Host::try_of_ctx) else { return Value::Null };
    let ticket = ask(host.files());
    let doc = match owner {
        Owner::Document => app.session.active().map(|d| (d.uid, d.reverts)),
        Owner::Free => None,
    };
    let (scope, automated) = (ScopeHandle::capture(), app.automation_asked());
    app.file_asks.waiting.push(Waiting { ticket, saving, doc, scope, automated, current, read: None, then: Box::new(then) });
    json!({ "pending": "fileDialog" })
}

/// Ask whether to replace the file `path`, which the save dialog did not ask about (it answered
/// `answered`); `then` runs when the user proceeds. Returns `{pending: "replaceFile"}`.
pub(crate) fn ask_replace(
    app: &mut LanternVectorApp,
    path: &str,
    answered: &str,
    then: impl FnOnce(&mut LanternVectorApp) -> Result<Value, String> + 'static,
) -> Value {
    let Some(dialogs) = app.dialogs() else { return Value::Null };
    let name = |p: &str| std::path::Path::new(p).file_name().map_or_else(|| p.to_string(), |n| n.to_string_lossy().into_owned());
    app.file_asks.next_question += 1;
    let prompt = StandardPrompt::replace_file(name(path), Some(name(answered))).instance(("lantern_vector.replaceFile", app.file_asks.next_question));
    let dialog = dialogs.with(|host| host.open(prompt));
    let (scope, automated) = (ScopeHandle::capture(), app.automation_asked());
    app.file_asks.replacing.push(Replacing { dialog, scope, automated, then: Box::new(then) });
    json!({ "pending": "replaceFile" })
}

/// A parameter dialog's Browse button: show `pick` for `request` and give the dialog the path with
/// `then` ([`answer_path`] for a plain answer). A cancelled or unavailable dialog ends the request;
/// nothing happens once the dialog has closed.
pub(crate) fn browse(
    app: &mut LanternVectorApp,
    dialog: DialogId,
    request: PathRequest,
    pick: PickRequest,
    then: impl FnOnce(&mut LanternVectorApp, DialogId, String, PathBuf) + 'static,
) -> Value {
    let key = request.key;
    ask(app, pick, Owner::Free, move |app, picked| {
        let Some(dialogs) = app.dialogs() else { return Ok(Value::Null) };
        if dialogs.with(|host| host.get_by_id::<HostedParamDialog>(dialog).is_none()) {
            return Ok(Value::Null);
        }
        let path = match &picked {
            Picked::Paths(_) | Picked::Saved { .. } => picked.first_path(),
            _ => None,
        };
        match path {
            Some(path) => then(app, dialog, key, path),
            None => dialogs.with(|host| {
                if let Some(d) = host.get_mut_by_id::<HostedParamDialog>(dialog) {
                    d.cancel_requests();
                }
            }),
        }
        Ok(Value::Null)
    })
}

/// Give the open dialog `dialog` the path picked for its row `key`.
pub(crate) fn answer_path(app: &mut LanternVectorApp, dialog: DialogId, key: String, path: PathBuf) {
    let Some(dialogs) = app.dialogs() else { return };
    dialogs.with(|host| {
        if let Some(d) = host.get_mut_by_id::<HostedParamDialog>(dialog) {
            d.answer_path(key, path);
        }
    });
}

/// The file types of `list`, `(label, extensions)` as the engine lists them, as a picker offers them,
/// named in the interface language.
pub(crate) fn filters(list: &[(&str, &[&str])]) -> Vec<FileFilter> {
    filters_in(crate::i18n::current(), list)
}

/// [`filters`] with the names in `lang`: a label's `file-filter` row, else its plain row, else the
/// English label.
pub(crate) fn filters_in(lang: crate::i18n::Lang, list: &[(&str, &[&str])]) -> Vec<FileFilter> {
    list.iter().map(|&(name, extensions)| FileFilter::new(filter_name(lang, name), extensions)).collect()
}

/// The name a picker shows for the file type labeled `name` in `lang`.
pub(crate) fn filter_name(lang: crate::i18n::Lang, name: &str) -> &str {
    crate::i18n::tr_ctx(lang, "file-filter", name)
}

/// The first file of an Open answer as the params of an open command: `path`, or the bytes with the
/// `name` the browser gave. `None` for any other answer.
pub(crate) fn open_params(picked: &Picked) -> Option<Map<String, Value>> {
    let mut params = Map::new();
    match picked {
        Picked::Paths(paths) => {
            params.insert("path".into(), json!(paths.first()?.to_string_lossy()));
        }
        Picked::Contents(files) => {
            let (name, bytes) = files.first()?;
            params.insert("name".into(), json!(name));
            params.insert("dataBase64".into(), json!(lantern_vector_svg::base64_encode(bytes)));
        }
        _ => return None,
    }
    Some(params)
}

/// Make the original drawing active before running a continuation. The status bar explains why
/// a closed drawing or a different loaded generation cannot receive the result.
fn on_document(app: &mut LanternVectorApp, uid: u64, generation: Option<u64>) -> bool {
    back_to(app, uid, generation, closed(), tl!("The drawing was reverted while its file dialog was open"))
}

/// Makes drawing `uid` active again, at its revert count `generation` when one is given. When the
/// drawing is closed, or was reverted since, the status bar shows `closed` or `reverted` and the
/// answer is false.
pub(crate) fn back_to(app: &mut LanternVectorApp, uid: u64, generation: Option<u64>, closed: &str, reverted: &str) -> bool {
    let Some((i, state)) = app.session.documents().iter().enumerate().find(|(_, d)| d.uid == uid) else {
        app.status(closed);
        return false;
    };
    if generation.is_some_and(|reverts| state.reverts != reverts) {
        app.status(reverted);
        return false;
    }
    if app.session.active_index() != Some(i)
        && let Err(e) = app.run("document.activate", json!({ "index": i }))
    {
        app.status(e);
        return false;
    }
    true
}

/// An `Err` other than "cancelled" from a continuation goes to the status line.
fn report(app: &mut LanternVectorApp, result: Result<Value, String>) {
    if let Err(e) = result
        && e != "cancelled"
    {
        app.status(e);
    }
}

/// Once per frame, before the save flow's pump: run the continuations of the answered picks.
pub(crate) fn poll(app: &mut LanternVectorApp) {
    app.file_asks.automated = false;
    let Some(ctx) = app.ui_ctx.clone() else { return };
    let Some(host) = Host::try_of_ctx(&ctx) else { return };
    let mut answered = Vec::new();
    // Taken first: a continuation may ask again.
    for w in std::mem::take(&mut app.file_asks.waiting) {
        match host.files().take_answer(w.ticket) {
            Some(picked) => answered.extend(read_first(app, w, picked)),
            None => app.file_asks.waiting.push(w),
        }
    }
    for r in std::mem::take(&mut app.file_asks.reading) {
        match r.done.try_recv() {
            Ok(Ok(bytes)) => answered.push((r.waiting, Picked::Contents(vec![(r.path, bytes)]))),
            Ok(Err(e)) => report(app, Err(e)),
            Err(TryRecvError::Empty) => app.file_asks.reading.push(r),
            Err(TryRecvError::Disconnected) => report(app, Err("the file stopped being read (please report this bug)".into())),
        }
    }
    for (w, picked) in answered {
        if w.current.is_some_and(|current| !current(app)) {
            continue;
        }
        match &picked {
            Picked::Cancelled => continue,
            Picked::Failed(error) if w.saving => {
                // The file service already had the bytes. It can report a failure without a drawing.
                report(app, Err(error.clone()));
                continue;
            }
            Picked::Unavailable(why) => {
                // The desktop says what gives it a file dialog; the browser has none for this kind of pick.
                #[cfg(not(target_arch = "wasm32"))]
                app.status(Env::of_root(&ctx).words::<UnavailableWords>().sentence(why));
                #[cfg(target_arch = "wasm32")]
                app.status(why.clone());
                continue;
            }
            _ => {}
        }
        if w.doc.is_some_and(|(uid, reverts)| !on_document(app, uid, Some(reverts))) {
            continue;
        }
        let Waiting { scope, automated, then, .. } = w;
        let result = scope.run(|| as_automated(app, automated, |app| then(app, picked)));
        report(app, result);
    }
}

/// Once per frame on the dialog host: run what the answered replace questions allow, and the
/// replace-files question's command.
pub(crate) fn pump(app: &mut LanternVectorApp, _ctx: &egui::Context) {
    let Some(dialogs) = app.dialogs() else { return };
    let mut proceed = Vec::new();
    let mut open = Vec::new();
    let previous = std::mem::take(&mut app.file_asks.replacing);
    let files = dialogs.with(|host| {
        for r in previous {
            match host.take_by_id::<StandardPrompt>(r.dialog) {
                Some(DialogResult::Ok(answer)) if answer.choice == PromptChoice::Proceed => proceed.push(r),
                Some(_) => {}
                None if host.get_by_id::<StandardPrompt>(r.dialog).is_some() => open.push(r),
                // Neither open nor holding a result: closed from outside.
                None => {}
            }
        }
        host.take::<ReplaceFilesPrompt>()
    });
    app.file_asks.replacing.extend(open);
    for Replacing { scope, automated, then, .. } in proceed {
        let result = scope.run(|| as_automated(app, automated, then));
        report(app, result);
    }
    if let Some(DialogResult::Ok(mut answer)) = files
        && answer.choice == PromptChoice::Proceed
        && let Some(r) = answer.take_tag::<ReplaceFiles>()
        && on_document(app, r.doc, None)
    {
        let all: Vec<String> = r.files.iter().chain(&r.allowed).cloned().collect();
        crate::io::save::allow_replacing(app, &all);
        let ReplaceFiles { scope, automated, command, params, .. } = r;
        let result = scope.run(|| as_automated(app, automated, |app| app.run(&command, params)));
        report(app, result);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use lantern_vector_engine::Session;

    #[test]
    fn no_dialog_can_open_where_the_file_service_has_no_picker() {
        const KINDS: [PickKind; 4] = [PickKind::Open, PickKind::OpenMany, PickKind::Save, PickKind::Folder];
        let can_each = |app: &LanternVectorApp| KINDS.map(|kind| can(app, kind));
        let mut app = LanternVectorApp::new(Session::new(), Default::default());
        assert!(!app.host.files().can_pick() && !app.host.files().browser_saves(), "the default service has no picker");
        assert_eq!(can_each(&app), [false; 4], "every pick would answer Cancelled");
        crate::tests::picks::scripted(&mut app);
        assert_eq!(can_each(&app), [true; 4], "a desktop picker opens every kind");
        let mut web = LanternVectorApp::new(Session::new(), Default::default());
        web.services.download = Some(Box::new(|_, _| Ok(())));
        crate::tests::picks::scripted_browser(&mut web);
        assert_eq!(can_each(&web), [true, true, false, false], "a browser picker only opens files");
    }

    #[test]
    fn the_web_shells_browser_picker_in_the_window_opens_files() {
        let mut web = LanternVectorApp::new(Session::new(), Default::default());
        web.services.download = Some(Box::new(|_, _| Ok(())));
        crate::tests::picks::scripted_web(&mut web);
        assert!(!web.host.files().can_pick() && !web.host.files().browser_saves(), "the app's own host keeps the default service");
        assert_eq!([can(&web, PickKind::Open), can(&web, PickKind::OpenMany)], [true; 2], "the window's browser picker opens files");
        assert_eq!([can(&web, PickKind::Save), can(&web, PickKind::Folder)], [false; 2], "the web opens no save or folder dialog");
    }

    #[test]
    fn the_desktop_picker_opens_every_kind_before_and_after_the_window_installs_it() {
        const KINDS: [PickKind; 4] = [PickKind::Open, PickKind::OpenMany, PickKind::Save, PickKind::Folder];
        let mut app = LanternVectorApp::new(Session::new(), Default::default());
        let files: Arc<dyn Files> = Arc::new(lantern::host::ScriptedFiles::held());
        app.host = Arc::new(app.host.with_files(files));
        let ctx = crate::testing::ui_context();
        app.ui_ctx = Some(ctx.clone());
        assert!(Host::try_of_ctx(&ctx).is_none(), "the window has no host yet");
        assert_eq!(KINDS.map(|kind| can(&app, kind)), [true; 4], "the app's own host answers until the window has one");
        Host::clone(&app.host).install(&ctx);
        assert_eq!(KINDS.map(|kind| can(&app, kind)), [true; 4], "the window's host is the app's own on the desktop");
    }

    #[test]
    fn an_svg_picker_returns_to_its_opening_tab_only_if_that_drawing_was_not_reverted() {
        const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg"><filter id="Shadow"><feOffset dx="2"/></filter></svg>"#;
        for revert in [true, false] {
            let mut app = crate::testing::windowed(LanternVectorApp::new(Session::new(), Default::default()));
            let picker = crate::tests::picks::scripted(&mut app);
            app.services.read = Some(Box::new(|path| std::fs::read(path).map_err(|e| e.to_string())));
            app.services.write = Some(Box::new(|path, bytes| std::fs::write(path, bytes).map_err(|e| e.to_string())));
            let dir = lantern_vector_testkit::TempDir::new("svg-picker-original-drawing");
            app.run("file.new", json!({"width": 100, "height": 100})).unwrap();
            app.run("file.saveAs", json!({"path": dir.join("filters.vectorcraft")})).unwrap();
            app.run("shape.rectangle", json!({"x": 10, "y": 10, "width": 20, "height": 20})).unwrap();
            let original = app.session.active().unwrap();
            let version = (original.uid, original.reverts);
            let pending = app.run("ui.importSvgFilter", json!({})).unwrap();
            assert_eq!(pending["pending"], json!("fileDialog"));
            if revert {
                app.run("file.revert", json!({"confirmed": true})).unwrap();
                let doc = app.session.active().unwrap();
                assert_eq!(doc.uid, version.0);
                assert_ne!(doc.reverts, version.1);
            }
            app.run("file.new", json!({"width": 100, "height": 100})).unwrap();
            picker.answer_contents(&[("shadow.svg", SVG)]);
            poll(&mut app);
            let docs = app.session.documents();
            assert!(docs[1].doc.svg_filters.is_empty());
            if revert {
                assert!(docs[0].doc.svg_filters.is_empty());
                assert_eq!(app.session.active_index(), Some(1));
            } else {
                assert_eq!(docs[0].doc.svg_filters[0].name, "Shadow");
                assert_eq!(app.session.active_index(), Some(0));
            }
        }
    }
    /// A picked file is read on a job of its own: handling the answer calls no reader of the UI thread, and the caller
    /// gets the bytes, a longer file cut at its limit, once they are there.
    #[test]
    fn a_picked_file_is_read_off_the_ui_thread() {
        use std::sync::Mutex;
        let mut app = crate::testing::windowed(LanternVectorApp::new(Session::new(), Default::default()));
        let picker = crate::tests::picks::scripted(&mut app);
        let blocked = Arc::new(Mutex::new(0));
        let (whole, head) = (blocked.clone(), blocked.clone());
        app.services.read = Some(Box::new(move |_| {
            *whole.lock().unwrap() += 1;
            Err("read on the UI thread".into())
        }));
        app.services.read_head = Some(Box::new(move |_, _| {
            *head.lock().unwrap() += 1;
            Err("read on the UI thread".into())
        }));
        let here = std::thread::current().id();
        let readers = Arc::new(Mutex::new(Vec::new()));
        let seen = readers.clone();
        app.services.read_shared = Some(Arc::new(move |path| {
            seen.lock().unwrap().push(std::thread::current().id());
            std::fs::read(path).map_err(|e| e.to_string())
        }));
        let dir = lantern_vector_testkit::TempDir::new("picked-file-read");
        let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (short, long) = (file("short.txt"), file("long.txt"));
        std::fs::write(&short, b"abc").unwrap();
        std::fs::write(&long, b"abcdefgh").unwrap();
        crate::opening::tests::with_threads(|| {
            for (path, wanted) in [(&short, &b"abc"[..]), (&long, &b"abcde"[..])] {
                let got = Arc::new(Mutex::new(None));
                let answer = got.clone();
                ask_to_read(&mut app, PickRequest::open("test"), Owner::Free, 5, move |_, picked| {
                    *answer.lock().unwrap() = Some(picked);
                    Ok(Value::Null)
                });
                picker.answer(&[path.as_str()]);
                poll(&mut app);
                for _ in 0..500 {
                    if got.lock().unwrap().is_some() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    poll(&mut app);
                }
                let name = path.clone();
                assert_eq!(got.lock().unwrap().take(), Some(Picked::Contents(vec![(name, wanted.to_vec())])));
            }
        });
        assert_eq!(*blocked.lock().unwrap(), 0, "the answer's handler read a file");
        assert!(!readers.lock().unwrap().contains(&here), "the reader ran on the UI thread");
    }
}
