// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Data Recovery in the app: the timer that keeps recovery copies of modified documents every
//! Preferences → File Handling → Data Recovery interval (written in the background like Background
//! Save, the status bar showing it), and the dialog the first frame shows when the last session
//! left copies behind (a crash). The copies themselves are the engine's
//! ([`lantern_vector_engine::cmd::recovery`]).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use lantern::ui::dialog::{DialogResult, RecoveredDocument, RecoveryAnswer, RecoveryChoice, RecoveryDialog, StartupStage};
use serde_json::{Value, json};
use lantern_vector_engine::cmd::fileio::progress::Progress;
use lantern_vector_engine::cmd::recovery::{self, PreparedRestore, RecoveryStore, RestoreJob};

use crate::LanternVectorApp;
use crate::background::{self, Writer};

/// The timer's state.
#[derive(Default)]
pub struct Timer {
    /// The first frame looked for copies left behind.
    checked: bool,
    /// App time of the next attempt after a failed startup scan.
    retry_scan_at: Option<f64>,
    /// Modified documents excluded for complexity at the last recovery round.
    excluded: BTreeSet<u64>,
    /// Documents (uids) whose last recovery copy could not be written, with why: their tab says so until a copy is
    /// written, and a document too large for a copy has none.
    uncovered: std::collections::BTreeMap<u64, String>,
    /// Why a recovery round could not start at all, while it can't: no document has a copy then.
    stopped: Option<String>,
    /// When copies were last written (app time, s); the interval runs from there.
    last: Option<f64>,
    /// When the heartbeat was last refreshed (app time, s).
    beat: f64,
    /// The recovery folders that failure messages named, latest last, at most [`NAMED`]: replies to
    /// automation clients hide those outside their read roots.
    pub named: Vec<String>,
    /// The restored documents whose linked files are still to be asked about, next first
    /// ([`ask_next`]).
    links: Vec<LinkQuestions>,
    /// The copies the Recover Documents dialog still asks about, the one open now first; each is a
    /// `file.recovery.list` row (`{file, title, saved}`).
    pub(crate) offered: Vec<Value>,
    /// The documents restored so far in this question round, with their notes ([`finish`]).
    restored: Vec<(String, Vec<String>)>,
    restoring: bool,
    prepared: Option<PreparedRestore>,
    /// The errors of the copies that failed so far in this round.
    errors: Vec<String>,
    /// How many copies were discarded so far in this round.
    discarded: usize,
}

/// The questions about the linked files of a restored document (by uid): the missing files, then
/// the modified images (ids) to offer for update ([`crate::dialogs::missing_links::ask_next`]).
struct LinkQuestions {
    uid: u64,
    missing: Vec<Value>,
    modified: Vec<Value>,
}

/// How many recovery folders [`Timer::named`] keeps.
const NAMED: usize = 8;
const SCAN_RETRY_SECONDS: f64 = 30.0;

pub(crate) fn excluded_from_recovery(app: &LanternVectorApp, doc: &lantern_vector_engine::DocState) -> bool {
    (app.session.prefs.autosave_recovery && app.session.prefs.recovery_off_for_complex && doc.is_dirty() && app.recovery.excluded.contains(&doc.uid))
        || uncovered_reason(app, doc).is_some()
}

/// Why Data Recovery does not cover `doc`, which has unsaved changes, though it is on: its last copy could not be
/// written (a copy larger than it may be, a folder that refuses it), or no round can start.
pub(crate) fn uncovered_reason<'a>(app: &'a LanternVectorApp, doc: &lantern_vector_engine::DocState) -> Option<&'a str> {
    if !app.session.prefs.autosave_recovery || !doc.is_dirty() {
        return None;
    }
    app.recovery.uncovered.get(&doc.uid).or(app.recovery.stopped.as_ref()).map(String::as_str)
}

