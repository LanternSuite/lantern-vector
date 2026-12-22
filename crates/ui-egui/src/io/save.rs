// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

// The save panel's flow is the desktop's (lantern-dialogs is native only); the web downloads.
#[cfg(not(target_arch = "wasm32"))]
use lantern::dialogs::save::{SAVE_IN_PROGRESS, SaveDocument, SaveFlow, SaveStep, SaveTarget, is_mail_temp_copy};
#[cfg(not(target_arch = "wasm32"))]
use lantern::host::Files;
use lantern::host::{FileFilter, PickRequest, Picked, Wake};
use lantern::platform::watch::FileWatch;
use lantern::ui::dialog::DialogId;
#[cfg(not(target_arch = "wasm32"))]
use lantern::ui::dialog::{DialogResult, PromptChoice, StandardPrompt};
use lantern_vector_engine::file_access::ScopeHandle;

use super::export::file_url;
use super::open::note_recent;
use super::{
    EngineError, Format, LanternVectorApp, Progress, SAVE_FORMATS, SaveMode, SavePlan, SavedView, Services, TEMPLATE_FORMATS, Value, Writer,
    background, dialogs, fileio, json, progress, svg_options,
};
use crate::file_asks::{self, Owner};

/// What runs once a save is written, failed or cancelled.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) type Done = Box<dyn FnOnce(&mut LanternVectorApp, Result<Value, String>)>;

#[cfg(not(target_arch = "wasm32"))]
type QueuedSave = Box<dyn FnOnce(&mut LanternVectorApp)>;

/// Where the control request that asked for a queued save gets the save's final result, once the app holds the
/// request's reply for it ([`LanternVectorApp::run_control`]); empty for a caller that takes the queued reply.
pub(crate) type Caller = std::rc::Rc<std::cell::RefCell<Option<std::sync::mpsc::Sender<Value>>>>;

/// The `pending` value of a save that waits for the job its document runs.
pub(crate) const QUEUED: &str = "saveInProgress";

/// What [`pump`] needs to go on with a document's save once its flow answers.
#[cfg(not(target_arch = "wasm32"))]
struct SaveDone {
    mode: SaveMode,
    params: Value,
    ask_options: bool,
    /// The name the picker suggested: a typed extension is compared with it.
    suggested: String,
    /// The picker's filters: the index of the picked type names one of them.
    filters: Vec<FileFilter>,
    /// The read-only fallback's Save As: options of the original format carry through it.
    retrying: bool,
    retry: Option<super::read_only_save::Retry>,
    /// The changed-on-disk question, while it is open.
    question: Option<DialogId>,
    /// The file-access scope and automation flag of the request that started the save: the steps
    /// [`pump`] runs once the flow answers run under them, not under the desktop's access of that frame.
    asked: (ScopeHandle, bool),
    then: Option<Done>,
}

/// What the watcher wakes when a comparison answers: the window and the app's own wake.
struct Waker {
    ui: Mutex<Option<egui::Context>>,
    then: Wake,
}

impl Waker {
    fn wake(&self) {
        if let Some(ctx) = self.ui.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            ctx.request_repaint();
        }
        self.then.wake();
    }
}

/// The saves of the app: one [`SaveFlow`] per document, and what the flows need to ask and write.
pub(crate) struct Saves {
    #[cfg(not(target_arch = "wasm32"))]
    flows: HashMap<u64, SaveFlow<u64>>,
    /// The version of each document's file the app last read or wrote, with the digest of its bytes.
    pub(crate) watch: FileWatch<u64>,
    /// What the watcher wakes when a save's comparison answers.
    waker: Arc<Waker>,
    /// The file each save is comparing before it writes or asks, keyed by document.
    #[cfg(not(target_arch = "wasm32"))]
    checks: HashMap<u64, PathBuf>,
    /// The steps the flows gave once a test waited for their comparisons, for the next [`pump`].
    #[cfg(not(target_arch = "wasm32"))]
    ready: HashMap<u64, SaveStep<u64>>,
    /// A comparison's save waited in the last pass for a dialog, a file picker or a gesture in
    /// another document: [`after_ui`] asks for a frame once it no longer has to.
    #[cfg(not(target_arch = "wasm32"))]
    held: bool,
    /// Tests: when set, an answer returned by the next save in place stays in `ready` for the
    /// next pass, so the test sees the save pending even when it already has an answer.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) hold_answers: bool,
    /// The files written beside each document's file, which its next save replaces.
    pub(crate) written_beside: HashMap<u64, Vec<String>>,
    /// The files the OK of the replace question allows the save it runs again to replace.
    pub(crate) replace_files_ok: Vec<String>,
    /// The caller of the last save automation asked for that was queued, until the request's reply is held for it.
    pub(crate) caller: Option<Caller>,
    #[cfg(not(target_arch = "wasm32"))]
    done: HashMap<u64, SaveDone>,
    #[cfg(not(target_arch = "wasm32"))]
    queued: Vec<(u64, QueuedSave)>,
}

impl Saves {
    /// No save in progress; `wake` runs a frame when the watcher has news.
    pub(crate) fn new(wake: Wake) -> Self {
        let waker = Arc::new(Waker { ui: Mutex::new(None), then: wake });
        let watched = Arc::clone(&waker);
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            flows: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            checks: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            ready: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            held: false,
            #[cfg(all(test, not(target_arch = "wasm32")))]
            hold_answers: false,
            watch: FileWatch::new(Wake::new(move || watched.wake())),
            waker,
            written_beside: HashMap::new(),
            replace_files_ok: Vec::new(),
            caller: None,
            #[cfg(not(target_arch = "wasm32"))]
            done: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            queued: Vec::new(),
        }
    }

    /// The app just read document `uid`'s file at `path`: that version is not a change on disk.
    pub(crate) fn known_now(&mut self, uid: u64, path: &Path) {
        self.watch.known_now(uid, path);
    }

    /// Stops tracking document `uid`'s file (the document closed).
    #[cfg(not(target_arch = "wasm32"))]
    fn forget(&mut self, uid: u64) {
        self.watch.forget(&uid);
        self.checks.remove(&uid);
        self.ready.remove(&uid);
    }

    /// Starts document `uid`'s save on its flow; the watcher's comparison wakes `ui` when it
    /// answers on a worker.
    #[cfg(not(target_arch = "wasm32"))]
    fn start(&mut self, files: &dyn Files, document: SaveDocument<u64>, target: SaveTarget, ui: Option<egui::Context>) -> SaveStep<u64> {
        *self.waker.ui.lock().unwrap_or_else(PoisonError::into_inner) = ui;
        let Self { flows, watch, .. } = self;
        flows.entry(document.key).or_default().start(files, watch, document, target)
    }

    /// Frees the document's flow after a write that wrote nothing.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn release(&mut self, uid: u64) {
        if let Some(flow) = self.flows.get_mut(&uid) {
            flow.failed(&uid);
        }
    }
}

/// Whether file comparisons need another frame to collect their answers.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn checks_pending(app: &LanternVectorApp) -> bool {
    // A save waiting for a dialog or a gesture goes on in the frame after the one that ends it ([`after_ui`]).
    app.saves.checks.keys().chain(app.saves.queued.iter().map(|(uid, _)| uid)).any(|uid| !held(app, *uid))
}

/// Whether document `uid`'s save has to wait: the document shows a dialog's preview or a drag not
/// yet committed, which the save would write (typing in progress is saved, as by any Save), or
/// writing it puts its document in front ([`in_document`]), under an open dialog or file picker of
/// another document, a drag or a tool's edit in progress in the active one, or a running script.
#[cfg(not(target_arch = "wasm32"))]
fn held(app: &LanternVectorApp, uid: u64) -> bool {
    if app.session.documents().iter().any(|d| d.uid == uid && d.interaction.as_ref().is_some_and(|it| it.label != "Typing")) {
        return true;
    }
    let active = app.session.active();
    active.map(|d| d.uid) != Some(uid)
        && (app.any_dialog_open()
            || app.file_dialog_open()
            || active.is_some_and(|d| d.interaction.is_some())
            || app.session.tool_editing()
            || app.canvas.grab.is_some()
            || app.session.script_running())
}

/// Runs `f`, which saves document `uid`, with that document in front, and puts the document shown before back without
/// switching the tabs. A question or a dialog `f` leaves open is about document `uid`: its tab is shown then.
fn in_document(
    app: &mut LanternVectorApp,
    uid: u64,
    f: impl FnOnce(&mut LanternVectorApp) -> Result<Value, String>,
) -> Result<Value, String> {
    let position = |app: &LanternVectorApp, uid: u64| app.session.documents().iter().position(|d| d.uid == uid);
    let index = position(app, uid).ok_or(file_asks::closed())?;
    let shown = app.session.active().map(|d| d.uid);
    if shown == Some(uid) {
        return f(app);
    }
    app.session.lend_front(index);
    let r = f(app);
    if let Some(back) = shown.and_then(|shown| position(app, shown)) {
        app.session.lend_front(back);
    }
    let asks = r.as_ref().is_ok_and(|v| v["pending"].as_str().is_some_and(|p| ![QUEUED, "checkingFile"].contains(&p)));
    if asks && let Some(index) = position(app, uid) {
        app.run("document.activate", json!({ "index": index }))?;
    }
    r
}

/// Whether document `uid`'s save waits for the comparison of its file.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn checking(app: &LanternVectorApp, uid: u64) -> bool {
    app.saves.checks.contains_key(&uid) || app.saves.queued.iter().any(|(queued, _)| *queued == uid)
}

/// The web has no file comparisons.
#[cfg(target_arch = "wasm32")]
pub(crate) fn checking(_: &LanternVectorApp, _: u64) -> bool {
    false
}

/// Asks for one frame when a save waited in the last pass and this pass's UI closed what it
/// waited for: the dialog pumps and the canvas run after [`pump`], so nothing else would.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn after_ui(app: &mut LanternVectorApp, ctx: &egui::Context) {
    if app.saves.held && checks_pending(app) {
        app.saves.held = false;
        ctx.request_repaint();
    }
}

