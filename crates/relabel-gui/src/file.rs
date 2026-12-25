//! The file commands' wiring: the File bar, the chords, the question about unsaved
//! work, the New label pane, importing artwork for the edit bar's Image tool and
//! the inspector's artwork button, opening the print pane and the About pane, and
//! the window's close button, driven through [`Filing`].
//!
//! A close while a print job runs is `print`'s first: it is held there, and asked
//! for again through [`Filing`] once the job has ended, by the replay [`wire`]
//! returns.
//!
//! Every route is one call to `drive`, which does the same five things in order:
//! commit what a field is holding, unless an element is held or the command is an
//! import's answer, which the operator did not ask for then; read the document
//! into a [`Now`]; apply the command; say the note; and do what [`Next`] says -
//! show the question or a pane, ask the chooser, write, read, make, start an
//! import or place its artwork, or hide the window - feeding a write's, an open's
//! or an import's result back in as the next command.
//!
//! No `RefCell` is borrowed while the chooser is asked, an import is started or a
//! result is fed back: a test's chooser and importer answer at once, from inside
//! `ask` and `start`, and that answer is another `drive`. The keyboard goes to
//! the canvas last of all, after a document has been replaced, because the canvas
//! surface commits a field when it gets the keyboard and that borrows the canvas
//! (canvas.slint `surface-focused`, ins.rs `on_field_commit`).

