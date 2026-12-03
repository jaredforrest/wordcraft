//! File dialogs (Open, Save As, Export, Insert/Change Picture) that don't freeze the window (#94).
//!
//! A host with [`Services::file_dialog`](crate::Services::file_dialog) shows the native dialog
//! without blocking the UI thread and sends the answer back later; [`WordApp::logic`] picks it up
//! on a later frame and finishes what the dialog was for (open the file, save and carry on with a
//! pending New/Open/Close, export, insert the picture). A host with only the blocking
//! `pick_open` / `pick_save` gets the same follow-up straight away. One dialog at a time: asking
//! for another while one is open does nothing.

use std::sync::mpsc::{Receiver, TryRecvError};

use serde_json::{Value, json};

use crate::WordApp;

/// A file dialog the app asks the host to show ([`Services::file_dialog`](crate::Services::file_dialog)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileDialogRequest {
    /// Pick a file to open; `purpose` says what for (`document`, `picture`, `recipients`), as for
    /// `pick_open`.
    Open { purpose: String },
    /// Pick a path to save to, given a suggested file name.
    Save { name: String },
}

/// What to do with the path picked in a dialog.
pub(crate) enum AfterPick {
    /// Open the picked document.
    OpenDocument,
    /// Insert the picked picture, or replace the pending Change Picture target.
    Picture,
    /// Save the document there, then carry on.
    SaveAs(AfterSave),
    /// Save a copy there in this format (`pdf`, `docx`, `png`…).
    Export { ext: String },
    /// Load the picked CSV/TSV/text file as the mail-merge recipients (#240).
    Recipients,
}

/// What to do once Save As has written the document.
pub(crate) enum AfterSave {
    Nothing,
    /// The AutoSave switch asked for the save: turn AutoSave on.
    AutoSave,
    /// "Save changes?" answered Save: run the command it held back (New, Open, Close…), as long as
    /// the document is safely written and is still the one the prompt asked about.
    Continue {
        then: String,
        params: Value,
        document: u64,
    },
}

/// A dialog the host is showing; the answer arrives on `rx` (`None`: cancelled).
pub(crate) struct PendingDialog {
    rx: Receiver<Option<String>>,
    after: AfterPick,
    owner: DialogOwner,
}

#[cfg(not(target_arch = "wasm32"))]
type ConfirmedOutput = wordcraft_engine::CapturedOutput;
#[cfg(target_arch = "wasm32")]
type ConfirmedOutput = ();

pub(crate) struct PendingConversion {
    request: u64,
    owner: DialogOwner,
    after: AfterPick,
    picked: Option<String>,
    output: Option<ConfirmedOutput>,
}

fn lossy_format(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let extension = lower.rsplit('.').next().unwrap_or("");
    matches!(extension, "odt" | "rtf" | "html" | "htm" | "xhtml" | "md" | "markdown" | "tex" | "latex" | "ltx" | "txt" | "text" | "pdf" | "png")
}

/// The document and operation context that requested a native chooser.
/// A late host answer must never act on whichever document is current later.
struct DialogOwner {
    document: u64,
    revision: u64,
    dirty: bool,
    password: Option<wordcraft_engine::Password>,
    path: Option<std::path::PathBuf>,
    picture: Option<PictureOwner>,
    recipients: Option<Value>,
}

#[derive(PartialEq)]
struct PictureOwner {
    selection: wordcraft_engine::Selection,
    additional: Vec<wordcraft_doc::Pos>,
    column: Option<wordcraft_engine::ColumnBlock>,
    column_mode: bool,
    pending: Option<wordcraft_doc::props::CharProps>,
    target: Option<String>,
}
impl PictureOwner {
    fn capture(app: &WordApp) -> Self {
        Self {
            selection: app.session.sel.clone(),
            additional: app.session.also_selected.clone(),
            column: app.session.column.clone(),
            column_mode: app.session.column_mode,
            pending: app.session.pending.clone(),
            target: app.change_picture_target.clone(),
        }
    }
}

impl DialogOwner {
    fn recipients(app: &WordApp) -> Value {
        let m = &app.session.merge;
        json!([m.kind, m.headers, m.rows, m.preview, m.record, m.highlight])
    }

    fn capture(app: &WordApp, after: &AfterPick) -> Self {
        Self {
            document: app.session.document_id(),
            revision: app.session.rev(),
            dirty: app.session.dirty,
            password: app.session.password.clone(),
            path: app.session.path.clone(),
            picture: matches!(after, AfterPick::Picture).then(|| PictureOwner::capture(app)),
            recipients: matches!(after, AfterPick::Recipients).then(|| Self::recipients(app)),
        }
    }