/// The web has no saves that wait.
#[cfg(target_arch = "wasm32")]
pub(crate) fn after_ui(_: &mut LanternVectorApp, _: &egui::Context) {}

/// The web has no file comparisons to collect.
#[cfg(target_arch = "wasm32")]
pub(crate) fn checks_pending(_: &LanternVectorApp) -> bool {
    false
}

/// Calls the `then` of the document's save, once.
#[cfg(not(target_arch = "wasm32"))]
fn terminate(app: &mut LanternVectorApp, uid: u64, r: Result<Value, String>) {
    if let Some(then) = app.saves.done.remove(&uid).and_then(|d| d.then) {
        then(app, r);
    }
}

/// A save's end: the flow is free again (and the watcher knows the new version of a file the
/// document took, when the save's file-access `scope` may read it), and the caller that waits for
/// it is told, unless a question or a fallback picker goes on with it.
#[cfg(not(target_arch = "wasm32"))]
fn finish(app: &mut LanternVectorApp, uid: u64, retargets: bool, scope: ScopeHandle, out: &Result<Value, String>) {
    let written = out.as_ref().ok().filter(|v| v.get("cancelled").is_none() && v.get("pending").is_none());
    let flow = app.saves.flows.entry(uid).or_default();
    match written.and_then(|v| v["path"].as_str()) {
        Some(path) if (flow.is_busy() || retargets) && may_read(scope, Path::new(path)) => {
            flow.written(&mut app.saves.watch, uid, Path::new(path));
        }
        // The watcher's digest would read the file outside the save's scope: the flow is freed
        // without one, and the next save in place asks whether to replace the file.
        _ => flow.failed(&uid),
    }
    if !matches!(out, Ok(v) if v.get("pending").is_some()) {
        // A comparison still pending belongs to the save this one ends (a save with an explicit path
        // ran meanwhile): it is dropped and its flow freed, since its answer would ask about the file
        // with no save left to apply the answer.
        app.saves.ready.remove(&uid);
        if app.saves.checks.remove(&uid).is_some()
            && let Some(flow) = app.saves.flows.get_mut(&uid)
        {
            let _ = flow.cancel(app.host.files());
        }
        terminate(app, uid, out.clone());
    }
}

/// Lets the save that runs again replace `files`, which the OK of the replace question allowed.
pub(crate) fn allow_replacing(app: &mut LanternVectorApp, files: &[String]) {
    for f in files {
        if !app.saves.replace_files_ok.contains(f) {
            app.saves.replace_files_ok.push(f.clone());
        }
    }
}

/// Takes what the flows and their questions have answered since the last pass: the comparison of
/// a document's file, the pick, the changed-on-disk question's answer. A save whose document
/// closed is cancelled and forgotten. Closed documents' digest state is dropped on every pass.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn pump(app: &mut LanternVectorApp, _ctx: &egui::Context) {
    for (uid, resume) in std::mem::take(&mut app.saves.queued) {
        if held(app, uid) {
            app.saves.held = true;
            app.saves.queued.push((uid, resume));
        } else {
            resume(app);
        }
    }
    let busy: Vec<u64> = app.saves.flows.iter().filter(|(_, f)| f.is_busy()).map(|(uid, _)| *uid).collect();
    for uid in busy {
        if !app.session.documents().iter().any(|d| d.uid == uid) {
            terminate(app, uid, Err(file_asks::closed().into()));
            app.status(file_asks::closed());
            if let Some(mut flow) = app.saves.flows.remove(&uid) {
                flow.cancel(app.host.files());
            }
            app.saves.forget(uid);
            continue;
        }
        advance(app, uid, true);
    }
}

/// Goes on with document `uid`'s save once its flow has a step: the comparison's answer (an
/// unchanged file is written over, and a changed one is asked about), the pick or the question's
/// answer. With `hold`, a save whose comparison would write while [`held`] waits for a later pass.
#[cfg(not(target_arch = "wasm32"))]
fn advance(app: &mut LanternVectorApp, uid: u64, hold: bool) {
    // Writing activates the save's document: while a dialog or file picker of another document is
    // open, a drag goes on in it, or a script runs, the comparison's answer stays for a later pass.
    if hold && app.saves.checks.contains_key(&uid) && held(app, uid) {
        app.saves.held = true;
        return;
    }
    let (scope, automated) = app.saves.done.get(&uid).map_or_else(|| (ScopeHandle::capture(), app.automation_asked()), |d| d.asked.clone());
    let r = scope.run(|| {
        file_asks::as_automated(app, automated, |app| {
            // The document now uses another file (a Save As finished meanwhile): the comparison is
            // dropped and its save cancelled, without asking about the old file.
            let file = app.session.documents().iter().find(|d| d.uid == uid).and_then(|d| d.path.clone());
            if app.saves.checks.get(&uid).is_some_and(|path| file.as_deref().map(Path::new) != Some(path.as_path())) {
                app.saves.checks.remove(&uid);
                app.saves.ready.remove(&uid);
                let step = app.saves.flows.get_mut(&uid).and_then(|f| f.cancel(app.host.files()));
                return step.map(|step| run_step(app, uid, step));
            }
            let step = next_step(app, uid)?;
            Some(run_step(app, uid, step))
        })
    });
    if let Some(Err(e)) = r
        && e != "cancelled"
    {
        app.status(e);
    }
}

/// Waits for every save's file comparison and goes on with those saves.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn wait_for_checks(app: &mut LanternVectorApp) {
    wait_for_answers(app);
    let ready: Vec<u64> = app.saves.ready.keys().copied().collect();
    for uid in ready {
        if app.session.documents().iter().any(|d| d.uid == uid) {
            advance(app, uid, false);
        }
    }
}

/// Waits for each pending comparison result, leaving it for the next [`pump`].
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn wait_for_answers(app: &mut LanternVectorApp) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + crate::testing::WAIT_TIMEOUT;
    let files = app.host.files();
    let Saves { checks, ready, flows, watch, .. } = &mut app.saves;
    for &uid in checks.keys() {
        // A result staged by hold_answers may have been computed inline without a worker wake.
        let std::collections::hash_map::Entry::Vacant(answer) = ready.entry(uid) else { continue };
        loop {
            if let Some(step) = flows.get_mut(&uid).and_then(|flow| flow.take_pick(files, watch)) {
                answer.insert(step);
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for the file comparison of document {uid}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Waits for the digest of the active document's file, the version it was opened or last saved
/// as: `Some` when one was taken.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn wait_for_contents(app: &mut LanternVectorApp) -> Option<()> {
    let uid = app.session.active()?.uid;
    // The watcher's blocking API has no deadline. Give the worker ownership so a stalled
    // digest can time out without joining the worker or moving the app off the test thread.
    let watch = std::mem::replace(&mut app.saves.watch, FileWatch::new(Wake::none()));
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let recorded = watch.wait_for_digest(&uid);
        let _ = send.send((watch, recorded));
    });
    let (watch, recorded) = receive.recv_timeout(crate::testing::WAIT_TIMEOUT).expect("waiting for the saved file's baseline digest");
    app.saves.watch = watch;
    recorded.then_some(())
}

/// The web has no save flows: nothing answers between passes.
#[cfg(target_arch = "wasm32")]
pub(crate) fn pump(_: &mut LanternVectorApp, _: &egui::Context) {}

#[cfg(not(target_arch = "wasm32"))]
/// The step the document's flow has reached since the last pass: its question's answer, else its
/// pick or its comparison's answer.
fn next_step(app: &mut LanternVectorApp, uid: u64) -> Option<SaveStep<u64>> {
    if let Some(step) = app.saves.ready.remove(&uid) {
        app.saves.checks.remove(&uid);
        return Some(step);
    }
    if let Some(id) = app.saves.done.get(&uid).and_then(|d| d.question) {
        let answer = app.dialogs()?.with(|host| host.take_by_id::<StandardPrompt>(id))?;
        if let Some(done) = app.saves.done.get_mut(&uid) {
            done.question = None;
        }
        let flow = app.saves.flows.get_mut(&uid)?;
        return match answer {
            DialogResult::Ok(a) if a.choice == PromptChoice::Proceed => Some(flow.replace()),
            DialogResult::Ok(a) if a.choice == PromptChoice::Alternate => Some(flow.save_elsewhere(app.host.files())),
            _ => flow.cancel(app.host.files()),
        };
    }
    let Saves { flows, watch, .. } = &mut app.saves;
    let step = flows.get_mut(&uid)?.take_pick(app.host.files(), watch)?;
    if matches!(step, SaveStep::Picking) {
        // The pick named the document's own file: the flow compares it before it writes or asks.
        if let Some(path) = app.session.documents().iter().find(|d| d.uid == uid).and_then(|d| d.path.clone()) {
            app.saves.checks.insert(uid, PathBuf::from(path));
        }
    } else {
        app.saves.checks.remove(&uid);
    }
    Some(step)
}

#[cfg(not(target_arch = "wasm32"))]
/// Runs `step` of the document `uid`'s save; a failure frees the flow and tells the caller.
fn run_step(app: &mut LanternVectorApp, uid: u64, step: SaveStep<u64>) -> Result<Value, String> {
    let r = proceed(app, step);
    settle(app, uid, r)
}

#[cfg(not(target_arch = "wasm32"))]
/// The result `r` of a step of document `uid`'s save; a failure frees the flow and tells the caller.
fn settle(app: &mut LanternVectorApp, uid: u64, r: Result<Value, String>) -> Result<Value, String> {
    if r.is_err() {
        app.saves.release(uid);
        terminate(app, uid, r.clone());
    }
    r
}

#[cfg(not(target_arch = "wasm32"))]
/// The changed-on-disk question about document `key`'s file at `path`.
fn ask_changed_on_disk(app: &mut LanternVectorApp, key: u64, path: &Path) -> Result<Value, String> {
    let name = fileio::file_name(&path.to_string_lossy());
    let prompt = StandardPrompt::changed_on_disk(name).instance(("changed-on-disk", key));
    let id = app.dialogs().ok_or("no window to ask in")?.with(|host| host.open(prompt));
    if let Some(done) = app.saves.done.get_mut(&key) {
        done.question = Some(id);
    }
    Ok(json!({ "pending": "changedOnDisk" }))
}