/// Each frame: the startup question once no other dialog is open, the timer and the heartbeat
/// (`now`: app time in seconds) → in how many seconds they want the next frame (none while Data Recovery is off).
pub fn frame(app: &mut LanternVectorApp, now: f64) -> Option<f64> {
    // A modal already open at launch (the Safe Mode choice) is answered first.
    if !app.recovery.checked && !app.any_dialog_open() && app.recovery.retry_scan_at.is_none_or(|at| now >= at) {
        match offer(app) {
            Ok(_) => {
                app.recovery.checked = true;
                app.recovery.retry_scan_at = None;
            }
            Err(error) => {
                log::warn!("lantern-vector: recovery scan failed: {error}");
                let label = crate::i18n::tr(app.ui_language(), "Recover Documents");
                app.status(crate::i18n::fmt("{path}: {e}", &[("path", label), ("e", &error)]));
                app.recovery.retry_scan_at = Some(now + SCAN_RETRY_SECONDS);
            }
        }
    }
    let retry = app.recovery.retry_scan_at.map(|at| (at - now).max(1.0));
    if app.session.documents().is_empty() {
        app.recovery.last = None;
        return retry;
    }
    tick(app, now);
    if !(0.0..recovery::HEARTBEAT_EVERY).contains(&(now - app.recovery.beat)) {
        app.recovery.beat = now;
        // Copies another app removed while this one's timers were paused (it took this one for
        // gone) are written again at once.
        let lost = recovery::heartbeat(&mut app.session);
        if !lost.is_empty()
            && let Some(store) = recovery::store(&app.session)
        {
            write(app, &store, |uid| lost.contains(&uid));
        }
    }
    let interval = f64::from(app.session.prefs.autosave_interval.max(1)) * 60.0;
    let next_write =
        app.recovery.last.map(|t| (t + interval - now).min(app.recovery.beat + recovery::HEARTBEAT_EVERY - now).max(1.0));
    [retry, next_write].into_iter().flatten().reduce(f64::min)
}

/// Ask about the copies a crash left behind, if any, one Recover Documents dialog per copy. → whether it
/// asked.
pub fn offer(app: &mut LanternVectorApp) -> Result<bool, String> {
    if recovery::store(&app.session).is_none() {
        return Ok(false);
    }
    let r = app.session.execute("file.recovery.list", &json!({})).map_err(|e| e.to_string())?;
    // Neither this app's own nor kept by another Lantern Vector that is running.
    let left: Vec<Value> = r["copies"].as_array().into_iter().flatten().filter(|c| c["open"] == false && c["running"] == false).cloned().collect();
    if left.is_empty() {
        return Ok(false);
    }
    app.recovery.offered = left;
    Ok(ask(app))
}

/// Start a recovery copy of every document that needs one when the interval has passed since the
/// last (the first call only starts the clock) → how many were started. While a plug-in run holds
/// the documents ([`lantern_vector_engine::cmd::plugin::FilterRun::begin_calls`]) the round waits for
/// it to end, since its edits are undone when it fails or is canceled.
pub fn tick(app: &mut LanternVectorApp, now: f64) -> usize {
    let prefs = &app.session.prefs;
    let Some(store) = recovery::store(&app.session).filter(|_| prefs.autosave_recovery) else {
        app.recovery.last = None;
        return 0;
    };
    let interval = f64::from(prefs.autosave_interval.max(1)) * 60.0;
    match app.recovery.last {
        Some(t) if now >= t && now - t < interval => return 0,
        Some(t) if now >= t && app.session.plugin_calls_open() => return 0,
        Some(t) if now >= t => app.recovery.last = Some(now),
        // First call, or a clock that went back: the interval starts now.
        _ => {
            app.recovery.last = Some(now);
            return 0;
        }
    }
    write(app, &store, |_| true)
}