    fn matches(&self, app: &WordApp, after: &AfterPick) -> bool {
        self.document == app.session.document_id()
            && self.revision == app.session.rev()
            && self.dirty == app.session.dirty
            && self.password == app.session.password
            && self.path == app.session.path
            && self.picture.as_ref().is_none_or(|state| state == &PictureOwner::capture(app))
            && self.recipients.as_ref().is_none_or(|state| state == &Self::recipients(app))
            && match after {
                AfterPick::SaveAs(AfterSave::Continue { document, .. }) => *document == self.document,
                _ => true,
            }
    }
}

/// How asking for a file went.
pub(crate) enum Asked {
    /// Another file dialog is still open; nothing happened.
    Busy,
    /// The host shows the dialog; the answer is handled on a later frame.
    Pending,
    /// The host answered straight away and the follow-up ran.
    Done(Result<Value, String>),
}

impl WordApp {
    /// Whether a file dialog is open (its answer hasn't arrived yet).
    pub fn file_dialog_open(&self) -> bool {
        self.file_dialog.is_some()
    }

    /// Ask the host for a file and do `after` with the answer: now for a blocking dialog, on a
    /// later frame for an asynchronous one. Ignored while another dialog is open.
    pub(crate) fn ask_file(&mut self, req: FileDialogRequest, after: AfterPick) -> Asked {
        if self.file_dialog.is_some() || self.conversion.is_some() {
            log::debug!("file dialog already open; ignoring {req:?}");
            self.status(tl!("A file dialog is already open."));
            return Asked::Busy;
        }
        let owner = DialogOwner::capture(self, &after);
        if let Some(show) = &self.services.file_dialog {
            let rx = show(req);
            self.file_dialog = Some(PendingDialog { rx, after, owner });
            // A host that answered at once (or failed to show anything) is handled right away.
            return self.poll_file_dialog().map_or(Asked::Pending, Asked::Done);
        }
        let picked = match &req {
            FileDialogRequest::Open { purpose } => self.services.pick_open.as_ref().and_then(|f| f(purpose)),
            FileDialogRequest::Save { name } => self.services.pick_save.as_ref().and_then(|f| f(name)),
        };
        Asked::Done(self.finish_owned_pick(owner, after, picked))
    }

    /// Pick up the answer of an open file dialog, if it has arrived (every frame, from `logic`),
    /// and finish what it was for. `None` while there is nothing to finish.
    pub(crate) fn poll_file_dialog(&mut self) -> Option<Result<Value, String>> {
        let picked = match self.file_dialog.as_ref().map(|d| d.rx.try_recv()) {
            None | Some(Err(TryRecvError::Empty)) => return None,
            Some(Ok(picked)) => picked,
            // The host dropped the dialog without an answer: as good as cancelled.
            Some(Err(TryRecvError::Disconnected)) => None,
        };
        let d = self.file_dialog.take()?;
        Some(self.finish_owned_pick(d.owner, d.after, picked))
    }

    fn finish_owned_pick(&mut self, owner: DialogOwner, after: AfterPick, picked: Option<String>) -> Result<Value, String> {
        if !owner.matches(self, &after) {
            // Do not even clear operation-local state: it may now belong to a newer intent.
            if picked.is_none() {
                return Ok(json!({"cancelled": true}));
            }
            let message = "The document changed while choosing a file. Please reopen the operation.";
            self.status(message.to_string());
            self.ui.backstage = false;
            return Err(message.to_string());
        }
        let result = self.finish_pick(after, picked);
        if let Err(error) = &result {
            self.ui.backstage = false;
            self.status(error.clone());
        }
        result
    }