#[cfg(not(target_arch = "wasm32"))]
fn proceed(app: &mut LanternVectorApp, step: SaveStep<u64>) -> Result<Value, String> {
    match step {
        SaveStep::Picking => Ok(json!({ "pending": "fileDialog" })),
        // The flow has compared the file with the bytes the app last read or wrote (a file whose
        // stamp alone changed, as when a cloud-sync folder puts the same bytes back as a new file,
        // is written over without asking, #10734): its bytes changed.
        SaveStep::AskChangedOnDisk { key, path } => ask_changed_on_disk(app, key, &path),
        SaveStep::Write { key, path, target, file_type } => write_step(app, key, &path.to_string_lossy(), target, file_type),
        SaveStep::Cancelled { key } => {
            terminate(app, key, Err("cancelled".into()));
            Err("cancelled".into())
        }
        SaveStep::Busy => Err(SAVE_IN_PROGRESS.english.into()),
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// The flow's `Write` step for document `uid`: its own file written as it is, or a picked path
/// made into the file the picked type names, asking before it replaces a file the panel did not
/// ask about.
fn write_step(app: &mut LanternVectorApp, uid: u64, path: &str, target: SaveTarget, file_type: Option<usize>) -> Result<Value, String> {
    in_document(app, uid, |app| write_front(app, uid, path, target, file_type))
}

#[cfg(not(target_arch = "wasm32"))]
/// [`write_step`] for document `uid`, which is in front.
fn write_front(app: &mut LanternVectorApp, uid: u64, path: &str, target: SaveTarget, file_type: Option<usize>) -> Result<Value, String> {
    let (mode, params, ask, suggested, retrying, retry, picked_ext) = {
        let done = app.saves.done.get_mut(&uid).ok_or(file_asks::closed())?;
        // `None` without a picked type: the typed or suggested extension decides (macOS has no type menu).
        let picked_ext = file_type.and_then(|i| done.filters.get(i)).and_then(|f| f.extensions.first().cloned());
        (done.mode, done.params.clone(), done.ask_options, done.suggested.clone(), done.retrying, done.retry.take(), picked_ext)
    };
    let own = target == SaveTarget::InPlace && app.session.active().is_some_and(|st| st.path.as_deref() == Some(path));
    if own {
        return plan(app, mode, &params).and_then(|plan| write_plan(app, plan, (save_command(mode), params), retry));
    }
    let first = plan(app, mode, &acknowledged(&params))?;
    let answered = path.to_string();
    let path = with_picked_type(&answered, &suggested, picked_ext.as_deref(), first.format, mode, &|p| file_exists(app, p));
    // The flow ends here: the questions and options dialogs that follow run on the path alone.
    app.saves.release(uid);
    if portal_renamed(&answered, &path) {
        let name = confirm_portal_name(app, &answered, &path);
        let folder = Path::new(&answered).parent().map(Path::to_path_buf);
        return ask_again(app, mode, &params, ask, target, retrying, (name, folder));
    }
    replaces_unasked(app, &answered, &path, move |app, path| finish_picked(app, mode, &params, ask, &path, retrying))
}

#[cfg(not(target_arch = "wasm32"))]
/// The save panel again for the active document's save (`mode`, `params`), in the folder the last
/// answer was in and suggesting `name` in the format its extension names, as a new flow with the
/// same options question (`ask_options`) and `target`. A read-only retry (`retrying`) that changes
/// format drops the options it carries and asks for the new format's, as [`finish_picked`] does.
fn ask_again(
    app: &mut LanternVectorApp,
    mode: SaveMode,
    params: &Value,
    mut ask_options: bool,
    target: SaveTarget,
    retrying: bool,
    (name, directory): (String, Option<PathBuf>),
) -> Result<Value, String> {
    let original = plan(app, mode, &acknowledged(params))?.format.id;
    let mut q = if params.is_object() { params.clone() } else { json!({}) };
    if let Some(f) = fileio::format_for_name(&name) {
        if retrying && f.id != original {
            if let Some(o) = q.as_object_mut() {
                o.remove("options");
            }
            ask_options = true;
        }
        q["format"] = json!(f.id);
    }
    let first = plan(app, mode, &acknowledged(&q))?;
    start_flow(app, &first, Start { mode, params: &q, ask_options, target, retry: None, name, directory, retrying })
}

#[cfg(not(target_arch = "wasm32"))]
/// What [`start_flow`] needs besides the plan.
struct Start<'a> {
    mode: SaveMode,
    params: &'a Value,
    ask_options: bool,
    target: SaveTarget,
    retry: Option<super::read_only_save::Retry>,
    name: String,
    directory: Option<PathBuf>,
    retrying: bool,
}

#[cfg(not(target_arch = "wasm32"))]
/// Whether file-access `scope` may read the file at `path`.
fn may_read(scope: ScopeHandle, path: &Path) -> bool {
    scope.run(|| lantern_vector_engine::file_access::check_read(&path.to_string_lossy()).is_ok())
}

#[cfg(not(target_arch = "wasm32"))]
/// When the save's file-access scope may not read the document's file at `path`, bytes whose length
/// differs from the file's: the flow's changed-on-disk check then asks about a changed file without
/// reading it. `None` when the scope may read it.
fn unreadable_baseline(path: &Path) -> Option<Arc<Vec<u8>>> {
    if may_read(ScopeHandle::capture(), path) {
        return None;
    }
    let has_bytes = lantern::platform::watch::FileStamp::at(path).is_none_or(|stamp| !stamp.is_empty());
    Some(Arc::new(if has_bytes { Vec::new() } else { vec![0] }))
}

#[cfg(not(target_arch = "wasm32"))]
/// Starts the active document's save on its flow: the picker, or the changed-on-disk check of
/// its own file, then the write.
fn start_flow(app: &mut LanternVectorApp, first: &SavePlan, s: Start<'_>) -> Result<Value, String> {
    let st = app.session.active().ok_or("no document")?;
    let uid = st.uid;
    if let Some(job) = last_document_job(app, uid) {
        let Start { mode, params, ask_options, target, retry, name, directory, retrying } = s;
        let params = params.clone();
        return Ok(queue_save(app, uid, job, move |app| {
            let first = plan(app, mode, &acknowledged(&params))?;
            start_flow(app, &first, Start { mode, params: &params, ask_options, target, retry, name, directory, retrying })
        }));
    }
    let template = s.mode == SaveMode::Template;
    let id = first.format.id;
    let document = SaveDocument {
        key: uid,
        name: s.name.clone(),
        path: st.path.clone().map(PathBuf::from),
        extension: first.format.extensions.first().map_or_else(String::new, |e| (*e).to_string()),
        filters: file_asks::filters(&if template { fileio::template_filters(id) } else { fileio::save_filters(id) }),
        purpose: if template { "template" } else { "document" }.into(),
        // A scope that may not read the file gets no comparison of its bytes.
        saved: st.path.as_deref().and_then(|p| unreadable_baseline(Path::new(p))),
        directory: s.directory,
    };
    let filters = document.filters.clone();
    // A save of the document's own file in place compares it first; while it does, the flow's step is Picking.
    let compares = s.target == SaveTarget::InPlace && document.path.as_deref().is_some_and(|p| !is_mail_temp_copy(p));
    let own = document.path.clone();
    let ui = app.ui_ctx.clone();
    let step = app.saves.start(app.host.files(), document, s.target, ui);
    if matches!(step, SaveStep::Busy) {
        return Err(SAVE_IN_PROGRESS.english.into());
    }
    #[cfg(test)]
    let mut step = step;
    #[cfg(test)]
    if compares && std::mem::take(&mut app.saves.hold_answers) && !matches!(step, SaveStep::Picking) {
        app.saves.ready.insert(uid, std::mem::replace(&mut step, SaveStep::Picking));
    }
    let then = app.saves.done.remove(&uid).and_then(|d| d.then);
    let done = SaveDone {
        mode: s.mode,
        params: s.params.clone(),
        ask_options: s.ask_options,
        suggested: s.name,
        filters,
        retrying: s.retrying,
        retry: s.retry,
        question: None,
        asked: (ScopeHandle::capture(), app.automation_asked()),
        then,
    };
    app.saves.done.insert(uid, done);
    if compares
        && matches!(step, SaveStep::Picking)
        && let Some(path) = own
    {
        // [`pump`] goes on once the comparison's thread answers and asks for a frame.
        app.saves.checks.insert(uid, path);
        return Ok(json!({ "pending": "checkingFile" }));
    }
    run_step(app, uid, step)
}

/// The status once a save running in the background was canceled.
pub const SAVE_CANCELED: &str = "Save canceled";

/// File › Cancel Save (the progress window's Cancel): every save running in the background stops
/// before it replaces its file. The file stays as it was, and the document keeps its file, format
/// and modified state → `{cancelled: n}`. A save whose file was already written is reported as saved.
pub fn cancel_saves(app: &mut LanternVectorApp) -> Value {
    let n = app.background.cancel_saves();
    if n > 0 {
        app.status(SAVE_CANCELED);
        app.background.save_cancel_line = Some(app.ui.status_sets);
    }
    json!({ "cancelled": n })
}

/// Does the status bar still show Cancel Save's line, or the line a save it reached set after it?
/// A line set since by another command or another job stays.
fn cancel_line_shown(app: &LanternVectorApp) -> bool {
    app.background.save_cancel_line == Some(app.ui.status_sets)
}

/// The progress window's Continue in Background for saves: they go on, shown in the status bar
/// only → `{hidden: n}`.
pub fn hide_saves(app: &mut LanternVectorApp) -> Value {
    json!({ "hidden": app.background.hide_saves() })
}

/// A save or an export that didn't write `path`: say so in a dialog that names the file and the
/// reason and stays until it is closed, as an editor does (#1685). The status bar's line, which
/// the caller's error becomes, is replaced by the next message, and a document that wasn't saved
/// must not look saved: it stays modified, and what was at `path` is as it was. Not for a request
/// an agent sent and waits on: the error is its reply.
pub(crate) fn report_write_error(app: &mut LanternVectorApp, export: bool, path: &str, e: &str) {
    report_write_error_over(app, None, export, path, e);
}

/// [`report_write_error`] over the open dialog `over` when there is one, at once: the dialog the write was asked from
/// shows again when the message closes.
fn report_write_error_over(app: &mut LanternVectorApp, over: Option<DialogId>, export: bool, path: &str, e: &str) {
    if app.ui.answering_control {
        return;
    }
    let name = fileio::file_name(path);
    let message = if export { tl!("Can't export “{name}”.") } else { tl!("Can't save “{name}”.") };
    let (message, detail) = (crate::i18n::fmt(message, &[("name", &name)]), crate::i18n::message(crate::i18n::current(), e));
    match over {
        Some(parent) => dialogs::confirm::tell_over(app, parent, &message, &detail),
        None => dialogs::confirm::tell(app, &message, &detail),
    }
}

/// [`write_to`], a failure reported ([`report_write_error`]).
pub(crate) fn write_reporting(app: &mut LanternVectorApp, path: &str, bytes: &[u8]) -> Result<(), String> {
    let r = write_to(&mut app.services, path, bytes);
    if let Err(e) = &r {
        report_write_error(app, false, path, e);
    }
    r
}

/// Web: download `bytes` under `path`'s file name; desktop: write them to `path`.
pub(crate) fn write_to(services: &mut Services, path: &str, bytes: &[u8]) -> Result<(), String> {
    if let Some(dl) = services.download.as_mut() {
        return dl(&fileio::file_name(path), bytes);
    }
    services.write.as_mut().ok_or("no file writer")?(path, bytes)
}

/// The web saves by downloading: no save panel, no folders.
pub(crate) fn is_web(app: &LanternVectorApp) -> bool {
    app.services.download.is_some()
}

/// Write `bytes` to `path`, else to a file picked in a save panel that suggests `name` next to the
/// document and shows its file type, [`file_types`] (the web downloads them as `name`); `then`
/// gets where they went. While the panel is open the reply is `{pending: "fileDialog"}`.
pub(crate) fn write_named(
    app: &mut LanternVectorApp,
    path: Option<String>,
    name: &str,
    bytes: Vec<u8>,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    write_named_as(app, path, name, file_types(&fileio::extension(name)), bytes, then)
}

/// [`write_named`] asked from the open dialog `parent`: a failed write is told over it.
pub(crate) fn write_named_over(
    app: &mut LanternVectorApp,
    parent: DialogId,
    path: Option<String>,
    name: &str,
    bytes: Vec<u8>,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    write_named_in(app, Some(parent), path, name, file_types(&fileio::extension(name)), bytes, then)
}

/// [`write_named`] with a save panel that shows `filters`, for a file whose extension names no one
/// type (`.json` holds shortcut sets as well as preferences).
pub(crate) fn write_named_as(
    app: &mut LanternVectorApp,
    path: Option<String>,
    name: &str,
    filters: Vec<FileFilter>,
    bytes: Vec<u8>,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    write_named_in(app, None, path, name, filters, bytes, then)
}

/// [`write_named_as`], a failed write told over the dialog `over` when there is one.
fn write_named_in(
    app: &mut LanternVectorApp,
    over: Option<DialogId>,
    path: Option<String>,
    name: &str,
    filters: Vec<FileFilter>,
    bytes: Vec<u8>,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    let ext = fileio::extension(name);
    let (_, folder) = suggested(app, "");
    ask_path(
        app,
        path,
        name.to_string(),
        folder,
        filters,
        ext,
        |_| false,
        move |app, path| {
            write_to(&mut app.services, &path, &bytes).inspect_err(|e| report_write_error_over(app, over, false, &path, e))?;
            then(app, path)
        },
    )
}

/// Where a file goes when no path was given: the suggested name on the web (a download), else the
/// save panel's choice with the suggested name's extension, [`with_written_extension`]: a name
/// typed with the extension of a format `keeps` takes stays as typed too. `then` gets the path:
/// at once for a given one, else once the panel is answered (the reply is then `{pending:
/// "fileDialog"}`; a cancelled panel runs nothing).
#[allow(clippy::too_many_arguments)]
fn ask_path(
    app: &mut LanternVectorApp,
    path: Option<String>,
    name: String,
    folder: Option<String>,
    filters: Vec<FileFilter>,
    ext: String,
    keeps: impl Fn(&Format) -> bool + 'static,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    if let Some(p) = path {
        return then(app, p);
    }
    if is_web(app) {
        return then(app, with_written_extension(&name, &ext, &keeps));
    }
    let mut request = PickRequest::save("export").file_name(name);
    request.filters = filters.clone();
    if let Some(folder) = folder {
        request = request.directory(folder);
    }
    Ok(file_asks::ask(app, request, Owner::Document, move |app, picked| {
        let Picked::Saved { path: picked, .. } = picked else { return Err("cancelled".into()) };
        let picked = picked.to_string_lossy().into_owned();
        let path = with_written_extension(&picked, &ext, &keeps);
        if let Some((name, folder)) = portal_ask_again(app, &picked, &path) {
            let folder = folder.map(|p| p.to_string_lossy().into_owned());
            return ask_path(app, None, name, folder, filters, ext, keeps, then);
        }
        replaces_unasked(app, &picked, &path, then)
    }))
}