/// Start a recovery copy of every document that needs one and `pick` picks (by uid) → how many
/// were started. None while a plug-in run holds the documents ([`tick`]).
fn write(app: &mut LanternVectorApp, store: &Arc<dyn RecoveryStore>, pick: impl Fn(u64) -> bool) -> usize {
    if app.session.plugin_calls_open() {
        return 0;
    }
    app.recovery.excluded =
        app.session.documents().iter().filter(|doc| recovery::excluded_for_complexity(&app.session, doc)).map(|doc| doc.uid).collect();
    recovery::forget_clean(&mut app.session);
    // The folder `store` writes to, named in a failure even when the preference changes meanwhile.
    let place = recovery::folder(&app.session);
    let jobs = match recovery::jobs(&mut app.session, store) {
        // A document whose save or last copy is still being written waits for the next round.
        Ok((jobs, _)) => jobs.into_iter().filter(|j| pick(j.uid) && !app.background.busy_with(j.uid)).collect::<Vec<_>>(),
        Err(e) => {
            failed(app, place.as_ref(), &e.to_string());
            return 0;
        }
    };
    app.recovery.stopped = None;
    let mut started = 0;
    for job in jobs {
        let (uid, label, title) = (job.uid, format!("Saving recovery data for {}", job.title), job.title.clone());
        let (done, at, saving) = (job.clone(), place.clone(), label.clone());
        // The status line before the job starts: on the worker, the job sets one line ("<label>…")
        // right after this; written right away, it sets none before `then` runs.
        let (sets, started_line) = (app.ui.status_sets, format!("{label}…"));
        let work = move |_: Writer| job.write();
        // A failure is reported here, so the job's result is not an error: that would show as
        // "<label> failed: <error>" over this line, or as the round's message when it ran here.
        let then = move |app: &mut LanternVectorApp, r: Result<Value, String>| {
            // The result goes to the status bar only while it still shows this job's own line: a
            // message set since then (another job's, a restore's with its notes) stays.
            let show = app.ui.status_sets == sets || (app.ui.status_sets == sets.wrapping_add(1) && app.ui.status == started_line);
            match (r, at) {
                (Err(e), _) if recovery::over_size_limit(&e) => {
                    // The copy from before the document grew is stale: it goes, and the tab says nothing covers the document.
                    let fresh = app.recovery.uncovered.insert(uid, "Too large for Data Recovery: save it to keep your changes".to_string()).is_none();
                    recovery::forget(&mut app.session, uid);
                    log::warn!("lantern-vector: recovery data for {title}: {e}");
                    if fresh || show {
                        app.status(format!("Data Recovery can't cover {title}: it is too large. Save it to keep your changes"));
                    }
                    Ok(Value::Null)
                }
                (Ok(r), _) => {
                    app.recovery.uncovered.remove(&uid);
                    done.finish(&mut app.session);
                    if show {
                        app.status(format!("Saved recovery data for {title}"));
                    }
                    Ok(r)
                }
                (Err(e), Some(at)) => {
                    app.recovery.uncovered.insert(uid, format!("Data Recovery can't write its copy: {e}"));
                    copy_failed(app, &title, &at, &e, show);
                    Ok(Value::Null)
                }
                // A store the host installed has no folder to name: the job's own line.
                (Err(e), None) => {
                    app.recovery.uncovered.insert(uid, format!("Data Recovery can't write its copy: {e}"));
                    let line = format!("{saving} failed: {e}");
                    log::warn!("lantern-vector: {line}");
                    if show {
                        app.status(line);
                    }
                    Ok(Value::Null)
                }
            }
        };
        // Its own store, not the file writer: this only decides whether it runs on the worker.
        if let Err(e) = background::run(app, true, label, Some(uid), work, then) {
            failed(app, place.as_ref(), &e);
        }
        started += 1;
    }
    started
}

/// Report a recovery round that couldn't start (error `e`) in the status bar and the log, with
/// the recovery folder in use (`place`, from [`recovery::folder`]) and whether the preference or
/// the app set it.
fn failed(app: &mut LanternVectorApp, place: Option<&(String, bool)>, e: &str) {
    app.recovery.stopped = Some(format!("Data Recovery can't write copies: {e}"));
    match place {
        Some((folder, true)) => app.status(format!(
            "Couldn't save recovery data: {e}. Copies go to {folder}, the folder set in Preferences; to use another folder, set Preferences → File Handling → Data Recovery → Folder (recoveryFolder)"
        )),
        Some((folder, false)) => app.status(format!(
            "Couldn't save recovery data: {e}. Copies go to {folder}, the default recovery folder; to use another folder, set Preferences → File Handling → Data Recovery → Folder (recoveryFolder)"
        )),
        None => app.status(format!("Couldn't save recovery data: {e}")),
    }
    if let Some((folder, _)) = place {
        named(app, folder);
    }
    log::warn!("lantern-vector: {}", app.ui.status);
}

/// [`failed`] for the copy of document `title` that couldn't be written to folder `place`, shown
/// in the status bar only when `show` holds. The log always has it, and the folder is recorded
/// in [`Timer::named`] either way.
fn copy_failed(app: &mut LanternVectorApp, title: &str, place: &(String, bool), e: &str, show: bool) {
    let line = match place {
        (folder, true) => format!(
            "Couldn't save recovery data for {title}: {e}. Copies go to {folder}, the folder set in Preferences; to use another folder, set Preferences → File Handling → Data Recovery → Folder (recoveryFolder)"
        ),
        (folder, false) => format!(
            "Couldn't save recovery data for {title}: {e}. Copies go to {folder}, the default recovery folder; to use another folder, set Preferences → File Handling → Data Recovery → Folder (recoveryFolder)"
        ),
    };
    named(app, &place.0);
    log::warn!("lantern-vector: {line}");
    if show {
        app.status(line);
    }
}

/// Record that the status text named recovery folder `folder` ([`Timer::named`]).
fn named(app: &mut LanternVectorApp, folder: &str) {
    let named = &mut app.recovery.named;
    named.retain(|f| f != folder);
    named.push(folder.to_string());
    if named.len() > NAMED {
        named.remove(0);
    }
}