    /// Do what the dialog was for with the picked path (`None`: the user cancelled).
    fn finish_pick(&mut self, after: AfterPick, picked: Option<String>) -> Result<Value, String> {
        if matches!(after, AfterPick::SaveAs(_)) && picked.as_deref().is_some_and(|path| self.conversion_required(path)) {
            return self.begin_conversion(after, picked);
        }
        self.finish_pick_confirmed(after, picked, None)
    }
    fn finish_pick_confirmed(&mut self, after: AfterPick, picked: Option<String>, output: Option<ConfirmedOutput>) -> Result<Value, String> {
        match after {
            AfterPick::OpenDocument => {
                let Some(path) = picked else { return Ok(json!({"cancelled": true})) };
                let r = self.run("file.open", json!({"path": path}));
                self.ui.backstage = false;
                r
            }
            AfterPick::Picture => {
                let Some(path) = picked else {
                    self.change_picture_target = None;
                    return Ok(json!({"cancelled": true}));
                };
                self.insert_or_change_picture(json!({"path": path}))
            }
            AfterPick::Recipients => {
                let Some(path) = picked else { return Ok(json!({"cancelled": true})) };
                self.load_recipients(json!({"path": path}))
            }
            AfterPick::Export { ext } => {
                let Some(path) = picked else { return Ok(json!({"cancelled": true})) };
                let actual = std::path::Path::new(&path).extension().and_then(|value| value.to_str()).unwrap_or("");
                if !actual.eq_ignore_ascii_case(&ext) {
                    return Err(format!("The selected filename must end in .{ext} for this export. Choose the matching export format to convert the document."));
                }
                let r = if ext == "png" { self.run("file.exportPng", json!({"path": path})) } else { self.run("file.exportCopy", json!({"path": path})) };
                if r.is_ok() {
                    self.status(crate::i18n::fmt(tl!("Exported {path}"), &[("path", &path)]));
                }
                r
            }
            AfterPick::SaveAs(after) => {
                let saved = picked.is_some_and(|path| {
                    #[cfg(not(target_arch = "wasm32"))]
                    let result = match output { Some(output) => self.save_confirmed(output), None => self.run("file.save", json!({"path": path})) };
                    #[cfg(target_arch = "wasm32")]
                    let result = { let _ = output; self.run("file.save", json!({"path": path})) };
                    result.inspect_err(|_| self.ui.backstage = false).is_ok_and(|v| v.get("saved").and_then(Value::as_bool) == Some(true))
                });
                match after {
                    AfterSave::Nothing => Ok(json!({"saved": saved})),
                    AfterSave::AutoSave => {
                        if saved {
                            self.autosave = true;
                        }
                        Ok(json!({"saved": saved}))
                    }
                    AfterSave::Continue { then, params, document } => {
                        if !self.safely_saved(saved) || document != self.session.document_id() {
                            return Ok(json!({"done": false}));
                        }
                        self.execute_user(&then, params).map(|r| json!({"done": true, "result": r}))
                    }
                }
            }
        }
    }

    /// Ask where to save, then save there (File › Save As).
    pub fn save_as_dialog(&mut self) {
        let _ = self.save_as(AfterSave::Nothing);
    }

    /// Ask where to save, save there, then do `after`.
    pub(crate) fn save_as(&mut self, after: AfterSave) -> Asked {
        let name = self.default_save_name();
        self.ask_file(FileDialogRequest::Save { name }, AfterPick::SaveAs(after))
    }

    /// File › Export: ask where to save a copy in this format, then write it.
    pub(crate) fn export_dialog(&mut self, ext: &str) {
        if self.conversion_required(&format!("document.{ext}")) {
            if let Err(error) = self.begin_conversion(AfterPick::Export { ext: ext.to_string() }, None) { self.ui.backstage = false; self.status(error); }
        }
        else { let _ = self.pick_export_copy(ext); }
    }
    fn pick_export_copy(&mut self, ext: &str) -> Asked {
        let name = format!("{}.{ext}", self.title_stem());
        self.ask_file(FileDialogRequest::Save { name }, AfterPick::Export { ext: ext.to_string() })
    }
    fn conversion_required(&self, name: &str) -> bool {
        lossy_format(name) || (self.session.password.is_some() && !wordcraft_engine::io::can_encrypt(name))
    }
    fn begin_conversion(&mut self, after: AfterPick, picked: Option<String>) -> Result<Value, String> {
        if self.file_dialog.is_some() || self.conversion.is_some() || self.dialog.is_some() { return Err("Another file operation or decision is already open".into()); }
        let request = self.conversion_serial.checked_add(1).ok_or("No conversion request identity remains")?;
        let (format, copy) = match &after {
            AfterPick::Export { ext } => (ext.clone(), true),
            AfterPick::SaveAs(_) => (picked.as_deref().ok_or("A selected output is required")?.rsplit('.').next().unwrap_or("").to_string(), false),
            _ => return Err("This operation is not a conversion".into()),
        };
        #[cfg(not(target_arch = "wasm32"))]
        let output = if !copy && self.services.download.is_none() {
            Some(wordcraft_engine::capture_output(std::path::Path::new(picked.as_deref().ok_or("A selected output is required")?))?)
        } else { None };
        #[cfg(target_arch = "wasm32")]
        let output = {
            if !copy && self.services.download.is_none() { return Err("Confirmed filesystem output is unavailable".into()); }
            None
        };
        let owner = DialogOwner::capture(self, &after);
        self.conversion_serial = request;
        let output_name = picked.as_deref().map(str::to_string).unwrap_or_else(|| format!("document.{format}"));
        let loses_password = self.session.password.is_some() && !wordcraft_engine::io::can_encrypt(&output_name);
        self.conversion = Some(PendingConversion { request, owner, after, picked, output });
        self.dialog = Some(crate::dialogs::Dialog::FormatLoss { request, format: format.to_ascii_uppercase(), copy, loses_password });
        self.ui.backstage = false;
        self.canvas.focused = false;
        Ok(json!({"pending": "formatLoss"}))
    }
    pub(crate) fn answer_conversion(&mut self, request: u64, confirm: bool) -> Result<Value, String> {
        if self.conversion.as_ref().is_none_or(|value| value.request != request) { return Err("The conversion request is no longer current".into()); }
        let pending = self.conversion.take().ok_or("The conversion request is unavailable")?;
        if matches!(self.dialog.as_ref(), Some(crate::dialogs::Dialog::FormatLoss { request: current, .. }) if *current == request) { self.dialog = None; }
        if !confirm { return Ok(json!({"cancelled": true})); }
        if !pending.owner.matches(self, &pending.after) {
            let message = "The document changed while confirming conversion. Please reopen the operation.";
            self.ui.backstage = false; self.status(message); return Err(message.into());
        }
        if let AfterPick::Export { ext } = &pending.after {
            return match self.pick_export_copy(ext) { Asked::Done(result) => result, Asked::Pending => Ok(json!({"pending": "export"})), Asked::Busy => Err("Another file dialog is open".into()) };
        }
        self.finish_pick_confirmed(pending.after, pending.picked, pending.output)
    }
    pub(crate) fn poll_conversion(&mut self) {
        let Some(pending) = &self.conversion else { return };
        let attached = matches!(self.dialog.as_ref(), Some(crate::dialogs::Dialog::FormatLoss { request, .. }) if *request == pending.request);
        let valid = pending.owner.matches(self, &pending.after);
        if !attached { self.conversion = None; }
        else if !valid {
            self.conversion = None; self.dialog = None; self.ui.backstage = false; self.canvas.want_focus = true;
            self.status("The document changed while confirming conversion. Please reopen the operation.");
        }
    }