/// Whether `path` is a file in a folder of the document portal (`/run/user/<uid>/doc/<id>/` or
/// `/run/flatpak/doc/<id>/`), where the save panel's answers point in a Flatpak sandbox. The portal
/// puts only the name the panel answered into the folder picked in it: a file written there under
/// another name is written without an error, and the folder gets no file.
fn in_document_portal(path: &str) -> bool {
    let rest = path.strip_prefix("/run/flatpak/doc/").or_else(|| {
        let (uid, rest) = path.strip_prefix("/run/user/")?.split_once('/')?;
        if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        rest.strip_prefix("doc/")
    });
    rest.and_then(|r| r.split_once('/')).is_some_and(|(id, name)| !id.is_empty() && !name.is_empty() && !name.contains('/'))
}

/// Whether the save panel's answer `picked` was made into another name, `path`, in a folder of the
/// document portal ([`in_document_portal`]).
fn portal_renamed(picked: &str, path: &str) -> bool {
    path != picked && in_document_portal(picked)
}

/// The file name of `path`, for the save panel to ask with again in place of the answer `picked`;
/// the status bar says why the panel opens again.
fn confirm_portal_name(app: &mut LanternVectorApp, picked: &str, path: &str) -> String {
    let name = fileio::file_name(path);
    app.status(format!("The file chooser can only save “{}”: confirm “{name}” to save it", fileio::file_name(picked)));
    name
}

/// When `path`, the file the save panel's answer `picked` was made into, is another name in a
/// folder of the document portal ([`portal_renamed`]): the name for the save panel to ask with
/// again and the folder of the answer, for it to open in. The status bar says why.
pub(crate) fn portal_ask_again(app: &mut LanternVectorApp, picked: &str, path: &str) -> Option<(String, Option<PathBuf>)> {
    if !portal_renamed(picked, path) {
        return None;
    }
    let name = confirm_portal_name(app, picked, path);
    Some((name, std::path::Path::new(picked).parent().map(std::path::Path::to_path_buf)))
}

/// `path` as typed in a save panel for a file with extension `ext`: kept when its extension is
/// `ext` in any letter case, or names the format `ext` names (`photo.jpeg` for a `.jpg` file) or
/// a format `keeps` takes. An extension that names another format (`card.svg` for a `.png` file)
/// is replaced with `ext`, and `.ext` is added to any other path (`v1.2` becomes `v1.2.png`).
fn with_written_extension(path: &str, ext: &str, keeps: impl Fn(&Format) -> bool) -> String {
    let has = fileio::extension(path);
    let native_alias = (ext == lantern_vector_format::EXTENSION && lantern_vector_format::is_native_ext(&has))
        || (ext == lantern_vector_format::TEMPLATE_EXTENSIONS[0] && lantern_vector_format::TEMPLATE_EXTENSIONS.contains(&has.as_str()));
    let other_alias = FILE_TYPES.iter().any(|(_, exts)| exts.first().copied() == Some(ext) && exts.contains(&has.as_str()));
    if has != ext && (native_alias || other_alias) {
        return std::path::Path::new(path).with_extension(ext).to_string_lossy().into_owned();
    }
    let written = fileio::format(ext);
    let keeps = |g: &Format| written.is_some_and(|w| w.id == g.id) || keeps(g);
    if !ext.is_empty() && !fileio::extension(path).eq_ignore_ascii_case(ext) && fileio::format_for_name(path).is_some_and(|g| !keeps(g)) {
        return std::path::Path::new(path).with_extension(ext).to_string_lossy().into_owned();
    }
    with_extension(path, ext, keeps)
}

/// `then` on `path`, the file the save panel's answer `picked` was made into. When that changed
/// the name (an extension added or replaced) and a file is there, which the panel did not ask
/// about, a question asks before replacing it and `then` runs on its OK (the reply is `{pending:
/// "replaceFile"}`).
fn replaces_unasked(
    app: &mut LanternVectorApp,
    picked: &str,
    path: &str,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    let there = path != picked && !is_web(app) && app.services.exists.as_ref().is_some_and(|exists| exists(path));
    if !there {
        return then(app, path.to_string());
    }
    let path = path.to_string();
    Ok(file_asks::ask_replace(app, &path.clone(), picked, move |app| then(app, path)))
}

/// Is there a file at `path`, as the host tells (`false` where it cannot)?
fn file_exists(app: &LanternVectorApp, path: &str) -> bool {
    !is_web(app) && app.services.exists.as_ref().is_some_and(|exists| exists(path))
}