/// Answers for the copy the open dialog asks about (`Timer::offered[0]`): Recover restores it, Discard deletes
/// it, and Escape or the close action keeps it and every later copy for the next launch. The next copy is asked
/// about after each answer, and [`finish`] reports once none is left.
fn answered(app: &mut LanternVectorApp, answer: DialogResult<RecoveryChoice>) {
    if app.recovery.offered.is_empty() {
        return;
    }
    let copy = app.recovery.offered.remove(0);
    let discard = match answer {
        DialogResult::Ok(RecoveryChoice { answer: RecoveryAnswer::Recover, .. }) => false,
        DialogResult::Ok(RecoveryChoice { answer: RecoveryAnswer::Discard, .. }) => true,
        _ => {
            app.recovery.offered.clear();
            return finish(app);
        }
    };
    if !discard {
        restore(app, copy["file"].as_str().unwrap_or_default());
        return;
    }
    match app.run("file.recovery.discard", json!({ "file": copy["file"] })) {
        Ok(r) => {
            app.recovery.discarded += r["discarded"].as_array().map_or(0, Vec::len);
        }
        Err(e) => app.recovery.errors.push(e),
    }
    next_copy(app);
}

fn restore(app: &mut LanternVectorApp, file: &str) {
    let job = match RestoreJob::prepare(&mut app.session, file) {
        Ok(job) => job,
        Err(e) => {
            app.recovery.errors.push(e.to_string());
            return next_copy(app);
        }
    };
    let progress = Progress::new();
    let worker_progress = progress.clone();
    let apply_progress = progress.clone();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let work = move |_: Writer| {
        if !worker_progress.cancelled() {
            let copy = lantern_vector_engine::cmd::fileio::progress::scope(&worker_progress, || job.read()).map_err(|e| e.to_string())?;
            if !worker_progress.cancelled() {
                send.send(copy).map_err(|e| e.to_string())?;
            }
        }
        Ok(Value::Null)
    };
    let then = move |app: &mut LanternVectorApp, outcome: Result<Value, String>| {
        if apply_progress.cancelled() {
            app.recovery.restoring = false;
            app.recovery.offered.clear();
            finish(app);
            return Ok(Value::Null);
        }
        match outcome.and_then(|_| receive.try_recv().map_err(|e| e.to_string())) {
            Ok(copy) => {
                app.recovery.prepared = Some(copy);
                apply_prepared(app);
            }
            Err(e) => {
                app.recovery.restoring = false;
                app.recovery.errors.push(e);
                next_copy(app);
            }
        }
        Ok(Value::Null)
    };
    let label = crate::i18n::tr(app.ui_language(), "Recover Documents").to_string();
    app.recovery.restoring = true;
    if let Err(error) = background::run_with_progress(app, true, label, None, Some(progress), work, then) {
        app.recovery.restoring = false;
        app.recovery.errors.push(error);
        next_copy(app);
    }
}

fn apply_prepared(app: &mut LanternVectorApp) {
    if app.recovery.prepared.is_none()
        || !crate::opening::may_switch(app)
        || app.session.script_running()
        || app.session.plugin_calls_open()
        || crate::plugin_runs::holds_documents(app)
    {
        return;
    }
    let Some(copy) = app.recovery.prepared.take() else { return };
    app.recovery.restoring = false;
    match copy.finish(&mut app.session) {
        Ok(r) => {
            app.sync_views();
            let opened = restored_notes(app, &r);
            app.recovery.restored.push(opened);
        }
        Err(e) => app.recovery.errors.push(e.to_string()),
    }
    next_copy(app);
}

/// Is a copy being read, or decoded and waiting for the document to be installed? (Restoring takes more than one pass:
/// the copy is read first, and installed on the first pass at which the active document may change.)
pub(crate) fn restore_pending(app: &LanternVectorApp) -> bool {
    app.recovery.restoring || app.recovery.prepared.is_some()
}

fn next_copy(app: &mut LanternVectorApp) {
    if !ask(app) {
        finish(app);
    }
}