use crate::about;
use crate::canvas::{Canvas, PanePush, said_again};
use crate::choose::{Answer, Chooser, Picked};
use crate::disk;
use crate::doc::{Cmd, Doc, Effect, Import, MediaPatch};
use crate::filing::{self, FileCmd, Filing, Next, Now, Reply, Source, Want};
use crate::fresh::{self, NewSpec};
use crate::import::{Done, Importer, Job};
use crate::ins::Field;
use crate::media_pane;
use crate::prefs::PrefsStore;
use crate::rows::{FileHost, MediaRow, PresetRow, ToolRow};
use crate::view::Viewer;
use relabel_proto::PrintDirection;
use relabel_render::document::{DataBinding, ElementId, KnownBinding};
use slint::{CloseRequestResponse, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

/// The window's close asked for again, from outside its handler: what
/// [`wire`] returns, for the print pane to call once a job the close was held
/// for has ended.
pub type CloseReplay<H> = Rc<dyn Fn(&H)>;

/// Everything `drive` needs, shared by every callback.
struct Files<H: FileHost> {
    host: slint::Weak<H>,
    canvas: Rc<RefCell<Canvas<H>>>,
    viewer: Viewer<H>,
    chooser: Rc<dyn Chooser>,
    /// Reads and decodes artwork off the event loop.
    importer: Rc<dyn Importer>,
    filing: Rc<RefCell<Filing>>,
    /// The file name the title shows, kept here for the canvas's push to read, so
    /// that push never borrows the `Filing`.
    name: Rc<RefCell<Option<String>>>,
    /// The printer the New label pane was opened for, which its answers are read
    /// against, and whether it was assumed, which the status line then says.
    printer: Cell<Option<fresh::Printer>>,
    /// Opens the print pane, which is `print`'s.
    preview: Rc<dyn Fn(&H)>,
    /// Opens the Printer, Devices & Protocol Log pane, which is `print`'s.
    printer_pane: Rc<dyn Fn(&H)>,
    /// Persisted preferences (used here to record recent files).
    prefs: Rc<PrefsStore>,
    /// Holds the window's close while a print job runs: `print`'s, and true when
    /// it held it.
    hold_close: Rc<dyn Fn(&H) -> bool>,
    /// Whether a print job is running, which no hide may cut short.
    busy: Rc<dyn Fn() -> bool>,
    /// The connected printer, written by `print` and offered by the New label
    /// pane when a new label can be made for it.
    connected: Rc<Cell<Option<fresh::Connected>>>,
}

/// Wire the file commands to a window whose canvas, pane, edit bar, view and
/// printer are wired already.
///
/// `viewer` is the view's state from [`crate::view::wire`], which a document
/// opened in place of another starts afresh. `chooser` asks the operator for a
/// file: [`crate::choose::NativeChooser`] in the application, a script in a test.
/// `importer` reads and decodes artwork: [`crate::import::ThreadImporter`] in the
/// application, one that answers at once or when told in a test. `filing` is
/// shared with the print pane, which closes through it; `preview` opens that pane,
/// and `connected` is the printer it has connected to. `hold_close` is asked first
/// whenever the window is asked to close, and holds the close while a print job
/// runs; `busy` says whether one is running.
///
/// Returns the close replayed: the close button's request again, through the
/// file commands, for the pane to call once the job the close was held for has
/// ended. It holds the file commands weakly, so it makes no cycle through them.
#[allow(clippy::too_many_arguments)]
pub fn wire<H: FileHost>(
    host: &H,
    canvas: &Rc<RefCell<Canvas<H>>>,
    viewer: Viewer<H>,
    chooser: Rc<dyn Chooser>,
    importer: Rc<dyn Importer>,
    filing: Rc<RefCell<Filing>>,
    preview: Rc<dyn Fn(&H)>,
    printer_pane: Rc<dyn Fn(&H)>,
    prefs: Rc<PrefsStore>,
    hold_close: Rc<dyn Fn(&H) -> bool>,
    busy: Rc<dyn Fn() -> bool>,
    connected: Rc<Cell<Option<fresh::Connected>>>,
) -> CloseReplay<H> {
    let name = filing.borrow().name();
    let files = Rc::new(Files {
        host: host.as_weak(),
        canvas: canvas.clone(),
        viewer,
        chooser,
        importer,
        name: Rc::new(RefCell::new(name)),
        filing,
        printer: Cell::new(None),
        preview,
        printer_pane,
        prefs,
        hold_close,
        busy,
        connected,
    });

    // Once, for `edit::wire`'s reason: the commands are this build's.
    let tools: Vec<H::Tool> = Want::BAR
        .into_iter()
        .filter_map(|w| {
            let token = w.token()?;
            Some(H::Tool::plain(
                token,
                w.caption(),
                w.button_name(),
                w.keys(),
            ))
        })
        .collect();
    host.set_file_tools(ModelRc::new(VecModel::from(tools)));

    // After every outcome: a nudge, an undo back to the saved state and a typed
    // digit all change whether there is unsaved work.
    let push: PanePush<H> = {
        let name = files.name.clone();
        Rc::new(move |host: &H, doc: &Doc| {
            let title = filing::title(name.borrow().as_deref(), doc.unsaved());
            host.set_doc_title(title.as_str().into());
        })
    };
    canvas.borrow_mut().tell_file(push);
    files.show_title(host);

    // Upgrade the weak handle or return, as every canvas callback does, then run
    // the body with the shared state and the window by the names given.
    macro_rules! on {
        ($setter:ident, |$files:ident, $host:ident $(, $arg:ident)*| $body:block) => {{
            let files = files.clone();
            host.$setter(move |$($arg),*| {
                let Some(host) = files.host.upgrade() else { return };
                let ($files, $host) = (&files, &host);
                $body
            });
        }};
    }

    on!(on_file_command, |files, host, token| {
        if let Some(w) = Want::from_token(token) {
            drive(files, host, FileCmd::Want(w));
        }
    });
    // Needs no document: which keys are chords is `Want`'s alone.
    host.on_file_of_key(|text, shift, control| {
        Want::of_key(&text, shift, control)
            .and_then(Want::token)
            .unwrap_or(-1)
    });
    // The About pane has closed itself. It reads nothing of the document, so no
    // `Now` is read for it, as for the print pane's close (`print`).
    on!(on_about_closed, |files, _host| {
        let out = files
            .filing
            .borrow_mut()
            .apply(FileCmd::AboutClosed, &Now::default());
        debug_assert_eq!(out.note, None, "closing the pane is quiet");
    });
    on!(on_unsaved_reply, |files, host, token| {
        if let Some(r) = Reply::from_token(token) {
            drive(files, host, FileCmd::Reply(r));
        }
    });
    on!(on_new_feed_edited, |files, host, text| {
        if let Some(spec) = files.printer.get().map(|p| p.spec) {
            let note = match fresh::parse_feed(&text, spec) {
                Ok(tenths) => fresh::feed_says(tenths, spec),
                Err(why) => why,
            };
            host.set_new_note(note.as_str().into());
        }
    });
    {
        let files = files.clone();
        host.on_new_check(move |text| {
            let (Some(host), Some(spec)) =
                (files.host.upgrade(), files.printer.get().map(|p| p.spec))
            else {
                return false;
            };
            match fresh::parse_feed(&text, spec) {
                Ok(tenths) => {
                    host.set_new_note(fresh::feed_says(tenths, spec).as_str().into());
                    true
                }
                // Said again when it is said again, for `said_again`'s reason: the
                // note is the pane's live region.
                Err(why) => {
                    host.set_new_note(said_again(&host.get_new_note(), why).as_str().into());
                    false
                }
            }
        });
    }
    on!(on_new_make, |files, host, text| {
        // Checked by the pane before it closed; a length that fails here after all
        // starts nothing, and the machine says so.
        let spec = files.printer.get().and_then(|p| {
            let feed_tenths = fresh::parse_feed(&text, p.spec).ok()?;
            Some(NewSpec::of(&p, feed_tenths))
        });
        drive(files, host, FileCmd::Sized(spec));
    });
    on!(on_new_preset, |files, host, token| {
        // A token is a length the pane was offered, or nothing at all.
        let spec = files
            .printer
            .get()
            .filter(|p| fresh::presets(p.spec).contains(&token))
            .map(|p| NewSpec::of(&p, token));
        drive(files, host, FileCmd::Sized(spec));
    });
    on!(on_new_cycle_model, |files, host, by, feed_text| {
        let Some(current) = files.printer.get() else {
            return;
        };
        let next = fresh::cycle_model(current.spec, by, files.connected.get());
        let spec = next.spec;
        files.printer.set(Some(next));
        let presets: Vec<H::Preset> = fresh::offers(spec).iter().map(H::Preset::of).collect();
        host.set_new_presets(ModelRc::new(VecModel::from(presets)));
        let note = match fresh::parse_feed(&feed_text, spec) {
            Ok(tenths) => fresh::feed_says(tenths, spec),
            Err(why) => why,
        };
        host.set_new_note(note.as_str().into());
        host.invoke_update_new(
            fresh::printer_says(&next).as_str().into(),
            fresh::across_says(spec).as_str().into(),
            fresh::about_says(&next).as_str().into(),
            fresh::hint_says(spec).as_str().into(),
        );
    });
    on!(on_new_ruler, |files, host| {
        let spec = files.printer.get().map(|p| NewSpec::ruler(&p));
        drive(files, host, FileCmd::Sized(spec));
    });
    on!(on_new_cancel, |files, host| {
        drive(files, host, FileCmd::Sized(None));
    });
    {
        let files = files.clone();
        host.on_media_apply(move |raw_form| {
            let Some(host) = files.host.upgrade() else {
                return false;
            };
            let form = raw_form.into_form();
            let parsed = {
                let c = files.canvas.borrow();
                media_pane::parse_apply(c.doc().label(), &form)
            };
            match parsed {
                Ok((media, repeat, inset, data)) => {
                    let mut c = files.canvas.borrow_mut();
                    let out = c.doc_mut().apply(Cmd::SetMedia(Box::new(MediaPatch {
                        media,
                        repeat,
                        inset,
                        data,
                    })));
                    c.refresh(&host, out);
                    host.set_media_note("".into());
                    true
                }
                Err(why) => {
                    host.set_media_note(said_again(&host.get_media_note(), why).as_str().into());
                    false
                }
            }
        });
    }
    on!(on_media_unhide_all, |files, host| {
        let mut c = files.canvas.borrow_mut();
        let out = c.doc_mut().apply(Cmd::UnhideAll);
        c.refresh(host, out);
    });
    on!(on_media_closed, |files, _host| {
        let out = files
            .filing
            .borrow_mut()
            .apply(FileCmd::MediaClosed, &Now::default());
        debug_assert_eq!(out.note, None, "closing the pane is quiet");
    });
    // The edit bar's Image tool and its chord, as `edit::wire` passes them on.
    on!(on_import_artwork, |files, host, id| {
        drive(
            files,
            host,
            FileCmd::Want(Want::Image(ElementId::try_from(id).ok())),
        );
    });
    // The inspector's artwork button: the selected image's artwork, imported
    // again. The selection rather than an id the pane carries, since the pane
    // shows only the selection; a token that is no action's sends nothing.
    on!(on_field_action, |files, host, token| {
        if Field::from_token(token) != Some(Field::Artwork) {
            return;
        }
        let selected = files.canvas.borrow().doc().selected();
        if let Some(id) = selected {
            drive(files, host, FileCmd::Want(Want::Image(Some(id))));
        }
    });

    // The title bar's close, Alt+F4 and anything else the platform turns into a
    // close request. A print job holds it first, and the replay below asks again
    // once the job has ended. Only a clean document, or a close nothing is holding
    // up, answers HideWindow here; any other close is the question's, which hides
    // the window itself once it has been answered, after this handler has returned.
    // Nothing here dispatches another close request or sets a handler: the toolkit
    // has taken this handler out while it runs, so a nested request would be
    // answered HideWindow, and setting one panics (i-slint-core callbacks.rs:34-42).
    {
        let files = files.clone();
        host.window().on_close_requested(move || {
            let Some(host) = files.host.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            if (files.hold_close)(&host) {
                return CloseRequestResponse::KeepWindowShown;
            }
            match drive(&files, &host, FileCmd::Want(Want::Close)) {
                Next::Allow => CloseRequestResponse::HideWindow,
                _ => CloseRequestResponse::KeepWindowShown,
            }
        });
    }

    // The same close, asked for from outside the handler once a job has ended:
    // where the handler would answer HideWindow, this hides the window itself.
    let weak = Rc::downgrade(&files);
    Rc::new(move |host: &H| {
        let Some(files) = weak.upgrade() else { return };
        if drive(&files, host, FileCmd::Want(Want::Close)) == Next::Allow {
            files.perform(host, Next::Hide);
        }
    })
}

/// One file command, start to finish. Returns what the command itself came to,
/// before anything it led to, which is what the close handler answers from.
fn drive<H: FileHost>(files: &Rc<Files<H>>, host: &H, cmd: FileCmd) -> Next {
    // Typing is work: a Save must write the digits in the field, and a close must
    // ask about them. Not while an element is held, where committing would write
    // inside the gesture; every file command is refused until the release anyway.
    // Nor for an import's answer, the one command that arrives on its own, from
    // the importer, whenever the decode ends: the operator may be half way through
    // a number, and what they are typing is finished by where they take the
    // keyboard next, as it always is (inspector.slint).
    let staged_refused = {
        let mut c = files.canvas.borrow_mut();
        if !c.doc().pressed() && !matches!(cmd, FileCmd::Imported { .. }) {
            let had_staged = c.doc().staged().is_some();
            let out = c.doc_mut().apply(Cmd::CommitField);
            let refused = had_staged && out.effect == Effect::Nothing && out.note.is_some();
            c.refresh(host, out);
            refused
        } else {
            false
        }
    };
    // If an explicit file command flushed invalid or refused staged field text,
    // keep the refusal visible and abort the command rather than overwriting
    // the status line or closing the window with the rejected edit lost.
    if staged_refused && matches!(cmd, FileCmd::Want(_)) {
        files.show_title(host);
        return Next::Nothing;
    }
    let now = files.now_for(&cmd);
    let out = files.filing.borrow_mut().apply(cmd, &now);
    files.show_title(host);
    if let Some(note) = out.note {
        host.set_status(said_again(&host.get_status(), note).as_str().into());
    }
    files.perform(host, out.next.clone());
    out.next
}

impl<H: FileHost> Files<H> {
    /// The document as the file commands see it, for `cmd`: whether artwork may
    /// be imported, and into what, is worked out only when artwork is asked for.
    fn now_for(&self, cmd: &FileCmd) -> Now {
        let c = self.canvas.borrow();
        let (doc, label) = (c.doc(), c.doc().label());
        let (import_refused, import_target) = match cmd {
            FileCmd::Want(Want::Image(into)) => (
                doc.import_check(*into).err(),
                into.and_then(|id| doc.heading_of(id)),
            ),
            _ => (None, None),
        };
        let needs_save_meta = matches!(
            cmd,
            FileCmd::Want(Want::Save | Want::SaveAs) | FileCmd::Reply(Reply::Save)
        );
        Now {
            unsaved: doc.unsaved(),
            pressed: doc.pressed(),
            rev: doc.revision(),
            on_disk: needs_save_meta && self.filing.borrow().path().is_some_and(Path::exists),
            unwritable: if needs_save_meta {
                label.writable().err().map(|e| e.to_string())
            } else {
                None
            },
            suggest: if needs_save_meta {
                fresh::untitled_name(label)
            } else {
                String::new()
            },
            // Only a relative path is read from the label's own folder, and so
            // moves when the label is saved somewhere else.
            csv: if matches!(cmd, FileCmd::Wrote { .. }) {
                match &label.data {
                    Some(DataBinding::Known(KnownBinding::CsvFile(f)))
                        if Path::new(&f.path).is_relative() =>
                    {
                        Some(crate::choose::clean_display(&f.path, 80))
                    }
                    _ => None,
                }
            } else {
                None
            },
            import_refused,
            import_target,
        }
    }

    /// The file's name as the machine now has it, and the title from it.
    fn show_title(&self, host: &H) {
        let name = self.filing.borrow().name();
        let unsaved = self.canvas.borrow().doc().unsaved();
        host.set_doc_title(filing::title(name.as_deref(), unsaved).as_str().into());
        *self.name.borrow_mut() = name;
    }

    fn perform(self: &Rc<Self>, host: &H, next: Next) {
        match next {
            // The close handler answers Allow itself.
            Next::Nothing | Next::Allow => {}
            Next::Ask(question) => {
                host.invoke_close_file_popups();
                host.invoke_show_unsaved(question.as_str().into());
            }
            Next::Choose { ticket, ask } => {
                let answer: Answer = {
                    let files = self.clone();
                    Box::new(move |picked| {
                        if let Some(host) = files.host.upgrade() {
                            drive(&files, &host, FileCmd::Chosen { ticket, picked });
                        }
                    })
                };
                // Whatever stopped the dialog starting, the operator hears that no
                // dialog could be shown and what else works.
                if self.chooser.ask(ask, answer).is_err() {
                    let picked = Picked::NoDialog;
                    drive(self, host, FileCmd::Chosen { ticket, picked });
                }
            }
            Next::Size => {
                let printer =
                    fresh::printer_for(self.canvas.borrow().doc().label(), self.connected.get());
                let spec = printer.spec;
                self.printer.set(Some(printer));
                let presets: Vec<H::Preset> =
                    fresh::offers(spec).iter().map(H::Preset::of).collect();
                host.set_new_presets(ModelRc::new(VecModel::from(presets)));
                let feed = fresh::stock(spec).0;
                host.set_new_note(fresh::feed_says(feed, spec).as_str().into());
                host.invoke_show_new(
                    fresh::printer_says(&printer).as_str().into(),
                    fresh::across_says(spec).as_str().into(),
                    fresh::about_says(&printer).as_str().into(),
                    fresh::mm(feed).as_str().into(),
                    fresh::hint_says(spec).as_str().into(),
                );
            }
            Next::Write(to) => {
                let written = disk::save(&to, self.canvas.borrow().doc().label());
                let result = match written {
                    Ok(()) => {
                        self.canvas.borrow_mut().doc_mut().mark_saved();
                        self.prefs.update(|p| p.remember_recent_file(&to));
                        Ok(())
                    }
                    Err(e) => Err(e.to_string()),
                };
                drive(self, host, FileCmd::Wrote { to, result });
            }
            Next::Read(from) => {
                // The only thing that says which way round the canvas goes is the
                // model the file was made for; `Left` is the assumption when it
                // says nothing, because it is the whole D11/D110/D101 family and
                // the one this has been run against. A connected printer that goes
                // the other way stops the preview rather than turning the label
                // (`proof`).
                let opened = disk::read_label(&from)
                    .map_err(|e| e.to_string())
                    .and_then(|label| {
                        Doc::open(label, PrintDirection::Left).map_err(|e| e.to_string())
                    });
                self.open(host, Source::File(from), opened);
            }
            // Shown again when it is already open, drawn afresh, so it is closed
            // first as a question is; and nothing else is ever shown with it.
            Next::Preview => {
                host.invoke_close_file_popups();
                (self.preview)(host);
            }
            Next::Printer => {
                host.invoke_close_file_popups();
                (self.printer_pane)(host);
            }
            // The same: closed first, then shown, so asked again it is shown
            // afresh with the keyboard back on Close.
            Next::About => {
                host.invoke_close_file_popups();
                host.invoke_show_about(
                    about::version_says().as_str().into(),
                    about::COPYRIGHT.into(),
                    about::licence_says().as_str().into(),
                    about::REPOSITORY.into(),
                    about::NOTICES.into(),
                    about::TRADEMARK.into(),
                );
            }
            Next::Media => {
                host.invoke_close_file_popups();
                let form = {
                    let c = self.canvas.borrow();
                    media_pane::from_label(c.doc().label(), c.doc().hidden_count())
                };
                host.set_media_start(H::Media::of(&form));
                host.set_media_note("".into());
                host.invoke_show_media();
            }
            Next::Fresh(spec) => {
                let made =
                    Doc::open(fresh::build(&spec), spec.spec.direction).map_err(|e| e.to_string());
                self.open(host, Source::New(spec), made);
            }
            Next::Import { ticket, path, into } => {
                // Checked again, since the element may have changed behind the
                // dialog, and sized for the frame as it is now. Borrowed only for
                // that: the importer may answer before `start` returns.
                let checked = {
                    let c = self.canvas.borrow();
                    let dpmm = c.doc().label().canvas.dpmm;
                    c.doc().import_check(into).map(|sizing| (sizing, dpmm))
                };
                let result = match checked {
                    Err(why) => Err(why),
                    Ok((sizing, dpmm)) => {
                        let done: Done = {
                            let files = Rc::downgrade(self);
                            Box::new(move |result| {
                                if let Some(files) = files.upgrade()
                                    && let Some(host) = files.host.upgrade()
                                {
                                    drive(&files, &host, FileCmd::Imported { ticket, result });
                                }
                            })
                        };
                        let job = Job { path, sizing, dpmm };
                        match self.importer.start(job, done) {
                            Ok(()) => return,
                            Err(e) => Err(e.to_string()),
                        }
                    }
                };
                drive(self, host, FileCmd::Imported { ticket, result });
            }
            Next::Place {
                into,
                crumb,
                ready,
                focus,
            } => {
                let added = {
                    let mut c = self.canvas.borrow_mut();
                    let out = c.doc_mut().apply(Cmd::Import(Box::new(Import {
                        into,
                        crumb,
                        ready: *ready,
                    })));
                    // Selected exactly when nothing is staged (`Doc::add_image`).
                    let added = out.effect == Effect::Everything && c.doc().staged().is_none();
                    c.refresh(host, out);
                    added
                };
                // Last, with nothing borrowed, for `open`'s reason, and only when
                // the new image was added and selected, as `add-kind` does for
                // every other kind: a refusal leaves the keyboard where it was, and
                // a re-import leaves it on the button that asked. Decided by the
                // document rather than by where the keyboard is: a field still
                // being typed into kept the selection, and the canvas arriving
                // would commit its half number and take the rest of it, while a
                // field that holds nothing would be left showing a row of the image
                // the operator never chose.
                if focus && added {
                    host.invoke_focus_canvas();
                }
            }
            Next::Hide => {
                debug_assert!(!(self.busy)(), "a print job holds the window");
                host.invoke_close_file_popups();
                // Only fails when the platform is gone, and then the window is too.
                let _ = host.hide();
            }
        }
    }

    /// Put `opened` in the window, or leave everything as it is when it failed,
    /// and tell the machine which.
    fn open(self: &Rc<Self>, host: &H, from: Source, opened: Result<Doc, String>) {
        let result = opened.map(|doc| {
            let note = doc.opening_note();
            self.canvas.borrow_mut().replace_doc(host, doc);
            self.viewer.reopen(host);
            note
        });
        let replaced = result.is_ok();
        if replaced && let Source::File(ref path) = from {
            self.prefs.update(|p| p.remember_recent_file(path));
        }
        drive(self, host, FileCmd::Opened { from, result });
        // Last, with nothing borrowed: no row of the old document is left to hold
        // the keyboard, and with no focus item every chord in the window is dead
        // (shell.slint, `remove-selected`).
        if replaced {
            host.invoke_focus_canvas();
        }
    }
}