/// `path` as typed in a save panel: kept when it ends in `ext` or its extension names a format
/// `keeps` takes, else with `.ext` added.
fn with_extension(path: &str, ext: &str, keeps: impl Fn(&Format) -> bool) -> String {
    let has = fileio::extension(path);
    if ext.is_empty() || has.eq_ignore_ascii_case(ext) || fileio::format_for_name(path).is_some_and(keeps) {
        path.to_string()
    } else {
        format!("{path}.{ext}")
    }
}

/// The active document's file name with extension `ext`, and its folder.
pub(super) fn suggested(app: &LanternVectorApp, ext: &str) -> (String, Option<String>) {
    let st = app.session.active();
    let t = st.map(|d| d.path.clone().unwrap_or_else(|| d.doc.title.clone())).unwrap_or_else(|| "Untitled".into());
    let folder = st.and_then(|d| d.path.as_deref()).and_then(|p| std::path::Path::new(p).parent()).map(|p| p.to_string_lossy().to_string());
    (format!("{}.{ext}", fileio::file_stem(&t)), folder.filter(|f| !f.is_empty()))
}

/// The save panel's file type, `(label, extensions)`, for the files `write_named` and
/// `target_path` write that are not a document format (`fileio::format` has those).
pub(crate) const FILE_TYPES: &[(&str, &[&str])] = &[
    ("Swatch libraries", &["lvectorswatches", "vcswatches"]),
    ("Swatch libraries", &["gpl"]),
    ("Swatch libraries", &["ase"]),
    ("Graphic Style Libraries", lantern_vector_doc::style_libs::STYLES_EXTS),
    ("Libraries", lantern_vector_engine::cmd::library::LIBRARY_EXTS),
    ("Flattener presets", lantern_vector_engine::cmd::flatten::PRESET_EXTS),
    ("PDF presets", lantern_vector_engine::cmd::pdfcmds::PRESET_EXTS),
    ("Perspective grid presets", lantern_vector_engine::cmd::perspgrid::PRESET_EXTS),
    ("Print presets", lantern_vector_engine::cmd::printpresets::PRESET_EXTS),
    ("Tracing presets", lantern_vector_engine::cmd::TRACE_PRESET_EXTS),
    ("Action sets", &[crate::panels::actions::ACTIONS_EXT, "vcactions"]),
    ("Export presets", fileio::SCREEN_EXPORT_PRESET_EXTS),
    ("Composite fonts", lantern_vector_engine::cmd::compositefonts::EXTS),
    ("Proof setups", lantern_vector_engine::cmd::colormgmt::proof_file::EXTS),
    ("CSS", &["css"]),
    ("PostScript", &["ps"]),
    ("Preferences", &["json"]),
];

/// The file type a save panel shows for a file with extension `ext`: its format's, else its
/// [`FILE_TYPES`] row; none for any other extension.
fn file_types(ext: &str) -> Vec<FileFilter> {
    if let Some(f) = fileio::format(ext) {
        return file_asks::filters(&[(f.label, f.extensions)]);
    }
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let row = FILE_TYPES.iter().find(|(_, exts)| exts.contains(&ext.as_str())).map(|(label, exts)| (*label, &exts[..1]));
    file_asks::filters(&row.into_iter().collect::<Vec<_>>())
}

/// `then` on `path`, else on one picked in a save panel (the web: the suggested name) for the
/// active document with extension `ext`, filtered to its file type when it has one
/// ([`file_types`]). A name typed with another format's extension gets `ext` instead
/// ([`with_written_extension`]). While the panel is open the reply is `{pending: "fileDialog"}`.
pub(crate) fn target_path(
    app: &mut LanternVectorApp,
    path: Option<String>,
    ext: &str,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    target_path_keeping(app, path, ext, |_| false, then)
}

/// [`target_path`] for an export in format `f` (Export As's OK and [`export`]): a name typed with
/// `.svgz` for an SVG stays as typed, and [`export`] writes it compressed.
pub(crate) fn export_path(
    app: &mut LanternVectorApp,
    path: Option<String>,
    f: &Format,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    let id = f.id;
    target_path_keeping(app, path, f.extensions.first().copied().unwrap_or_default(), move |g| id == "svg" && g.id == "svgz", then)
}