/// The status line after the last copy was answered.
///
/// After Recover the status bar shows how many documents were restored, followed by the first of the restored
/// documents' notes: for each document in the dialog's order, the lines about its linked files, then what reading
/// the copy left out, then its other warnings, each named with its document's title when more than one was
/// restored. Hovering the message lists them all. The questions about the documents' linked files are asked one
/// document at a time ([`ask_next`]). When a copy can't be restored, the status bar shows the error, and its hover
/// lists the count and the notes of the documents that were restored.
fn finish(app: &mut LanternVectorApp) {
    let (opened, errors, discarded) =
        (std::mem::take(&mut app.recovery.restored), std::mem::take(&mut app.recovery.errors), std::mem::take(&mut app.recovery.discarded));
    if opened.is_empty() && errors.is_empty() {
        if discarded > 0 {
            app.status(recovered_status(true, discarded));
        }
        return ask_next(app);
    }
    let summary = recovered_status(false, opened.len());
    let titled = opened.len() > 1;
    let restored = !opened.is_empty();
    let notes: Vec<String> = opened
        .into_iter()
        .flat_map(|(title, notes)| {
            notes.into_iter().map(move |n| if titled { crate::i18n::fmt("{path}: {e}", &[("path", &title), ("e", &n)]) } else { n })
        })
        .collect();
    if errors.is_empty() {
        let status = match notes.first() {
            Some(first) => crate::io::opened_after_notice(&summary, notes.len(), first),
            None => summary,
        };
        crate::io::show_with_notes(app, status, notes);
    } else {
        let e = errors.join("; ");
        if restored {
            crate::io::show_with_notes(app, e, std::iter::once(summary).chain(notes).collect());
        } else {
            app.status(e);
        }
    }
    ask_next(app);
}

/// Each pass: takes the answer of the Recover Documents dialog, then asks the linked-file questions that wait.
pub(crate) fn pump(app: &mut LanternVectorApp, _: &egui::Context) {
    // Taken before acting: answering runs commands, which must not run inside the host.
    let answer = app.dialogs().and_then(|d| d.with(|h| h.take::<RecoveryDialog>()));
    if let Some(answer) = answer {
        answered(app, answer);
    }
    apply_prepared(app);
    ask_next(app);
}

/// Enqueues the dialog for the first copy still to ask about → whether there was one and a window to show it.
fn ask(app: &LanternVectorApp) -> bool {
    let (Some(copy), Some(dialogs)) = (app.recovery.offered.first(), app.dialogs()) else { return false };
    // The store's clock stamped the copy: the page's on the web, where the document clock reads none.
    let now = recovery::store(&app.session).and_then(|store| store.now()).and_then(|t| u64::try_from(t).ok()).unwrap_or(0);
    let age = copy["saved"].as_u64().map_or(Duration::ZERO, |saved| Duration::from_secs(now.saturating_sub(saved)));
    let document = RecoveredDocument::new(copy["file"].as_str().unwrap_or_default(), copy["title"].as_str().unwrap_or_default(), age);
    dialogs.with(|h| h.enqueue(StartupStage::Recovery, RecoveryDialog::new(document)));
    true
}

/// A document Restore just opened (`file.recovery.restore`'s entry `r`, the current document) →
/// its title and notes ([`confirm`]). Its Missing Fonts dialog and the questions about its linked
/// files wait for their turn.
fn restored_notes(app: &mut LanternVectorApp, r: &Value) -> (String, Vec<String>) {
    crate::dialogs::missing_fonts::after_open(app, r);
    let (mut notes, missing, modified) = crate::dialogs::missing_links::questions(app, r);
    let uid = r["index"].as_u64().and_then(|i| usize::try_from(i).ok()).and_then(|i| app.session.documents().get(i)).map(|st| st.uid);
    if let Some(uid) = uid.filter(|_| !missing.is_empty() || !modified.is_empty()) {
        app.recovery.links.push(LinkQuestions { uid, missing, modified });
    }
    notes.extend(crate::io::open_notes(app, r));
    (r["title"].as_str().unwrap_or_default().to_string(), notes)
}

/// With no dialog open and no copy left to ask about: the questions about the linked files of the next restored
/// document that is still open, with that document made the current one (the answers change it).
pub(crate) fn ask_next(app: &mut LanternVectorApp) {
    while !app.recovery.restoring && app.recovery.offered.is_empty() && !app.any_dialog_open() && !app.recovery.links.is_empty() {
        let q = app.recovery.links.remove(0);
        let Some(i) = app.session.documents().iter().position(|st| st.uid == q.uid) else { continue };
        crate::chrome::show_document(app, i);
        crate::dialogs::missing_links::ask_next(app, q.missing, q.modified, Vec::new());
    }
}

/// The status bar's line for `n` recovered documents discarded or restored.
pub(crate) fn recovered_status(discarded: bool, n: usize) -> String {
    let (one, other) = if discarded {
        ("Discarded {n} recovered document", "Discarded {n} recovered documents")
    } else {
        ("Restored {n} recovered document: save it to keep it", "Restored {n} recovered documents: save them to keep them")
    };
    crate::i18n::msg_n(n as u64, one, other, &[])
}