    pub(crate) fn open_dialog(&mut self) {
        if let Some(f) = &self.services.open_async {
            f("document");
            return;
        }
        let _ = self.ask_file(FileDialogRequest::Open { purpose: "document".into() }, AfterPick::OpenDocument);
    }

    pub(crate) fn pick_picture(&mut self) {
        if let Some(f) = &self.services.open_async {
            f("picture");
            return;
        }
        let _ = self.ask_file(FileDialogRequest::Open { purpose: "picture".into() }, AfterPick::Picture);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::mpsc::{Sender, channel};

    use super::*;
    use crate::Services;
    use wordcraft_engine::Session;

    const UNSAVED: &str = "My unsaved novel chapter";

    /// Dialogs the fake host was asked to show, each with the channel its answer goes through.
    type Shown = Rc<RefCell<Vec<(FileDialogRequest, Sender<Option<String>>)>>>;

    /// An app whose host shows dialogs asynchronously: nothing is answered until the test does.
    fn async_app() -> (WordApp, Shown) {
        let shown: Shown = Rc::default();
        let log = shown.clone();
        let services = Services {
            file_dialog: Some(Box::new(move |req| {
                let (tx, rx) = channel();
                log.borrow_mut().push((req, tx));
                rx
            })),
            ..Default::default()
        };
        (WordApp::new(Session::new(wordcraft_doc::Document::new()), services), shown)
    }

    /// Answer the dialog the host is showing (the last one asked for).
    fn answer(shown: &Shown, picked: Option<&str>) {
        let (_, tx) = shown.borrow_mut().pop().unwrap();
        tx.send(picked.map(str::to_string)).unwrap();
    }

    fn typed(a: &mut WordApp) {
        a.run("text.insert", json!({"text": UNSAVED})).unwrap();
        assert!(a.session.dirty);
    }

    fn body_text(a: &WordApp) -> String {
        a.session.doc.plain_text(wordcraft_doc::StoryRef::Body)
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wordcraft-ui-dialogs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn saved_text(path: &std::path::Path) -> String {
        wordcraft_engine::io::open_path(path).unwrap().plain_text(wordcraft_doc::StoryRef::Body)
    }

    /// Save As returns at once (the UI keeps running); the frame loop saves once the answer arrives.
    #[test]
    fn save_as_answer_arriving_later_is_saved() {
        let dir = scratch("later");
        let path = dir.join("novel.docx");
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.save_as_dialog();
        assert!(a.file_dialog_open());
        assert_eq!(shown.borrow()[0].0, FileDialogRequest::Save { name: "Document1.docx".into() });
        let ctx = egui::Context::default();
        let frame = |a: &mut WordApp| ctx.run_ui(egui::RawInput::default(), |ui| a.logic(ui.ctx())).drop_without_applying_deltas();
        frame(&mut a);
        assert!(a.session.dirty, "nothing saved before the user answers");
        answer(&shown, Some(&path.to_string_lossy()));
        frame(&mut a);
        assert!(!a.file_dialog_open());
        assert!(!a.session.dirty);
        assert!(saved_text(&path).contains(UNSAVED));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// While a dialog is open, more Save As / Open / Export / Picture clicks don't open a second one.
    #[test]
    fn a_second_dialog_while_one_is_open_is_ignored() {
        let (mut a, shown) = async_app();
        a.save_as_dialog();
        a.save_as_dialog();
        a.open_dialog();
        a.export_dialog("pdf");
        a.pick_picture();
        assert_eq!(shown.borrow().len(), 1, "only the first dialog was shown");
        answer(&shown, None);
        a.poll_file_dialog();
        assert!(!a.file_dialog_open());
        a.open_dialog();
        assert_eq!(shown.borrow().len(), 1, "a new dialog once the first was answered");
        assert_eq!(shown.borrow()[0].0, FileDialogRequest::Open { purpose: "document".into() });
    }

    /// "Save changes?" → Save on a new document: the held-back Close runs only once the later
    /// Save As has actually saved; a cancelled Save As cancels the held-back New.
    #[test]
    fn save_changes_waits_for_the_save_as_answer() {
        let dir = scratch("prompt");
        let path = dir.join("novel.docx");
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.run("file.new", json!({})).unwrap();
        a.run("ui.saveChanges", json!({"answer": "save"})).unwrap();
        answer(&shown, None);
        a.poll_file_dialog();
        assert!(body_text(&a).contains(UNSAVED), "cancelled Save As keeps the document");
        assert!(a.session.dirty);

        a.run("file.close", json!({})).unwrap();
        let r = a.run("ui.saveChanges", json!({"answer": "save"})).unwrap();
        assert_eq!(r["pending"], "saveAs");
        a.poll_file_dialog();
        assert!(!a.quit_requested, "nothing closes before the save");
        answer(&shown, Some(&path.to_string_lossy()));
        a.poll_file_dialog();
        assert!(a.quit_requested, "closed once saved");
        assert!(saved_text(&path).contains(UNSAVED));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Desktop (#240 on #94): Use an Existing List… asks the host's file dialog for a recipient
    /// list and, once the answer arrives, loads it as the mail-merge recipients, not as a document.
    #[test]
    fn a_recipient_list_picked_later_loads_recipients() {
        let dir = scratch("recipients");
        let csv = dir.join("people.csv");
        std::fs::write(&csv, "First Name,City\nAda,London\nAlan,Wilmslow\n").unwrap();
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.run("ui.openRecipientList", json!({})).unwrap();
        assert_eq!(shown.borrow()[0].0, FileDialogRequest::Open { purpose: "recipients".into() });
        assert!(a.file_dialog_open());
        answer(&shown, Some(&csv.to_string_lossy()));
        a.poll_file_dialog().unwrap().unwrap();
        assert_eq!(a.session.merge.headers, vec!["First Name", "City"]);
        assert_eq!(a.session.merge.rows.len(), 2);
        assert!(body_text(&a).contains(UNSAVED), "the document stays open");
        // Cancelling loads nothing.
        a.run("ui.openRecipientList", json!({})).unwrap();
        answer(&shown, None);
        assert_eq!(a.poll_file_dialog().unwrap().unwrap(), json!({"cancelled": true}));
        assert_eq!(a.session.merge.rows.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chooser_owner_rejects_replaced_document_before_save() {
        let dir = scratch("owner-replaced");
        let path = dir.join("refused.docx");
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.save_as_dialog();
        a.execute("file.new", json!({})).unwrap();
        a.execute("text.insert", json!({"text": "replacement remains unsaved"})).unwrap();
        let before = body_text(&a);
        let identity = a.session.document_id();
        answer(&shown, Some(&path.to_string_lossy()));
        assert!(a.poll_file_dialog().unwrap().unwrap_err().contains("document changed"));
        assert_eq!(body_text(&a), before);
        assert_eq!(a.session.document_id(), identity);
        assert!(a.session.dirty);
        assert!(a.session.path.is_none());
        assert!(!path.exists());
        assert!(!a.file_dialog_open());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chooser_owner_rejects_same_document_edits_and_exports() {
        let dir = scratch("owner-revision");
        for export in [false, true] {
            let path = dir.join(if export { "refused-export.docx" } else { "refused-save.docx" });
            let (mut a, shown) = async_app();
            typed(&mut a);
            a.ui.backstage = true;
            if export { a.export_dialog("docx"); } else { a.save_as_dialog(); }
            a.execute("text.insert", json!({"text": "newer edits"})).unwrap();
            let before = body_text(&a);
            answer(&shown, Some(&path.to_string_lossy()));
            assert!(a.poll_file_dialog().unwrap().is_err());
            assert!(!a.ui.backstage, "the refusal status is visible outside Backstage");
            assert_eq!(body_text(&a), before);
            assert!(a.session.dirty);
            assert!(a.session.path.is_none());
            assert!(!path.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chooser_owner_rejects_open_without_prompting_replacement() {
        let (mut a, shown) = async_app();
        a.open_dialog();
        a.execute("file.new", json!({})).unwrap();
        typed(&mut a);
        let before = body_text(&a);
        answer(&shown, Some("/not-opened.docx"));
        assert!(a.poll_file_dialog().unwrap().is_err());
        assert!(a.dialog.is_none(), "no save-changes prompt for a different document");
        assert_eq!(body_text(&a), before);
        assert!(a.session.dirty);
    }

    #[test]
    fn chooser_owner_checks_picture_selection_and_preserves_new_cancel_intent() {
        let dir = scratch("owner-picture");
        let image_path = dir.join("valid.png");
        image::RgbaImage::from_pixel(2, 2, image::Rgba([200, 30, 60, 255])).save(&image_path).unwrap();
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.pick_picture();
        a.session.sel.focus.off = 0;
        answer(&shown, Some(&image_path.to_string_lossy()));
        assert!(a.poll_file_dialog().unwrap().unwrap_err().contains("document changed"));
        assert!(body_text(&a).contains(UNSAVED));
        assert_eq!(a.session.run("arrange.selectionPane", &json!({})).unwrap().as_array().unwrap().len(), 0);
        a.pick_picture();
        let revision = a.session.rev();
        a.session.column_mode = true;
        assert_eq!(a.session.rev(), revision);
        answer(&shown, Some(&image_path.to_string_lossy()));
        assert!(a.poll_file_dialog().unwrap().unwrap_err().contains("document changed"));
        assert_eq!(a.session.run("arrange.selectionPane", &json!({})).unwrap().as_array().unwrap().len(), 0);
        a.change_picture_target = Some("old-target".into());
        a.pick_picture();
        a.change_picture_target = Some("new-target".into());
        answer(&shown, None);
        assert_eq!(a.poll_file_dialog().unwrap().unwrap(), json!({"cancelled": true}));
        assert_eq!(a.change_picture_target.as_deref(), Some("new-target"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chooser_owner_rejects_replaced_recipients_without_document_edit() {
        let dir = scratch("owner-recipient");
        let csv = dir.join("valid.csv");
        std::fs::write(&csv, "Old\nobsolete recipients\n").unwrap();
        let (mut a, shown) = async_app();
        a.run("ui.openRecipientList", json!({})).unwrap();
        let rev = a.session.rev();
        a.session.merge.headers = vec!["New".into()];
        a.session.merge.rows = vec![vec!["newer recipients".into()]];
        assert_eq!(a.session.rev(), rev);
        answer(&shown, Some(&csv.to_string_lossy()));
        assert!(a.poll_file_dialog().unwrap().unwrap_err().contains("document changed"));
        assert_eq!(a.session.merge.rows, vec![vec!["newer recipients".to_string()]]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chooser_owner_checks_continuation_identity_before_any_write() {
        let dir = scratch("owner-continuation");
        let path = dir.join("refused.docx");
        let (mut a, shown) = async_app();
        typed(&mut a);
        let old = a.session.document_id();
        a.execute("file.new", json!({})).unwrap();
        typed(&mut a);
        a.save_as(AfterSave::Continue { then: "file.close".into(), params: json!({}), document: old });
        answer(&shown, Some(&path.to_string_lossy()));
        assert!(a.poll_file_dialog().unwrap().is_err());
        assert!(!path.exists());
        assert!(!a.quit_requested);
        assert!(a.session.dirty);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chooser_owner_rejects_changed_encryption_without_document_revision() {
        let dir = scratch("owner-encryption");
        let path = dir.join("refused.docx");
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.save_as_dialog();
        let revision = a.session.rev();
        a.execute("file.encrypt", json!({"password": "Synthetic test fixture only"})).unwrap();
        assert_eq!(a.session.rev(), revision);
        answer(&shown, Some(&path.to_string_lossy()));
        assert!(a.poll_file_dialog().unwrap().unwrap_err().contains("document changed"));
        assert!(!path.exists());
        assert!(a.session.password.is_some());
        assert!(a.session.dirty);
        assert!(body_text(&a).contains(UNSAVED));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn chooser_owner_save_failure_exposes_status_and_keeps_document_unsaved() {
        let dir = scratch("owner-save-failure");
        let path = dir.join("missing-parent").join("not-saved.docx");
        let (mut a, shown) = async_app();
        typed(&mut a);
        a.ui.backstage = true;
        a.save_as_dialog();
        answer(&shown, Some(&path.to_string_lossy()));
        assert_eq!(a.poll_file_dialog().unwrap().unwrap(), json!({"saved": false}));
        assert!(!a.ui.backstage);
        assert!(a.status_msg.as_ref().is_some_and(|(message, _)| !message.is_empty()));
        assert!(!path.exists());
        assert!(a.session.path.is_none());
        assert!(a.session.dirty);
        assert!(body_text(&a).contains(UNSAVED));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn conversion_request(app:&WordApp)->u64 { match app.dialog.as_ref() { Some(crate::dialogs::Dialog::FormatLoss { request, .. })=>*request,_=>panic!("Expected conversion decision") } }
    fn conversion_facts(app:&WordApp)->Value { json!({"document":&app.session.doc,"path":&app.session.path,"dirty":app.session.dirty,"selection":&app.session.sel,"identity":app.session.document_id(),"revision":app.session.rev()}) }
    #[test]
    fn copy_confirmation_native_copy_preserves_the_working_document() {
        let dir=scratch("copy-state");let target=dir.join("copy.docx");let(mut a,shown)=async_app();typed(&mut a);let before=conversion_facts(&a);
        a.export_dialog("docx");answer(&shown,Some(&target.to_string_lossy()));a.poll_file_dialog().unwrap().unwrap();assert_eq!(conversion_facts(&a),before);assert!(saved_text(&target).contains(UNSAVED));std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_export_suffix_mismatch_never_writes_or_changes_the_document() {
        let dir=scratch("copy-suffix");
        for (requested, chosen) in [("docx","copy.odt"),("docx","copy.rtf"),("png","copy.odt"),("odt","copy.rtf")] {
            let target=dir.join(chosen);std::fs::write(&target,b"Existing selected output").unwrap();
            let(mut a,shown)=async_app();typed(&mut a);let before=conversion_facts(&a);
            a.export_dialog(requested);if lossy_format(requested) { let request=conversion_request(&a);a.answer_conversion(request,true).unwrap(); }
            answer(&shown,Some(&target.to_string_lossy()));assert!(a.poll_file_dialog().unwrap().is_err());
            assert_eq!(std::fs::read(&target).unwrap(),b"Existing selected output");assert_eq!(conversion_facts(&a),before);
            assert!(a.status_msg.as_ref().is_some_and(|(message,_)|message.contains("selected filename must end")));
        }
        let target=dir.join("copy.DOCX");let(mut a,shown)=async_app();typed(&mut a);a.export_dialog("docx");answer(&shown,Some(&target.to_string_lossy()));a.poll_file_dialog().unwrap().unwrap();assert!(saved_text(&target).contains(UNSAVED));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_loss_warning_cancel_never_starts_a_picker_or_exposes_owner_facts() {
        for ext in ["odt","rtf","html","htm","xhtml","md","markdown","tex","latex","ltx","txt","text","pdf","png","json"] {
            let(mut a,shown)=async_app();typed(&mut a);a.execute("file.encrypt",json!({"password":"Synthetic private owner"})).unwrap();let before=conversion_facts(&a);let password=a.session.password.clone();
            a.export_dialog(ext);let request=conversion_request(&a);assert!(shown.borrow().is_empty());assert!(matches!(a.dialog,Some(crate::dialogs::Dialog::FormatLoss { loses_password:true,.. })));let serialized=serde_json::to_string(&a.dialog).unwrap();assert!(!serialized.contains("Synthetic private owner")&&!serialized.contains(UNSAVED));a.answer_conversion(request,false).unwrap();assert!(shown.borrow().is_empty());assert!(a.conversion.is_none());assert_eq!(conversion_facts(&a),before);assert_eq!(a.session.password,password);
        }
    }
    #[test]
    fn copy_confirmation_protected_json_save_as_requires_explicit_decision() {
        let dir=scratch("protected-json-consent");let target=dir.join("copy.json");let(mut a,shown)=async_app();typed(&mut a);a.execute("file.encrypt",json!({"password":"Synthetic private owner"})).unwrap();let before=conversion_facts(&a);
        a.save_as_dialog();answer(&shown,Some(&target.to_string_lossy()));assert_eq!(a.poll_file_dialog().unwrap().unwrap()["pending"],"formatLoss");assert!(matches!(a.dialog,Some(crate::dialogs::Dialog::FormatLoss { loses_password:true,.. })));let request=conversion_request(&a);a.answer_conversion(request,false).unwrap();assert_eq!(conversion_facts(&a),before);assert!(!target.exists());std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_stale_or_retired_request_cannot_start_a_different_export() {
        let(mut a,shown)=async_app();typed(&mut a);a.export_dialog("odt");let first=conversion_request(&a);a.answer_conversion(first,false).unwrap();a.export_dialog("rtf");let current=conversion_request(&a);assert!(current>first);assert!(a.answer_conversion(first,true).is_err());assert_eq!(conversion_request(&a),current);
        a.execute("text.insert",json!({"text":"Newer edits"})).unwrap();let before=conversion_facts(&a);assert!(a.answer_conversion(current,true).is_err());assert!(shown.borrow().is_empty());assert_eq!(conversion_facts(&a),before);
    }
    #[test]
    fn copy_confirmation_cancel_and_valid_continue_preserve_owned_output_semantics() {
        let dir=scratch("copy-consent");let target=dir.join("copy.odt");let(mut a,shown)=async_app();typed(&mut a);let before=conversion_facts(&a);a.export_dialog("odt");let request=conversion_request(&a);a.answer_conversion(request,true).unwrap();assert!(a.file_dialog_open());answer(&shown,Some(&target.to_string_lossy()));a.poll_file_dialog().unwrap().unwrap();assert_eq!(conversion_facts(&a),before);assert!(saved_text(&target).contains(UNSAVED));std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_save_as_aliases_require_the_same_loss_decision() {
        let dir=scratch("save-alias-consent");
        for ext in ["text","htm","xhtml","markdown","latex","ltx"] {
            let target=dir.join(format!("copy.{ext}"));let(mut a,shown)=async_app();typed(&mut a);let before=conversion_facts(&a);
            a.save_as_dialog();answer(&shown,Some(&target.to_string_lossy()));assert_eq!(a.poll_file_dialog().unwrap().unwrap()["pending"],"formatLoss");
            let request=conversion_request(&a);assert!(!target.exists());a.answer_conversion(request,false).unwrap();assert!(!target.exists());assert_eq!(conversion_facts(&a),before);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_save_as_cancel_retains_document_and_existing_destination() {
        let dir=scratch("save-consent-cancel");let target=dir.join("copy.odt");std::fs::write(&target,b"Existing output").unwrap();let(mut a,shown)=async_app();typed(&mut a);let before=conversion_facts(&a);a.save_as_dialog();answer(&shown,Some(&target.to_string_lossy()));assert_eq!(a.poll_file_dialog().unwrap().unwrap()["pending"],"formatLoss");let request=conversion_request(&a);assert_eq!(std::fs::read(&target).unwrap(),b"Existing output");a.answer_conversion(request,false).unwrap();assert_eq!(conversion_facts(&a),before);assert_eq!(std::fs::read(&target).unwrap(),b"Existing output");std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_save_as_changed_destination_refuses_without_false_saved_state() {
        let dir=scratch("save-consent-change");let target=dir.join("copy.odt");std::fs::write(&target,b"Existing output").unwrap();let(mut a,shown)=async_app();typed(&mut a);let before=conversion_facts(&a);a.save_as_dialog();answer(&shown,Some(&target.to_string_lossy()));a.poll_file_dialog().unwrap().unwrap();let request=conversion_request(&a);std::fs::write(&target,b"Newer output contents").unwrap();assert_eq!(a.answer_conversion(request,true).unwrap()["saved"],false);assert_eq!(conversion_facts(&a),before);assert_eq!(std::fs::read(&target).unwrap(),b"Newer output contents");assert!(a.status_msg.as_ref().is_some_and(|(message,_)|message.contains("confirmed output file changed")));std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_save_as_valid_continue_keeps_existing_save_policy() {
        let dir=scratch("save-consent-success");let target=dir.join("copy.odt");let(mut a,shown)=async_app();typed(&mut a);a.save_as_dialog();answer(&shown,Some(&target.to_string_lossy()));a.poll_file_dialog().unwrap().unwrap();let request=conversion_request(&a);assert_eq!(a.answer_conversion(request,true).unwrap()["saved"],true);assert_eq!(a.session.path.as_deref(),Some(target.as_path()));assert!(!a.session.dirty);assert!(saved_text(&target).contains(UNSAVED));std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn copy_confirmation_replaced_document_and_detached_dialog_retire_without_clearing_newer_intent() {
        let(mut a,shown)=async_app();typed(&mut a);a.export_dialog("odt");a.execute("file.new",json!({})).unwrap();typed(&mut a);let before=conversion_facts(&a);a.poll_conversion();assert!(a.conversion.is_none());assert!(shown.borrow().is_empty());assert_eq!(conversion_facts(&a),before);
        a.export_dialog("odt");a.dialog=Some(crate::dialogs::Dialog::About { tab: 0 });a.poll_conversion();assert!(a.conversion.is_none());assert!(matches!(a.dialog,Some(crate::dialogs::Dialog::About { .. })));
    }

    #[test]
    fn copy_confirmation_download_host_keeps_existing_copy_support_without_stamping() {
        let(mut a,_)=async_app();typed(&mut a);let before=conversion_facts(&a);let downloads:Rc<RefCell<Vec<(String,Vec<u8>)>>>=Rc::default();let received=downloads.clone();
        a.services.download=Some(Box::new(move |name,bytes| {received.borrow_mut().push((name.to_string(),bytes.to_vec()));Ok(())}));
        a.execute("file.exportCopy",json!({"path":"copy.docx"})).unwrap();assert_eq!(conversion_facts(&a),before);let values=downloads.borrow();assert_eq!(values.len(),1);assert_eq!(values[0].0,"copy.docx");assert!(values[0].1.starts_with(b"PK"));drop(values);
        a.services.download=Some(Box::new(|_,_|Err("Synthetic unavailable download".into())));assert!(a.execute("file.exportCopy",json!({"path":"refused.docx"})).is_err());assert_eq!(conversion_facts(&a),before);
    }
}