/// [`target_path`], keeping a typed extension of a format `keeps` takes.
pub(super) fn target_path_keeping(
    app: &mut LanternVectorApp,
    path: Option<String>,
    ext: &str,
    keeps: impl Fn(&Format) -> bool + 'static,
    then: impl FnOnce(&mut LanternVectorApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    let (name, folder) = suggested(app, ext);
    ask_path(app, path, name, folder, file_types(ext), ext.to_string(), keeps, then)
}

/// Keep the active document's saved view current before a save (native files reopen at it), and
/// each document's active artboard ([`remember_active_artboard`]).
pub fn remember_view(app: &mut LanternVectorApp) {
    remember_active_artboard(app);
    let Some(v) = app.view().copied().filter(|v| v.fitted) else { return };
    if let Some(st) = app.session.active_mut() {
        st.view = Some(SavedView { name: String::new(), center: v.center, zoom: v.zoom, rotation: v.rotation });
    }
}

/// Keep every open document's active artboard current (a `.ai` file saved or exported names it as
/// its active one, also in Export All Open Documents): its own view's, an index past the last
/// artboard being the last one as in the Artboards panel; `None` without a view.
pub fn remember_active_artboard(app: &mut LanternVectorApp) {
    let uids: Vec<u64> = app.session.documents().iter().map(|d| d.uid).collect();
    for uid in uids {
        let index = app.view_uids.iter().position(|u| *u == uid).and_then(|k| app.views.get(k)).map(|v| v.artboard);
        if let Some(st) = app.session.document_mut(uid) {
            let last = st.doc.artboards.len().saturating_sub(1);
            st.active_artboard = index.and_then(|i| st.doc.artboards.get(i.min(last))).map(|a| a.id);
        }
    }
}

/// A path typed in a save panel: kept when its extension names one of the panel's file types (a
/// save format, or a template format for Save as Template, `mode`). An extension that names
/// another format (`card.png`, or `card.ait` in Save As) is replaced with `f`'s, and `f`'s is
/// added to any other path (`notes.v2` becomes `notes.v2.lvector`).
fn with_save_extension(path: &str, f: &Format, mode: SaveMode, exists: &dyn Fn(&str) -> bool) -> String {
    let formats = if mode == SaveMode::Template { TEMPLATE_FORMATS } else { SAVE_FORMATS };
    let has = fileio::extension(path);
    if fileio::format_for_name(path).is_some_and(|g| !formats.contains(&g.id)) {
        return std::path::Path::new(path).with_extension(f.extensions[0]).to_string_lossy().into_owned();
    }
    // A legacy-named native file that is there, picked in the panel, is the one to replace (with its own marker, as
    // Save does): it is not saved as a new `.lvector` beside it.
    let legacy = matches!(has.as_str(), lantern_vector_format::PREVIOUS_EXTENSION | lantern_vector_format::LEGACY_EXTENSION | "vctemplate");
    if legacy && matches!(f.id, "vectorcraft" | "template") && exists(path) {
        return path.to_string();
    }
    let ext = canonical_native_extension(&has);
    if ext != has.as_str() {
        return std::path::Path::new(path).with_extension(ext).to_string_lossy().into_owned();
    }
    with_extension(path, f.extensions[0], |g| formats.contains(&g.id))
}

/// The current extension for a native document or template suffix.
fn canonical_native_extension(ext: &str) -> &str {
    if lantern_vector_format::is_native_ext(ext) {
        lantern_vector_format::EXTENSION
    } else if lantern_vector_format::TEMPLATE_EXTENSIONS.contains(&ext) {
        lantern_vector_format::TEMPLATE_EXTENSIONS[0]
    } else {
        ext
    }
}

/// [`with_save_extension`] for a save panel that reports the file type picked in it (`picked`,
/// that type's extension; the XDG portal's panel on Linux and the BSDs), which then takes `f`'s
/// place. A path that ends in the suggested name's extension (any letter case or a legacy native
/// extension for the same format) gets the picked type's extension if it belongs to a different
/// type. Without a picked type, or with one the panel did not offer, [`with_save_extension`] with `f`.
fn with_picked_type(path: &str, suggested: &str, picked: Option<&str>, f: &Format, mode: SaveMode, exists: &dyn Fn(&str) -> bool) -> String {
    let formats = if mode == SaveMode::Template { TEMPLATE_FORMATS } else { SAVE_FORMATS };
    let Some(g) = picked.and_then(fileio::format).filter(|g| formats.contains(&g.id)) else {
        return with_save_extension(path, f, mode, exists);
    };
    let typed_ext = fileio::extension(path);
    let suggested_ext = fileio::extension(suggested);
    let typed_ext = canonical_native_extension(&typed_ext);
    if !typed_ext.is_empty() && typed_ext == canonical_native_extension(&suggested_ext) && !g.extensions.contains(&typed_ext) {
        return std::path::Path::new(path).with_extension(g.extensions[0]).to_string_lossy().into_owned();
    }
    with_save_extension(path, g, mode, exists)
}

/// Write every file of an export (one per artboard, linked images) for the destination `path`.
/// → the export's own files (without the linked images).
pub(super) fn write_encoded(write: Writer, doc: &lantern_vector_doc::Document, path: &str, enc: &fileio::Encoded) -> Result<Vec<String>, String> {
    let named = enc.named(doc, path);
    for (p, bytes) in &named {
        write(p, bytes)?;
    }
    Ok(named.into_iter().take(enc.files.len()).map(|(p, _)| p).collect())
}

fn plan(app: &LanternVectorApp, mode: SaveMode, p: &Value) -> Result<SavePlan, String> {
    fileio::save_plan(&app.session, mode, p).map_err(|e| e.to_string())
}

/// Ordinary File > Save alone offers another destination when its own location refuses writes.
/// Save Changes during Close/Quit continues to use [`save`].
pub(crate) fn save_current(app: &mut LanternVectorApp, p: &Value) -> Result<Value, String> {
    save_current_in(app, p, fileio::documents_dialog_folder())
}

/// The same entry with a resolved Documents folder (also permits deterministic host-free tests).
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn save_current_in(app: &mut LanternVectorApp, p: &Value, folder: Option<String>) -> Result<Value, String> {
    remember_view(app);
    let first = plan(app, SaveMode::Save, &acknowledged(p))?;
    let uid = app.session.active().ok_or("no document")?.uid;
    if let Some(job) = last_document_job(app, uid) {
        let params = p.clone();
        return Ok(queue_save(app, uid, job, move |app| save_current_in(app, &params, folder)));
    }
    let own = !app.automation_asked()
        && !is_web(app)
        && p.get("path").is_none_or(Value::is_null)
        && first.path.is_some()
        && app.session.active().is_some_and(|st| !st.converted && !st.recovered && st.path == first.path && st.format == first.format.id);
    if !own {
        return save(app, SaveMode::Save, p, true);
    }
    if let Some(r) = first.path.as_deref().and_then(|path| ask_before_losing(app, path, "file.save", p)) {
        return Ok(r);
    }
    let retry = super::read_only_save::Retry::new(&first, folder);
    // Only `path` was asked about: the files written beside it are checked against the file the
    // document was read from when the save writes them. The flow checks that another app did not
    // change the file since.
    let start = Start {
        mode: SaveMode::Save,
        params: p,
        ask_options: false,
        target: SaveTarget::InPlace,
        retry: Some(retry),
        name: first.name.clone(),
        directory: first.folder.clone().map(PathBuf::from),
        retrying: false,
    };
    start_flow(app, &first, start)
}

/// The web has no save panel to fall back on: Save downloads as [`save`] does.
#[cfg(target_arch = "wasm32")]
pub(super) fn save_current_in(app: &mut LanternVectorApp, p: &Value, _folder: Option<String>) -> Result<Value, String> {
    save(app, SaveMode::Save, p, true)
}

/// File → Save, Save As…, Save a Copy…, Save as Template… and the options dialogs' OK. `p` is the
/// engine command's `{path?, format?, options?, svg?}`.
///
/// When no path is known, desktop asks with a save panel (one file type per save format, or one
/// per template format for Save as Template) and the web opens the Save As dialog (file name and
/// format). With `ask_options` and no options in `p`,
/// a format picked that way that has options asks for them before anything is written (SVG
/// Options, the Save PDF dialog, or the save options dialog: native files on Save As only, `.ai`
/// files on Save As and Save a Copy), and so does Save As or Save a Copy to a given SVG path.
/// → `{path, format, warnings…}` once written, or `{pending: <dialog kind>,
/// path?}` while a dialog is open.
pub fn save(app: &mut LanternVectorApp, mode: SaveMode, p: &Value, ask_options: bool) -> Result<Value, String> {
    save_suggesting(app, mode, p, ask_options, None)
}

/// Reuse Save As with a captured name and folder (`suggestion`), without changing the document
/// before writing.
pub(super) fn save_suggesting(
    app: &mut LanternVectorApp,
    mode: SaveMode,
    p: &Value,
    ask_options: bool,
    suggestion: Option<(&str, Option<PathBuf>)>,
) -> Result<Value, String> {
    remember_view(app);
    // Writing over the file the document was read from is asked about here, not refused.
    let first = plan(app, mode, &acknowledged(p))?;
    if let Some(uid) = app.session.active().map(|doc| doc.uid)
        && let Some(job) = last_document_job(app, uid)
    {
        let params = p.clone();
        let suggestion = suggestion.map(|(name, directory)| (name.to_string(), directory));
        return Ok(queue_save(app, uid, job, move |app| {
            save_suggesting(app, mode, &params, ask_options, suggestion.as_ref().map(|(name, dir)| (name.as_str(), dir.clone())))
        }));
    }
    let ask = ask_options && !has_options(p);
    if let Some(path) = first.path.clone() {
        if let Some(r) = ask_before_losing(app, &path, save_command(mode), p) {
            return Ok(r);
        }
        if ask && matches!(mode, SaveMode::SaveAs | SaveMode::Copy) && matches!(first.format.id, "svg" | "svgz") {
            return ask_format_options(app, mode, first.format, &path);
        }
        // Only `path` was asked about: the files written beside it are checked against the file
        // the document was read from when the save writes them.
        return write_plan(app, plan(app, mode, p)?, (save_command(mode), with_path(p, &path)), None);
    }
    if is_web(app) && ask_options {
        return Ok(dialogs::save_options::open(app, mode.command(), first.format, &first.name, true));
    }
    let retrying = suggestion.is_some();
    let name = suggestion.as_ref().map_or_else(|| first.name.clone(), |(name, _)| (*name).to_string());
    // The desktop asks with the save panel; the web downloads under the suggested name.
    #[cfg(not(target_arch = "wasm32"))]
    if !is_web(app) {
        let directory = match suggestion {
            _ if mode == SaveMode::Template => fileio::templates_dialog_folder(&app.session.prefs).map(PathBuf::from),
            Some((_, directory)) => directory,
            None => first.folder.clone().map(PathBuf::from),
        };
        let target = match mode {
            SaveMode::Save => SaveTarget::InPlace,
            SaveMode::SaveAs => SaveTarget::As,
            SaveMode::Copy | SaveMode::Template => SaveTarget::Copy,
        };
        return start_flow(app, &first, Start { mode, params: p, ask_options, target, retry: None, name, directory, retrying });
    }
    let picked = with_picked_type(&name, &name, None, first.format, mode, &|p| file_exists(app, p));
    finish_picked(app, mode, p, ask_options, &picked, retrying)
}

/// The rest of a save to the path the save panel's answer was made into: the options dialog of
/// the picked format, or the write.
fn finish_picked(app: &mut LanternVectorApp, mode: SaveMode, p: &Value, ask_options: bool, picked: &str, retrying: bool) -> Result<Value, String> {
    let first = plan(app, mode, &acknowledged(p))?;
    let ask = ask_options && !has_options(p);
    // Only the read-only retry carries options for the original format through Save As.
    // A different format must use its own normal options flow instead.
    let changed_retry_format = retrying && fileio::format_for_name(picked).is_some_and(|f| f.id != first.format.id);
    // The picked file type wins over a `format` param.
    let mut q = if p.is_object() { p.clone() } else { json!({}) };
    if let Some(o) = q.as_object_mut() {
        o.remove("format");
        if changed_retry_format {
            o.remove("options");
        }
        o.insert("path".into(), json!(picked));
    }
    let chosen = plan(app, mode, &acknowledged(&q))?;
    if let Some(r) = chosen.path.as_deref().and_then(|path| ask_before_losing(app, path, save_command(mode), &q)) {
        return Ok(r);
    }
    if (ask || changed_retry_format) && asks_options(mode, chosen.format) {
        let path = chosen.path.clone().unwrap_or_default();
        return ask_format_options(app, mode, chosen.format, &path);
    }
    let chosen = plan(app, mode, &q)?;
    write_plan(app, chosen, (save_command(mode), q), None)
}

/// `p` (an object, else none) with `path`.
pub(super) fn with_path(p: &Value, path: &str) -> Value {
    let mut p = if p.is_object() { p.clone() } else { json!({}) };
    p["path"] = json!(path);
    p
}

/// The files among `paths` that a write to `path` replaces although the save panel asked only
/// about `path`: every other one that `exists` finds, but those in `known`. None without `exists`.
pub(super) fn replaced_files<'a>(
    exists: Option<&crate::ExistsFn>,
    path: &str,
    known: &[String],
    paths: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let Some(exists) = exists else { return Vec::new() };
    paths.into_iter().filter(|p| *p != path && !known.iter().any(|k| k == p) && exists(p)).map(str::to_string).collect()
}

/// The `exists` service with which a save or export checks the files it writes beside the one
/// picked ([`replaced_files`]), none on the web (downloads), and the files it replaces without
/// asking: those the OK of the question about them allowed while it runs that again (taken: the
/// allowance is for that one save).
pub(super) fn checks_replaced(app: &mut LanternVectorApp) -> (Option<crate::ExistsFn>, Vec<String>) {
    (app.services.exists.clone().filter(|_| !is_web(app)), std::mem::take(&mut app.saves.replace_files_ok))
}

/// Ask before a save or export of the document `doc` (its uid) replaces `files`, files that are
/// there beside the one picked in the save panel (a file per artboard, a linked image), which the
/// panel did not ask about. OK runs `command` with `params` again, replacing them and `allowed`
/// (those an earlier OK allowed); Cancel writes nothing → `{pending}`. `asked` is the file-access
/// scope and automation flag of the request that started the save or export, captured before it
/// went to the background: OK runs `command` again under them.
pub(super) fn ask_to_replace_files(
    app: &mut LanternVectorApp,
    doc: u64,
    files: &[String],
    allowed: &[String],
    command: &str,
    params: &Value,
    asked: (ScopeHandle, bool),
) -> Value {
    let (scope, automated) = asked;
    scope.run(|| {
        file_asks::as_automated(app, automated, |app| dialogs::confirm::ask_replace_files(app, doc, files, allowed, command, params.clone()));
    });
    json!({ "pending": dialogs::confirm::REPLACE_FILES })
}

/// The UI command that runs a save in `mode`.
fn save_command(mode: SaveMode) -> &'static str {
    match mode {
        SaveMode::Save => "file.save",
        SaveMode::SaveAs => "file.saveAs",
        SaveMode::Copy => "file.saveCopy",
        SaveMode::Template => "file.saveAsTemplate",
    }
}

/// `p` with `acknowledgeLoss: true`.
fn acknowledged(p: &Value) -> Value {
    let mut p = if p.is_object() { p.clone() } else { json!({}) };
    p["acknowledgeLoss"] = json!(true);
    p
}

/// Writing `path` over the file the active document was read from, when reading it left things
/// out (hidden text, art or layers Lantern Vector can't read yet): asks first, and OK runs `command`
/// with `params` and `acknowledgeLoss` → `{pending}` while it asks, `None` when nothing is lost.
pub(super) fn ask_before_losing(app: &mut LanternVectorApp, path: &str, command: &str, params: &Value) -> Option<Value> {
    let st = app.session.active()?;
    let what = fileio::losses_summary(fileio::overwrite_losses(st, path, params)?);
    // The question's Cancel has no step of the flow to answer: the OK runs the command again.
    #[cfg(not(target_arch = "wasm32"))]
    app.saves.release(st.uid);
    let name = fileio::file_name(path);
    let message = crate::i18n::fmt(tl!("Replace “{name}”, the file this document was opened from?"), &[("name", &name)]);
    let detail = crate::i18n::fmt(
        tl!(
            "Opening it left out what Lantern Vector can't read yet ({what}), so replacing it loses that for good. Save under another name to keep it."
        ),
        &[("what", &what)],
    );
    let mut params = acknowledged(params);
    if command != "file.save" {
        params["path"] = json!(path);
    }
    dialogs::confirm::ask_in_document(app, &message, &detail, command, params);
    Some(json!({ "pending": dialogs::confirm::KIND }))
}

/// Does a save (`mode`) to a picked file of format `f` ask for its options first? Native and `.ai`
/// files on Save As (the options dialog after the save panel), and `.ai` files also on Save a Copy,
/// so the copy is not written in the version last saved whatever the panel's `.ai` type says
/// (#3141); Save and templates reuse the remembered options or Use Compression.
fn asks_options(mode: SaveMode, f: &Format) -> bool {
    !f.options.is_empty()
        && match f.id {
            "vectorcraft" => mode == SaveMode::SaveAs,
            "ai" => matches!(mode, SaveMode::SaveAs | SaveMode::Copy),
            "template" | "ait" => false,
            _ => true,
        }
}

/// Does `p` give format options (`options`, `svg: {…}` or SVG options at its top level)?
fn has_options(p: &Value) -> bool {
    ["options", "svg"].iter().any(|k| p.get(*k).is_some_and(|v| !v.is_null())) || fileio::svg_options(p).is_ok_and(|m| !m.is_empty())
}

/// Ask for format `f`'s options before a save (`mode`) to `path`: SVG Options for SVG, the Save
/// PDF dialog for PDF, else the save options dialog. OK finishes the save.
pub fn ask_format_options(app: &mut LanternVectorApp, mode: SaveMode, f: &'static Format, path: &str) -> Result<Value, String> {
    match f.id {
        "pdf" => ask_pdf_options(app, mode, path),
        "svg" | "svgz" => {
            let m = if mode == SaveMode::Copy { svg_options::Mode::SaveCopy } else { svg_options::Mode::Save };
            svg_options::open(app, m, Some(path));
            Ok(json!({ "pending": svg_options::KIND, "dialog": svg_options::KIND, "path": path }))
        }
        _ => Ok(dialogs::save_options::open(app, mode.command(), f, path, false)),
    }
}

/// A save as PDF asks with the Save PDF dialog, filled with the PDF options the document was last
/// saved with; its OK finishes the save ([`save_pdf`]).
pub fn ask_pdf_options(app: &mut LanternVectorApp, mode: SaveMode, path: &str) -> Result<Value, String> {
    let mut p = Value::Object(plan(app, mode, &json!({ "path": path, "format": "pdf" }))?.options);
    p["path"] = json!(path);
    dialogs::save_pdf::open_for_save(app, &p, mode)
}

/// The Save PDF dialog's OK during a save (`mode`): `params` are its `document.exportPdf` options
/// and `path`.
pub fn save_pdf(app: &mut LanternVectorApp, mode: SaveMode, mut params: Value) -> Result<Value, String> {
    let path = params.as_object_mut().and_then(|o| o.remove("path"));
    let view = params.get("viewAfterSaving").and_then(Value::as_bool).unwrap_or(false);
    let r = save(app, mode, &json!({ "path": path, "format": "pdf", "options": params }), false)?;
    if view && let Some(path) = r["path"].as_str() {
        view_file(app, path);
    }
    Ok(r)
}

/// Open a written file in the system viewer (not on the web, which downloads it).
pub(super) fn view_file(app: &mut LanternVectorApp, path: &str) {
    // The viewer is another app: an export automation asked for is written but not opened, also
    // when it goes on from a save panel automation opened.
    if !is_web(app) && !app.automation_asked() {
        app.open_url(&file_url(path));
    }
}

/// "Saved <path>", with the first of the result's warnings and how many there are; hovering the
/// message lists up to 30 of them, fewer when the window is small, with how many were left out
/// ([`show_with_notes`]).
pub(crate) fn report_saved(app: &mut LanternVectorApp, path: &str, r: &Value) {
    show_with_notes(app, saved_status(path, r), notes_of(r));
}

/// The warnings of a reply `r`, in the reply's order (a save's notes start with what the format
/// loses).
pub(crate) fn notes_of(r: &Value) -> Vec<String> {
    r["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

/// Show `status`, which names the first of `notes`, in the status bar and keep `notes` for its
/// hover ([`crate::state::UiState::status_notes`]). Without notes nothing is kept.
pub(crate) fn show_with_notes(app: &mut LanternVectorApp, status: String, notes: Vec<String>) {
    app.status(status);
    app.ui.script_print_failure_notes.clear();
    app.ui.status_notes = (!notes.is_empty()).then(|| (app.ui.status.clone(), notes));
}

/// Clear the status bar's message and its hover notes when `left` is still what the status bar
/// shows: a message with notes, and [`crate::state::UiState::status_sets`] when it was shown.
/// A message set since stays, one with the same text included.
pub(crate) fn clear_notes_left(app: &mut LanternVectorApp, left: Option<(String, u64)>) {
    if left.is_some_and(|(status, sets)| status == app.ui.status && sets == app.ui.status_sets) {
        app.status("");
        app.ui.status_notes = None;
    }
}

/// [`report_saved`]'s message.
pub(crate) fn saved_status(path: &str, r: &Value) -> String {
    let warnings = notes_of(r);
    match warnings.first() {
        Some(first) => crate::i18n::msg_n(
            warnings.len() as u64,
            "Saved {path} with {n} note: {first}",
            "Saved {path} with {n} notes: {first}",
            &[("path", path), ("first", first.as_str())],
        ),
        None => format!("Saved {path}"),
    }
}

/// A string writer's error during a save: [`EngineError::Cancelled`] when the save was canceled and
/// the writer stopped on that Cancel (its message is the Cancel's own, alone or after the path), so
/// the file was not put in place. Any other message, such as one naming the copies a failed
/// replacement kept, stays [`EngineError::Other`].
fn writer_error(e: String) -> EngineError {
    use lantern_vector_engine::cancel;
    let stopped = [EngineError::Cancelled.to_string(), cancel::Cancelled.to_string()]
        .iter()
        .any(|c| e == *c || e.strip_suffix(c.as_str()).is_some_and(|rest| rest.ends_with(": ")));
    if stopped && cancel::is_cancelled() { EngineError::Cancelled } else { EngineError::Other(e) }
}

fn last_document_job(app: &LanternVectorApp, uid: u64) -> Option<u64> {
    app.background.jobs.iter().rfind(|job| job.doc == Some(uid)).map(background::Job::id)
}

/// Runs `save` once `job`, the work document `uid` runs now, has ended and nothing holds the save ([`held`]). The
/// document's tab is not shown for it ([`in_document`]), and a control request that asked for it is answered with its
/// final result ([`Caller`]).
fn queue_save(
    app: &mut LanternVectorApp,
    uid: u64,
    job: u64,
    save: impl FnOnce(&mut LanternVectorApp) -> Result<Value, String> + 'static,
) -> Value {
    let scope = ScopeHandle::capture();
    let automated = app.automation_asked();
    let caller = Caller::default();
    app.saves.caller = automated.then(|| caller.clone());
    let resume = move |app: &mut LanternVectorApp| {
        app.saves.caller = None;
        let result = scope.run(|| file_asks::as_automated(app, automated, |app| in_document(app, uid, save)));
        if let Err(error) = &result {
            app.status(error.clone());
        }
        answer_caller(app, uid, &caller, result);
    };
    background::after(app, job, move |app, _| {
        #[cfg(not(target_arch = "wasm32"))]
        if held(app, uid) {
            app.saves.held = true;
            app.saves.queued.push((uid, Box::new(resume)));
            return;
        }
        resume(app);
    });
    json!({ "pending": QUEUED })
}

/// Answers the control request that waits for a queued save of document `uid`, which ran with `result`: at once, or once
/// the file it writes in the background is written. When the save was queued again, the request waits on.
fn answer_caller(app: &mut LanternVectorApp, uid: u64, caller: &Caller, result: Result<Value, String>) {
    let Some(reply) = caller.borrow_mut().take() else { return };
    match &result {
        Ok(v) if v["pending"] == QUEUED => {
            if let Some(next) = app.saves.caller.take() {
                *next.borrow_mut() = Some(reply);
            }
        }
        Ok(v) if v["background"] == true => match last_document_job(app, uid) {
            Some(job) => background::after(app, job, move |app, written| send_result(app, &reply, written)),
            None => send_result(app, &reply, &result),
        },
        _ => send_result(app, &reply, &result),
    }
}

/// Sends a save's `result` to `reply`, which the next frame passes on ([`LanternVectorApp::poll_held`]).
fn send_result(app: &LanternVectorApp, reply: &std::sync::mpsc::Sender<Value>, result: &Result<Value, String>) {
    // The client may have gone away: nobody to tell.
    let _ = reply.send(lantern::automation::control::result_reply(result.clone()));
    if let Some(ctx) = &app.ui_ctx {
        ctx.request_repaint();
    }
}

/// Write a planned save through the services and report it in the status bar.
/// With Background Save on, the file is encoded and written from a snapshot off the UI thread
/// ([`background`]): this returns `{path, background: true, status, format, warnings}` at once
/// (`warnings`: what the format loses, then the save's notes on its params, such as an option the format
/// doesn't read), and the document takes the file (and counts as saved, as of the snapshot) once it is written.
/// A file it writes beside the one at its path that is there already, and that the document's last
/// save did not write, is asked about before anything is written; `again` (a command and its params)
/// runs the save again once the question's OK allows it ([`ask_to_replace_files`]).
fn write_plan(
    app: &mut LanternVectorApp,
    plan: SavePlan,
    again: (&'static str, Value),
    retry: Option<super::read_only_save::Retry>,
) -> Result<Value, String> {
    let uid = app.session.active().ok_or("no document")?.uid;
    // A picker or changed-on-disk comparison can finish while another save is running.
    if plan.path.is_some()
        && let Some(job) = last_document_job(app, uid)
    {
        return Ok(queue_save(app, uid, job, move |app| {
            let now = fileio::save_plan(&app.session, plan.mode, &again.1).map_err(|e| e.to_string())?;
            // The save to a path the user or a client gave keeps the plan it was confirmed with: the options as they
            // were picked, not the ones the save it waited for left. A Save goes to the document's file as it is now.
            let confirmed = if plan.path_given {
                SavePlan { lossy_source: plan.lossy_source.and(now.lossy_source), ..plan }
            } else {
                now
            };
            write_plan(app, confirmed, again, retry)
        }));
    }
    let refused = plan.path.clone().unwrap_or_else(|| plan.name.clone());
    // Refused before writing (#4933): told as a failed write is, in the reason's own words.
    let job = fileio::save_job(&mut app.session, plan).map_err(|e| {
        let reason = match &e {
            EngineError::BadParams { msg, .. } => msg.clone(),
            e => e.to_string(),
        };
        report_write_error(app, false, &refused, &reason);
        e.to_string()
    })?;
    let (retargets, target) = (job.plan().retargets(), job.plan().path.clone());
    let (format, warnings) = (job.plan().format.id, job.known_warnings());
    let label = match &target {
        Some(path) => format!("Saving {}", fileio::file_name(path)),
        None => "Saving".into(),
    };
    // Without a path the bytes come back to the caller: nothing to do in the background.
    let enabled = app.session.prefs.background_save && target.is_some();
    // The work writes the file; the copy makes it the document's own afterwards.
    let done = job.clone();
    // Capture the caller before background work leaves the request: it must never open a panel
    // or error dialog later, when answering_control has been reset.
    let by_control = app.automation_asked();
    // The question whether the save may replace files is asked under the request's scope.
    let asked_scope = ScopeHandle::capture();
    // The watcher records the written file only when this scope may read it.
    #[cfg(not(target_arch = "wasm32"))]
    let finish_scope = asked_scope.clone();
    let location_refused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let refused_by_work = location_refused.clone();
    // The files the save put in place, which a later file's failure leaves there.
    let in_place = Arc::new(Mutex::new(Vec::<String>::new()));
    let put_by_work = in_place.clone();
    let save_write = app.services.save_write.clone().filter(|_| !is_web(app));
    let save_stream = app.services.save_stream.clone().filter(|_| job.streams() && !is_web(app));
    // A native file streams into the file as it is encoded (desktop; not to a download).
    let stream = app.services.stream_shared.clone().filter(|_| job.streams() && !is_web(app));
    let (exists, allowed) = checks_replaced(app);
    let known: Vec<String> = allowed.iter().chain(app.saves.written_beside.get(&uid).into_iter().flatten()).cloned().collect();
    // The progress window's Cancel: a save canceled before it replaces its file writes nothing.
    let progress = Progress::new();
    let (reporting, asked) = (progress.clone(), progress.clone());
    let write_file = move |write: Writer| {
        let mut refused = false;
        let mut observed = |p: &str, r: lantern_vector_engine::Result<()>| {
            // Any of the save's files may be the one its location refuses.
            refused |= matches!(&r, Err(EngineError::ReadOnlyLocation(_)));
            if r.is_ok() {
                put_by_work.lock().unwrap_or_else(PoisonError::into_inner).push(p.to_string());
            }
            r
        };
        let check = |paths: &[&str]| {
            let path = job.plan().path.as_deref().unwrap_or_default();
            let replaced = replaced_files(exists.as_ref(), path, &known, paths.iter().copied());
            (!replaced.is_empty()).then(|| json!({ "replaces": replaced }))
        };
        let r = match (save_stream, save_write, stream) {
            (Some(stream), _, _) => job.write_streamed(&mut |p, fill| observed(p, stream(p, fill))),
            (_, Some(write), _) => job.write_unless(check, |p, b| observed(p, write(p, b))),
            (_, _, Some(stream)) => job.write_streamed(&mut |p, fill| stream(p, fill).map_err(writer_error)),
            _ => job.write_unless(check, |p, b| observed(p, write(p, b).map_err(writer_error))),
        };
        match r {
            // Nothing written: the file is as it was.
            Err(EngineError::Cancelled) => Ok(json!({ "cancelled": true })),
            r => r.map_err(|e| {
                if let EngineError::ReadOnlyLocation(reason) = &e {
                    refused_by_work.store(refused, std::sync::atomic::Ordering::Relaxed);
                    if !by_control {
                        return reason.clone();
                    }
                }
                e.to_string()
            }),
        }
    };
    let work = move |write: Writer| progress::scope(&reporting, || write_file(write));
    let failed = target.clone().unwrap_or_default();
    // The status line before the save starts: on the worker, the save sets one line ("<label>…")
    // right after this; written right away, it sets none before `then` runs.
    let (sets, started_line) = (app.ui.status_sets, format!("{label}…"));
    // The read-only fallback's picker takes over the save: its end is the save's end.
    let handed = std::rc::Rc::new(std::cell::Cell::new(false));
    let handing = handed.clone();
    let outcome = move |app: &mut LanternVectorApp, r: Result<Value, String>| {
        // Some of the save's files are in place, the document's own among them: that version of it is this app's, not
        // a change on disk the next save asks about, and neither does that save ask to replace the ones beside it.
        let put = std::mem::take(&mut *in_place.lock().unwrap_or_else(PoisonError::into_inner));
        let partly = r.as_ref().err().filter(|_| put.contains(&failed)).cloned();
        #[cfg(not(target_arch = "wasm32"))]
        if partly.is_some() && app.session.documents().iter().any(|d| d.uid == uid && d.path.as_deref() == Some(failed.as_str())) {
            if may_read(asked_scope.clone(), Path::new(&failed)) {
                app.saves.known_now(uid, Path::new(&failed));
            }
            let beside = app.saves.written_beside.entry(uid).or_default();
            for file in put.into_iter().filter(|file| *file != failed) {
                if !beside.contains(&file) {
                    beside.push(file);
                }
            }
        }
        if r.is_err()
            && location_refused.load(std::sync::atomic::Ordering::Relaxed)
            && let Some(retry) = retry
            && let Some(r) = retry.instead(app, uid)
        {
            handing.set(true);
            // The status names the files that were saved, beside the panel that asks where the rest goes.
            if let Some(message) = partly {
                app.status(message);
            }
            return r;
        }
        // Not written: the document keeps its file, format and modified state, and the user is told.
        let r = r.inspect_err(|e| {
            if !by_control {
                report_write_error(app, false, &failed, e);
            }
        })?;
        // Canceled before the file was replaced: the document keeps its file, format and modified
        // state.
        if r.get("cancelled").and_then(Value::as_bool) == Some(true) {
            // A line set since Cancel Save (another command's, another job's) stays.
            let owned = cancel_line_shown(app);
            if owned || background::status_unchanged(app, sets, &started_line) {
                app.status(SAVE_CANCELED);
            }
            if owned {
                app.background.save_cancel_line = Some(app.ui.status_sets);
            }
            return Ok(r);
        }
        // Nothing written either: asked first.
        if let Some(files) = r.get("replaces").and_then(Value::as_array) {
            let files: Vec<String> = files.iter().filter_map(Value::as_str).map(str::to_string).collect();
            return Ok(ask_to_replace_files(app, uid, &files, &allowed, again.0, &again.1, (asked_scope, by_control)));
        }
        // The document may have closed meanwhile: the file is written all the same.
        done.complete(&mut app.session, uid);
        let path = r["path"].as_str().unwrap_or_default().to_string();
        if retargets {
            note_recent(app, &path);
            // The files written beside the document's file, which its next save replaces.
            let beside = ["files", "linked"].iter().flat_map(|k| r[*k].as_array().into_iter().flatten()).filter_map(Value::as_str);
            let beside: Vec<String> = beside.filter(|p| *p != path).map(str::to_string).collect();
            app.saves.written_beside.insert(uid, beside);
        }
        // A line set while the file was written (another command's, another job's) stays. A Cancel
        // that came once the file was being replaced said it was canceled: the file is saved, which
        // replaces that line while it is still shown, and only then.
        let owned = asked.cancelled() && cancel_line_shown(app);
        if owned || background::status_unchanged(app, sets, &started_line) {
            report_saved(app, &path, &r);
        }
        if owned {
            app.background.save_cancel_line = Some(app.ui.status_sets);
        }
        Ok(r)
    };
    let then = move |app: &mut LanternVectorApp, r: Result<Value, String>| {
        let out = outcome(app, r);
        // The desktop's flow ends with the write, unless the read-only fallback's picker took the save over.
        #[cfg(not(target_arch = "wasm32"))]
        if !handed.get() {
            finish(app, uid, retargets, finish_scope.clone(), &out);
        }
        out
    };
    let mut r = background::run_saving(app, enabled, label, uid, progress, work, then)?;
    if let Some(path) = target.filter(|_| r.get("path").is_none()) {
        r["path"] = json!(path);
    }
    if r.get("background").and_then(Value::as_bool) == Some(true) {
        r["format"] = json!(format);
        r["warnings"] = json!(warnings);
    }
    Ok(r)
}
