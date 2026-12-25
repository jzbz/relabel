//! Driving a print from start to finish.
//!
//! The shape of a job is the same everywhere - settings, start, then per page
//! (page start, geometry, rows, page end), then wait for the counter, then end -
//! and what differs between printers is two payload widths and whether the copy
//! count rides in `SetPageSize` or in its own command. That variation lives in
//! [`PrintFlow`], so this file has one code path rather than seven.
//!
//! # Two rules that are not optimisations
//!
//! **`PrintEnd` always runs**, including on the error path, because it is what
//! feeds the label out and retracts the paper. Skipping it on a failure leaves
//! the label parked under the print head.
//!
//! **Polling runs to completion before `PrintEnd`**, because `PrintEnd` arriving
//! mid-print produces a cut-off label. Completion is judged on the page counter
//! and never on the two progress percentages, which are not reliably 0-100
//! across models.
//!
//! # Two ways in
//!
//! [`print()`] is the command line's: one job for the pages it is given, with the
//! copies in it. [`print_labels`] is the editor's: a liveness check, then one
//! one-copy job per label, which is byte for byte what `relabel-cli label`
//! sends for the same labels. It exists so a run can be stopped between labels
//! and so a failure can say how many labels came out; neither needs a command
//! the printer has not been seen to take.

use crate::error::JobError;
use crate::printer::Identity;
use crate::session::{PrinterEvent, Session};
use relabel_proto::{
    EncodedPage, LabelType, ModelSpec, PrintFlow,
    parse::PrintStatus,
    payload::{self, PageColor},
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, timeout};

/// Per-step deadlines.
///
/// Taken from the tighter of the two published sets, the one that came from
/// hardware rather than from a library's defaults. All of them are settings
/// because the only way to know is to try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub default: Duration,
    pub settings: Duration,
    pub print_start: Duration,
    pub page_start: Duration,
    pub page_end: Duration,
    pub print_end: Duration,
    pub status: Duration,
    pub poll_interval: Duration,
    /// Overall ceiling for one page of one job.
    pub job: Duration,
    /// How many times a refused step is sent again before the job gives up,
    /// and how long to wait in between. See [`accepted_step`].
    pub refusals: u8,
    pub refusal_gap: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            default: Duration::from_millis(1000),
            settings: Duration::from_millis(1000),
            print_start: Duration::from_millis(2000),
            page_start: Duration::from_millis(1000),
            page_end: Duration::from_millis(3000),
            print_end: Duration::from_millis(2500),
            status: Duration::from_millis(900),
            poll_interval: Duration::from_millis(150),
            job: Duration::from_millis(25_000),
            // Ten is the vendor's own figure (`sRepeatRequestCounts`). A
            // D110_M answered the second job of a run within a few hundred
            // milliseconds.
            refusals: 10,
            refusal_gap: Duration::from_millis(200),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintOptions {
    pub density: u8,
    pub label_type: LabelType,
    /// Copies of each page.
    pub copies: u16,
    pub color: PageColor,
    /// How many copies this printer will honour in one job.
    ///
    /// `None` means no known limit. Set from
    /// [`relabel_proto::copies_per_job`], which knows the models that quietly
    /// print once and then refuse everything.
    pub copies_per_job: Option<u16>,
    pub timeouts: Timeouts,
}

impl Default for PrintOptions {
    fn default() -> Self {
        PrintOptions {
            density: 2,
            label_type: LabelType::Gap,
            copies: 1,
            color: PageColor::SingleColor,
            copies_per_job: None,
            timeouts: Timeouts::default(),
        }
    }
}

impl PrintOptions {
    /// Fill in the per-model copy limit for a printer.
    pub fn for_model(mut self, model_id: Option<u16>) -> Self {
        self.copies_per_job = relabel_proto::copies_per_job(model_id);
        self
    }

    /// What a print on this printer goes with when nothing is chosen, or with
    /// `density` taken as it is: the model's default density unless `density`
    /// says otherwise, else 2; the first label type the model lists, else
    /// labels with gaps; one copy. Nothing is checked: [`PrintOptions::chosen`]
    /// is the same with a chosen value checked against the model.
    pub fn for_identity(id: &Identity, density: Option<u8>) -> PrintOptions {
        let model = id.model;
        PrintOptions {
            density: density.or(model.map(|m| m.density.2)).unwrap_or(2),
            label_type: model
                .and_then(|m| m.label_types.first().copied())
                .unwrap_or(LabelType::Gap),
            copies: 1,
            ..PrintOptions::default()
        }
        .for_model(id.model_id)
    }

    /// [`PrintOptions::for_identity`] with nothing chosen, and with whatever
    /// `chosen` names in place of the defaults once [`Settings::choose`] has
    /// checked it against the printer's model. Every print relabel sends is
    /// built here: the command line's `print` and `label`, with `--density`,
    /// its `ruler`, with nothing chosen, and the editor's, with the print
    /// pane's choice. The one exception is `print --density` on a printer of no
    /// known model, which this refuses and the command line sends as given,
    /// through [`PrintOptions::for_identity`]. With nothing chosen it is exactly `for_identity(id,
    /// None)`. The check is against `id.model`, the first model the wire id
    /// names; on an id several models share, that one allows nothing the
    /// others do not (a unit test holds the registry to it).
    pub fn chosen(id: &Identity, chosen: Chosen) -> Result<PrintOptions, BadSetting> {
        let s = Settings::choose(id.model, chosen)?;
        Ok(PrintOptions {
            density: s.density,
            label_type: s.label_type,
            ..PrintOptions::for_identity(id, None)
        })
    }
}

/// The density and label type a print is sent with, before every label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub density: u8,
    pub label_type: LabelType,
}

/// A density and a label type someone chose, each `None` for the model's own
/// default. Lasts as long as whoever holds it: relabel keeps no settings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Chosen {
    pub density: Option<u8>,
    pub label_type: Option<LabelType>,
}

/// Which setting a printer was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    Density,
    LabelType,
}

/// Why a chosen density or label type cannot be sent to a printer. Nothing is
/// sent when one is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadSetting {
    /// A value was chosen for a printer relabel does not know the model of, so
    /// there is no range or list to check it against.
    NoModel,
    /// The density is outside the model's own range, `min` to `max`, which is
    /// one density when they are the same.
    Density {
        model: &'static str,
        density: u8,
        min: u8,
        max: u8,
    },
    /// The label type is not one the model lists.
    LabelType {
        model: &'static str,
        label_type: LabelType,
    },
}

impl std::fmt::Display for BadSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BadSetting::NoModel => f.write_str(
                "relabel does not know this printer's model, so it has no density range or label \
                 types to check a choice against",
            ),
            BadSetting::Density {
                model,
                density,
                min,
                max,
            } if min == max => write!(
                f,
                "density {density} is not the {model}'s one density, {min}"
            ),
            BadSetting::Density {
                model,
                density,
                min,
                max,
            } => write!(
                f,
                "density {density} is outside the {model}'s range, {min} to {max}"
            ),
            BadSetting::LabelType { model, label_type } => write!(
                f,
                "label type {} ({}) is not one the {model} lists",
                label_type.code(),
                label_type.label()
            ),
        }
    }
}

impl std::error::Error for BadSetting {}

impl Settings {
    /// What a print goes with when nothing is chosen, as
    /// [`PrintOptions::for_identity`] gives it: the model's default density,
    /// else 2; the first label type it lists, else labels with gaps.
    pub fn defaults(model: Option<&ModelSpec>) -> Settings {
        Settings {
            density: model.map(|m| m.density.2).unwrap_or(2),
            label_type: model
                .and_then(|m| m.label_types.first().copied())
                .unwrap_or(LabelType::Gap),
        }
    }

    /// The defaults, with what `chosen` names in their place, each checked
    /// against the model: a density inside its own range, `density.0` to
    /// `density.1`, and a label type it lists. Out of range is refused, never
    /// clamped, so nobody prints at a density they did not ask for. A choice for
    /// a printer with no model is refused, since there is nothing to check it
    /// against; nothing chosen is never refused.
    pub fn choose(
        model: Option<&'static ModelSpec>,
        chosen: Chosen,
    ) -> Result<Settings, BadSetting> {
        let mut s = Settings::defaults(model);
        if chosen == Chosen::default() {
            return Ok(s);
        }
        let Some(m) = model else {
            return Err(BadSetting::NoModel);
        };
        if let Some(density) = chosen.density {
            let (min, max, _) = m.density;
            if !(min..=max).contains(&density) {
                return Err(BadSetting::Density {
                    model: m.name,
                    density,
                    min,
                    max,
                });
            }
            s.density = density;
        }
        if let Some(label_type) = chosen.label_type {
            if !m.label_types.contains(&label_type) {
                return Err(BadSetting::LabelType {
                    model: m.name,
                    label_type,
                });
            }
            s.label_type = label_type;
        }
        Ok(s)
    }
}

/// How far along a job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub page: u16,
    pub total: u16,
    /// The printer's own figures, passed through unchanged and labelled as such
    /// wherever they are shown.
    pub print_percent: u8,
    pub feed_percent: u8,
}

/// How far one job has got, as [`one_job`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// A page's rows are about to be sent. From here on a label may come out,
    /// in part or whole, whatever happens next.
    Rows,
    /// The printer's own figures, while the job waits for its counter.
    Waiting(Progress),
    /// The printer answered a setting with "not supported", and the job went
    /// on without it.
    Skipped(Setting),
}

/// How far the label in hand had got when a run of labels ended. Ordered, so
/// `reached >= Reached::Rows` asks whether any of it may have printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reached {
    /// The liveness check before the first label.
    Check,
    /// The settings and the job's start: nothing of the label has been sent.
    Settings,
    /// Its rows were being sent.
    Rows,
    /// Its rows were sent and the printer was reporting on it.
    Waiting,
}

/// What a run of labels says as it goes. Labels count from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunNews {
    /// The liveness check is about to be sent.
    Checking,
    /// Label `n`'s job is about to start.
    Starting { n: u16, of: u16 },
    /// Label `n`'s rows are about to be sent.
    Sending { n: u16, of: u16 },
    /// The printer's own figures for label `n`, said only when they change.
    Printer {
        n: u16,
        of: u16,
        print_percent: u8,
        feed_percent: u8,
    },
    /// Label `n`'s job ended with its counter reached.
    Printed { n: u16, of: u16 },
    /// The printer answered label `n`'s `setting` with "not supported", so the
    /// job went on without it and the label prints at whatever the printer
    /// holds. Said for each label it happens to.
    Skipped { n: u16, of: u16, setting: Setting },
}

/// How a run of labels ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    /// Every label printed.
    Done,
    /// The stop was read before a label started, so that label and every one
    /// after it were never sent.
    Stopped,
    /// Label `label` failed at `reached`. No label after it was sent.
    Failed {
        label: u16,
        reached: Reached,
        error: JobError,
    },
}

/// What a run of labels did: `printed` of `of` labels reached their counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReport {
    pub printed: u16,
    pub of: u16,
    pub end: RunEnd,
}

/// Print one page as `labels` labels, the editor's way: a liveness check, then
/// one one-copy job per label.
///
/// The check is one heartbeat of `check` with the default timeout. A printer
/// that answers it, or says it does not support it, is alive; anything else
/// ends the run with nothing else sent - no job is started, so there is no
/// `PrintEnd` to send either.
///
/// Each label is then exactly what [`print()`] sends for one page with `opts`
/// and one copy, whatever `opts.copies` says: its own job, its own clock and
/// its own `PrintEnd`. Nothing is sent between labels. `stop` is read before
/// every label, the first one included, and a stop only ever takes effect
/// there, so the label in hand always finishes. No label is sent twice.
#[allow(clippy::too_many_arguments)]
pub async fn print_labels(
    session: &Session,
    flow: PrintFlow,
    page: &EncodedPage,
    opts: &PrintOptions,
    labels: u16,
    check: payload::HeartbeatKind,
    stop: &AtomicBool,
    on_news: impl FnMut(RunNews),
) -> RunReport {
    if labels == 0 {
        return RunReport {
            printed: 0,
            of: 0,
            end: RunEnd::Done,
        };
    }
    print_batch(
        session,
        flow,
        &[(page.clone(), labels)],
        opts,
        check,
        stop,
        on_news,
    )
    .await
}

/// Print a sequence of `(page, copies)` items, each label as its own one-copy
/// job after a single liveness check. Stops cleanly before starting the next
/// label when `stop` is raised.
#[allow(clippy::too_many_arguments)]
pub async fn print_batch(
    session: &Session,
    flow: PrintFlow,
    items: &[(EncodedPage, u16)],
    opts: &PrintOptions,
    check: payload::HeartbeatKind,
    stop: &AtomicBool,
    mut on_news: impl FnMut(RunNews),
) -> RunReport {
    let of: u16 = items
        .iter()
        .map(|(_, c)| *c)
        .fold(0u16, |a, b| a.saturating_add(b));
    if of == 0 {
        return RunReport {
            printed: 0,
            of: 0,
            end: RunEnd::Done,
        };
    }
    for (page, copies) in items {
        if *copies == 0 {
            continue;
        }
        if let Err(error) = check_page_frames(session, std::slice::from_ref(page)) {
            return RunReport {
                printed: 0,
                of,
                end: RunEnd::Failed {
                    label: 1,
                    reached: Reached::Check,
                    error,
                },
            };
        }
    }
    let one = PrintOptions { copies: 1, ..*opts };

    on_news(RunNews::Checking);
    match session
        .request(payload::heartbeat(check), one.timeouts.default)
        .await
    {
        Ok(_) => {}
        // The D110 answers every heartbeat this way, and prints.
        Err(e) if e.is_unsupported() => {}
        Err(e) => {
            return RunReport {
                printed: 0,
                of,
                end: RunEnd::Failed {
                    label: 1,
                    reached: Reached::Check,
                    error: e.into(),
                },
            };
        }
    }

    let mut printed = 0u16;
    let mut n = 0u16;
    for (page, copies) in items {
        for _ in 0..*copies {
            if stop.load(Ordering::SeqCst) {
                return RunReport {
                    printed,
                    of,
                    end: RunEnd::Stopped,
                };
            }
            n = n.saturating_add(1);
            on_news(RunNews::Starting { n, of });
            let mut reached = Reached::Settings;
            let mut figures = None;
            let result = one_job(
                session,
                flow,
                std::slice::from_ref(page),
                &one,
                Instant::now(),
                &mut |stage: Stage| match stage {
                    Stage::Rows => {
                        reached = Reached::Rows;
                        on_news(RunNews::Sending { n, of });
                    }
                    Stage::Waiting(p) => {
                        reached = Reached::Waiting;
                        let now = (p.print_percent, p.feed_percent);
                        if figures != Some(now) {
                            figures = Some(now);
                            on_news(RunNews::Printer {
                                n,
                                of,
                                print_percent: p.print_percent,
                                feed_percent: p.feed_percent,
                            });
                        }
                    }
                    Stage::Skipped(setting) => on_news(RunNews::Skipped { n, of, setting }),
                },
            )
            .await;
            match result {
                Ok(()) => {
                    printed += 1;
                    on_news(RunNews::Printed { n, of });
                }
                Err(error) => {
                    return RunReport {
                        printed,
                        of,
                        end: RunEnd::Failed {
                            label: n,
                            reached,
                            error,
                        },
                    };
                }
            }
        }
    }
    RunReport {
        printed,
        of,
        end: RunEnd::Done,
    }
}

/// Print one or more pages.
///
/// `flow` comes from [`relabel_proto::select_flow`], which needs the model id
/// and the protocol level negotiated at connect time.
pub async fn print(
    session: &Session,
    flow: PrintFlow,
    pages: &[EncodedPage],
    opts: &PrintOptions,
    on_progress: impl FnMut(Progress),
) -> Result<(), JobError> {
    print_saying(session, flow, pages, opts, on_progress, |_| {}).await
}

/// [`print()`], sending exactly the same frames, with each setting the printer
/// answered "not supported" handed to `on_skipped`, once for every job it
/// happens in. The job goes on without it either way, and the label prints at
/// whatever the printer holds, so a caller that chose the value can say so.
pub async fn print_saying(
    session: &Session,
    flow: PrintFlow,
    pages: &[EncodedPage],
    opts: &PrintOptions,
    mut on_progress: impl FnMut(Progress),
    mut on_skipped: impl FnMut(Setting),
) -> Result<(), JobError> {
    if pages.is_empty() {
        return Ok(());
    }
    check_page_frames(session, pages)?;
    let started = Instant::now();

    // Some printers print exactly one page whatever the copy count says, then
    // refuse every command that follows. For those the copies become that many
    // complete jobs instead - which is slower, and is the only thing that works.
    let per_job = opts.copies_per_job.unwrap_or(u16::MAX).max(1);
    if opts.copies > per_job {
        let mut done = 0u16;
        let per_copy = u16::try_from(pages.len()).unwrap_or(u16::MAX);
        let grand_total = per_copy.saturating_mul(opts.copies);
        while done < opts.copies {
            let batch = per_job.min(opts.copies - done);
            let batch_opts = PrintOptions {
                copies: batch,
                ..*opts
            };
            let base = done.saturating_mul(per_copy);
            // Its own clock: one deadline across every job of a split run
            // would fail the later ones for the time the earlier ones took.
            one_job(
                session,
                flow,
                pages,
                &batch_opts,
                Instant::now(),
                &mut |stage: Stage| match stage {
                    Stage::Waiting(p) => on_progress(Progress {
                        page: base.saturating_add(p.page),
                        total: grand_total,
                        ..p
                    }),
                    Stage::Skipped(setting) => on_skipped(setting),
                    Stage::Rows => {}
                },
            )
            .await?;
            done += batch;
        }
        return Ok(());
    }

    one_job(
        session,
        flow,
        pages,
        opts,
        started,
        &mut |stage: Stage| match stage {
            Stage::Waiting(p) => on_progress(p),
            Stage::Skipped(setting) => on_skipped(setting),
            Stage::Rows => {}
        },
    )
    .await
}

/// Send a step that is answered accepted-or-refused, sending it again while
/// the answer is a refusal.
///
/// `0x00` does not only mean "no": the firmware also answers it for "not yet",
/// while the previous label is still feeding out. Ignoring that byte is what
/// made the second label of a run silently never print on a D110_M - the
/// settings and `PrintStart` were all refused, a whole page was streamed into
/// a printer with no job open, and the job then waited out its deadline for a
/// page counter that could never move. The vendor's own sender resends on the
/// same byte, ten times, which is where the default comes from.
///
/// Only a bare `0x00` counts. A longer reply belongs to some other flow's
/// answer for this command and is passed back untouched, so a printer this has
/// never run against cannot be blocked by a byte that means something else to
/// it.
async fn accepted_step(
    session: &Session,
    frame: relabel_proto::Frame,
    wait: Duration,
    step: &'static str,
    t: &Timeouts,
    started: Instant,
    job_budget: Duration,
) -> Result<relabel_proto::Frame, JobError> {
    let attempts = t.refusals.max(1);
    for attempt in 1..=attempts {
        check_deadline(started, job_budget)?;
        let remaining = job_budget.saturating_sub(started.elapsed());
        let reply = session.request(frame.clone(), wait.min(remaining)).await?;
        if reply.data != [0x00] {
            return Ok(reply);
        }
        if attempt < attempts {
            check_deadline(started, job_budget)?;
            let rem = job_budget.saturating_sub(started.elapsed());
            tokio::time::sleep(t.refusal_gap.min(rem)).await;
        }
    }
    Err(JobError::Refused { step })
}

/// Validate every page's dimensions and row packet wire lengths against the
/// protocol frame ceiling and the session's single-write limit before sending
/// setup or `PrintStart` frames.
fn check_page_frames(session: &Session, pages: &[EncodedPage]) -> Result<(), JobError> {
    let max = session.max_write();
    for page in pages {
        if page.rows == 0 || page.cols == 0 || page.frames.is_empty() {
            return Err(
                crate::SessionError::from(relabel_proto::ProtoError::InvalidValue {
                    what: "empty page",
                    value: 0,
                })
                .into(),
            );
        }
        for frame in &page.frames {
            if frame.data.len() > relabel_proto::MAX_PAYLOAD {
                return Err(
                    crate::SessionError::from(relabel_proto::ProtoError::PayloadTooLong(
                        frame.data.len(),
                    ))
                    .into(),
                );
            }
            let len = crate::session::wire_len(frame);
            if len > max {
                return Err(
                    crate::SessionError::from(crate::TransportError::FrameTooLarge {
                        frame: len,
                        max,
                    })
                    .into(),
                );
            }
        }
    }
    Ok(())
}

/// One complete start-to-`PrintEnd` cycle.
async fn one_job(
    session: &Session,
    flow: PrintFlow,
    pages: &[EncodedPage],
    opts: &PrintOptions,
    started: Instant,
    on_stage: &mut impl FnMut(Stage),
) -> Result<(), JobError> {
    let total: u16 = pages
        .iter()
        .map(|_| opts.copies)
        .fold(0u16, |a, b| a.saturating_add(b));

    let result = run(session, flow, pages, opts, total, started, on_stage).await;

    // Always, on every path. See the module note.
    let end = session
        .request(payload::print_end(), opts.timeouts.print_end)
        .await;
    after_print_end(session, flow).await;

    match (result, end) {
        (Err(e), Err(end_err))
            if !matches!(
                e,
                JobError::Session(crate::SessionError::Transport(_) | crate::SessionError::Ended)
            ) && matches!(
                end_err,
                crate::SessionError::Transport(_) | crate::SessionError::Ended
            ) =>
        {
            Err(end_err.into())
        }
        (Err(e), _) => Err(e),
        (Ok(()), Ok(reply)) if reply.data == [0x00] => Err(JobError::Refused { step: "PrintEnd" }),
        (Ok(()), Ok(_)) => Ok(()),
        (Ok(()), Err(e)) if !e.is_unsupported() => Err(e.into()),
        (Ok(()), Err(_)) => Ok(()),
    }
}

async fn run(
    session: &Session,
    flow: PrintFlow,
    pages: &[EncodedPage],
    opts: &PrintOptions,
    total: u16,
    started: Instant,
    on_stage: &mut impl FnMut(Stage),
) -> Result<(), JobError> {
    let t = &opts.timeouts;

    // Settings first, in the order this flow wants them. A setting the printer
    // answers with a frame of command 0x00 (not supported) is skipped, and the
    // skip is reported, so a caller that chose the value can say it was not
    // taken; a 0xDB fault report fails the job before any row is sent, and
    // PrintEnd still follows. (A bare 0x00 byte in the setting's own reply is a
    // refusal, sent again by `accepted_step`.)
    let density = payload::set_density(opts.density);
    let label_type = payload::set_label_type(opts.label_type);
    let density = (density, "SetDensity", Setting::Density);
    let label_type = (label_type, "SetLabelType", Setting::LabelType);
    let ordered = if flow.label_type_before_density() {
        [label_type, density]
    } else {
        [density, label_type]
    };
    let budget = budget(t, pages.len());
    for (f, step, setting) in ordered {
        match accepted_step(session, f, t.settings, step, t, started, budget).await {
            Ok(_) => {}
            Err(JobError::Session(e)) if e.is_unsupported() => on_stage(Stage::Skipped(setting)),
            Err(e) => return Err(e),
        }
    }

    let start = match flow {
        PrintFlow::Base | PrintFlow::Mid => payload::print_start::simple(),
        PrintFlow::High => payload::print_start::with_pages(total),
        PrintFlow::V4 => payload::print_start::b1(total, opts.color),
        PrintFlow::V5 => payload::print_start::v4(total, opts.color, 0, 0),
    };
    accepted_step(
        session,
        start,
        t.print_start,
        "PrintStart",
        t,
        started,
        budget,
    )
    .await?;

    // This flow's printers eat the first packet after PrintStart. Give them
    // something disposable so the one that gets eaten is not a real command.
    if flow.needs_sacrificial_sends() {
        let _ = session.send_oneway(payload::print_status()).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Subscribe before uploading rows so coalesced PageEnd + PageIndex frames
    // and mid-upload 0xDB printer errors are queued instead of dropped.
    let mut events = session.events();
    for page in pages {
        check_deadline(started, budget)?;

        if flow.uses_print_clear() {
            let r = session.request(payload::print_clear(), t.default).await?;
            refused(&r, "PrintClear")?;
        }

        if flow.uses_page_start() {
            let r = session.request(payload::page_start(), t.page_start).await?;
            refused(&r, "PageStart")?;
        }

        let geometry = match flow {
            PrintFlow::Base | PrintFlow::Mid => {
                payload::set_page_size::rows_cols(page.rows, page.cols)
            }
            PrintFlow::High | PrintFlow::V4 => {
                payload::set_page_size::rows_cols_copies(page.rows, page.cols, opts.copies)
            }
            PrintFlow::V5 => payload::set_page_size::v4(page.rows, page.cols, opts.copies, true, 0),
        };
        session.request(geometry, t.default).await?;

        if flow.copies_in_print_quantity() {
            session
                .request(payload::print_quantity(opts.copies), t.default)
                .await?;
        }

        on_stage(Stage::Rows);
        session
            .send_bulk_until(&page.frames, started + budget)
            .await?;

        let r = session.request(payload::page_end(), t.page_end).await?;
        refused(&r, "PageEnd")?;
    }

    wait_for_pages(session, &mut events, total, started, budget, opts, on_stage).await
}

/// The second discarded packet, sent after `PrintEnd`.
///
/// Separate from [`run`] because `PrintEnd` is issued by the caller on every
/// path, including the failure one, and this has to follow it.
pub(crate) async fn after_print_end(session: &Session, flow: PrintFlow) {
    if flow.needs_sacrificial_sends() {
        let _ = session
            .send_oneway(payload::heartbeat(
                relabel_proto::payload::HeartbeatKind::Advanced2,
            ))
            .await;
    }
}

/// What a job is allowed, in total: the per-page ceiling times the pages it
/// carries. One ceiling for a whole job would fail a long run part way
/// through, and the run is the thing worth protecting.
fn budget(t: &Timeouts, pages: usize) -> Duration {
    t.job
        .saturating_mul(u32::try_from(pages.max(1)).unwrap_or(u32::MAX))
}

/// Wait until the printer's page counter reaches `total`.
///
/// Two sources agree on this number and either is enough: the counter the
/// printer volunteers, and the counter in a polled status reply. Listening for
/// both means a flow that only volunteers it and a flow that only answers polls
/// are handled by the same code.
async fn wait_for_pages(
    session: &Session,
    events: &mut tokio::sync::broadcast::Receiver<PrinterEvent>,
    total: u16,
    started: Instant,
    budget: Duration,
    opts: &PrintOptions,
    on_stage: &mut impl FnMut(Stage),
) -> Result<(), JobError> {
    let t = &opts.timeouts;
    let mut last_page = 0u16;

    loop {
        check_deadline(started, budget)?;

        // Anything the printer volunteered since the last poll.
        loop {
            match timeout(Duration::from_millis(0), events.recv()).await {
                Ok(Ok(PrinterEvent::PageIndex(p))) => {
                    last_page = last_page.max(p);
                    on_stage(Stage::Waiting(Progress {
                        page: last_page,
                        total,
                        print_percent: 0,
                        feed_percent: 0,
                    }));
                }
                Ok(Ok(PrinterEvent::Error(code))) => {
                    return Err(crate::SessionError::Printer(code).into());
                }
                Ok(Ok(_)) => continue,
                // A slow consumer that lagged has missed events, not failed.
                Ok(Err(RecvError::Lagged(_))) => continue,
                Ok(Err(RecvError::Closed)) => break,
                Err(_) => break,
            }
        }
        if last_page >= total {
            return Ok(());
        }

        match session.request(payload::print_status(), t.status).await {
            Ok(f) => {
                let st = PrintStatus::parse(&f.data).map_err(crate::SessionError::from)?;
                if let Some(code) = st.error {
                    return Err(crate::SessionError::Printer(code).into());
                }
                last_page = last_page.max(st.page);
                on_stage(Stage::Waiting(Progress {
                    page: last_page,
                    total,
                    print_percent: st.print_progress,
                    feed_percent: st.feed_progress,
                }));
                // Deliberately `>=` and not `==`: a printer that overshoots or
                // reports a page we did not count must still end the job.
                if last_page >= total {
                    return Ok(());
                }
            }
            // Some flows never answer a status poll; the volunteered counter is
            // the only signal, so silence here is not fatal.
            Err(crate::SessionError::Timeout { .. }) => {}
            Err(e) if e.is_unsupported() => {}
            Err(e) => return Err(e.into()),
        }

        tokio::time::sleep(t.poll_interval).await;
    }
}

fn refused(reply: &relabel_proto::Frame, step: &'static str) -> Result<(), JobError> {
    if relabel_proto::parse::accepted(&reply.data) {
        Ok(())
    } else {
        Err(JobError::Refused { step })
    }
}

fn check_deadline(started: Instant, job: Duration) -> Result<(), JobError> {
    if started.elapsed() >= job {
        Err(JobError::DeadlineExceeded {
            ms: job.as_millis() as u64,
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relabel_proto::models;

    fn identity(model_id: Option<u16>) -> Identity {
        let candidates: Vec<_> = model_id
            .map(models::by_wire_id)
            .into_iter()
            .flatten()
            .collect();
        Identity {
            model_id,
            model: candidates.first().copied(),
            candidates,
            ..Identity::default()
        }
    }

    /// relabel-cli's `label.rs`, spelled out as it was there before the
    /// command line called [`PrintOptions::chosen`].
    fn cli_formula(id: &Identity, density: Option<u8>) -> PrintOptions {
        let model = id.model;
        PrintOptions {
            density: density.or(model.map(|m| m.density.2)).unwrap_or(2),
            label_type: model
                .and_then(|m| m.label_types.first().copied())
                .unwrap_or(LabelType::Gap),
            copies: 1,
            ..PrintOptions::default()
        }
        .for_model(id.model_id)
    }

    #[test]
    fn for_identity_is_the_cli_formula() {
        let d110_m = PrintOptions::for_identity(&identity(Some(2320)), None);
        assert_eq!(d110_m.density, 3);
        assert_eq!(d110_m.label_type, LabelType::Gap);
        assert_eq!(d110_m.copies, 1);
        assert_eq!(d110_m.copies_per_job, None);

        let d110 = PrintOptions::for_identity(&identity(Some(2304)), None);
        assert_eq!(d110.density, 2);
        assert_eq!(d110.copies_per_job, Some(1));

        let nothing = PrintOptions::for_identity(&identity(None), None);
        assert_eq!(nothing.density, 2);
        assert_eq!(nothing.label_type, LabelType::Gap);

        let chosen = PrintOptions::for_identity(&identity(Some(2320)), Some(5));
        assert_eq!(chosen.density, 5);

        for model_id in [Some(2320), Some(2304), Some(2305), Some(9999), None] {
            for density in [None, Some(1), Some(5)] {
                let id = identity(model_id);
                assert_eq!(
                    PrintOptions::for_identity(&id, density),
                    cli_formula(&id, density),
                    "model {model_id:?}, density {density:?}"
                );
            }
        }
    }

    /// The command line's proven path, held: for every model in the registry,
    /// every density inside its range and no density at all give exactly the
    /// options the old inline formula gave, so the frames are the same; and
    /// every density outside it is refused rather than sent.
    #[test]
    fn chosen_is_the_old_formula_inside_the_range_and_refused_outside_it() {
        let mut ids: Vec<u16> = models::MODELS
            .iter()
            .flat_map(|m| m.wire_ids.iter().copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        assert!(ids.len() >= 70, "{} wire ids", ids.len());
        for wire in ids {
            let id = identity(Some(wire));
            let m = id.model.expect("a registry id has a model");
            let (min, max, default) = m.density;
            assert!((min..=max).contains(&default), "{}", m.name);
            let nothing = PrintOptions::chosen(&id, Chosen::default()).expect("nothing chosen");
            assert_eq!(nothing, cli_formula(&id, None), "{}", m.name);
            for density in min..=max {
                let chosen = Chosen {
                    density: Some(density),
                    label_type: None,
                };
                let got = PrintOptions::chosen(&id, chosen).expect("inside the range");
                assert_eq!(
                    got,
                    cli_formula(&id, Some(density)),
                    "{} at density {density}",
                    m.name
                );
            }
            for density in (0..min).chain(max.saturating_add(1)..=u8::MAX) {
                let chosen = Chosen {
                    density: Some(density),
                    label_type: None,
                };
                let refused = PrintOptions::chosen(&id, chosen).map(|o| o.density);
                assert_eq!(
                    refused,
                    Err(BadSetting::Density {
                        model: m.name,
                        density,
                        min,
                        max
                    }),
                    "{} at density {density}",
                    m.name
                );
                // The range in words, or the one density a model has.
                let words = refused.unwrap_err().to_string();
                let range = if min == max {
                    format!("is not the {}'s one density, {min}", m.name)
                } else {
                    format!("is outside the {}'s range, {min} to {max}", m.name)
                };
                assert_eq!(words, format!("density {density} {range}"));
            }
        }
        // No model: nothing chosen is the old formula's density 2 and gaps, and
        // anything chosen is refused, with nothing to check it against.
        let id = identity(None);
        let nothing = PrintOptions::chosen(&id, Chosen::default()).unwrap();
        assert_eq!(nothing, cli_formula(&id, None));
        for chosen in [
            Chosen {
                density: Some(3),
                label_type: None,
            },
            Chosen {
                density: None,
                label_type: Some(LabelType::Gap),
            },
        ] {
            assert_eq!(
                PrintOptions::chosen(&id, chosen).map(|o| o.density),
                Err(BadSetting::NoModel)
            );
        }
    }

    /// The D110_M, the one printer this has run on: 1 to 5, default 3; gaps or
    /// transparent, default gaps; never continuous tape. Beside it, the D110's
    /// narrower range and the ET10's single density in words.
    #[test]
    fn the_d110_m_takes_densities_1_to_5_and_two_label_types() {
        let m = models::lookup(2320);
        assert_eq!(m.map(|m| m.name), Some("D110_M"));
        assert_eq!(
            models::by_wire_id(2320).count(),
            1,
            "2320 is the D110_M alone"
        );
        assert_eq!(
            Settings::defaults(m),
            Settings {
                density: 3,
                label_type: LabelType::Gap
            }
        );
        let pick = |density, label_type| {
            Settings::choose(
                m,
                Chosen {
                    density,
                    label_type,
                },
            )
        };
        assert_eq!(
            pick(Some(5), Some(LabelType::Transparent)),
            Ok(Settings {
                density: 5,
                label_type: LabelType::Transparent
            })
        );
        assert_eq!(
            pick(Some(1), None),
            Ok(Settings {
                density: 1,
                label_type: LabelType::Gap
            })
        );
        let six = pick(Some(6), None).unwrap_err();
        assert_eq!(
            six.to_string(),
            "density 6 is outside the D110_M's range, 1 to 5"
        );
        let tape = pick(None, Some(LabelType::Continuous)).unwrap_err();
        assert_eq!(
            tape,
            BadSetting::LabelType {
                model: "D110_M",
                label_type: LabelType::Continuous
            }
        );
        assert_eq!(
            tape.to_string(),
            "label type 3 (Continuous) is not one the D110_M lists"
        );
        // The D110 is 1 to 3, so 5 is refused on it, where for_identity sends it.
        let d110 = models::lookup(2304);
        assert_eq!(
            Settings::choose(
                d110,
                Chosen {
                    density: Some(5),
                    label_type: None
                }
            )
            .unwrap_err()
            .to_string(),
            "density 5 is outside the D110's range, 1 to 3"
        );
        // The ET10 has one density, 3, and says so rather than "3 to 3".
        let et10 = models::lookup(5376);
        assert_eq!(et10.map(|m| (m.name, m.density)), Some(("ET10", (3, 3, 3))));
        assert_eq!(
            Settings::choose(
                et10,
                Chosen {
                    density: Some(4),
                    label_type: None
                }
            )
            .unwrap_err()
            .to_string(),
            "density 4 is not the ET10's one density, 3"
        );
        assert_eq!(
            BadSetting::NoModel.to_string(),
            "relabel does not know this printer's model, so it has no density range or label \
             types to check a choice against"
        );
    }

    /// Every label type a model lists can be chosen on it, and nothing else.
    #[test]
    fn a_label_type_is_taken_only_from_the_models_own_list() {
        let all = [
            LabelType::Gap,
            LabelType::Black,
            LabelType::Continuous,
            LabelType::Hole,
            LabelType::Transparent,
            LabelType::PvcTag,
            LabelType::BlackMarkGap,
            LabelType::HeatShrinkTube,
        ];
        for m in models::MODELS.iter() {
            for t in all {
                let got = Settings::choose(
                    Some(m),
                    Chosen {
                        density: None,
                        label_type: Some(t),
                    },
                );
                assert_eq!(got.is_ok(), m.label_types.contains(&t), "{} {t:?}", m.name);
            }
        }
    }

    /// A choice is checked against `Identity::model`, the first of the models
    /// that share a wire id. On every shared id that model's range and label
    /// types lie inside every other candidate's, so whatever it allows suits
    /// whichever of them the printer is. That is why a B3S or a JCB3S reporting
    /// 256 is refused transparent labels, which both list: the A8, also 256,
    /// does not. The defaults are the first model's too, as they always were:
    /// on 256 the A8's black marks, and on 2305 the D110's density 2, where a
    /// Hi-D110's is 3.
    #[test]
    fn on_a_shared_id_the_first_model_allows_nothing_another_does_not() {
        let mut ids: Vec<u16> = models::MODELS
            .iter()
            .flat_map(|m| m.wire_ids.iter().copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut shared = Vec::new();
        for wire in ids {
            let all: Vec<_> = models::by_wire_id(wire).collect();
            let (first, rest) = all.split_first().expect("a registry id has a model");
            assert_eq!(identity(Some(wire)).model.map(|m| m.name), Some(first.name));
            for m in rest {
                let ((lo, hi, _), (min, max, _)) = (first.density, m.density);
                assert!(
                    min <= lo && hi <= max,
                    "{wire}: the {}'s {lo} to {hi} inside the {}'s {min} to {max}",
                    first.name,
                    m.name
                );
                for t in first.label_types {
                    assert!(
                        m.label_types.contains(t),
                        "{wire}: the {}'s {t:?} on the {}",
                        first.name,
                        m.name
                    );
                }
            }
            if !rest.is_empty() {
                shared.push(wire);
            }
        }
        assert_eq!(shared, [256, 512, 2305], "the shared ids");
        let a8 = identity(Some(256));
        assert_eq!(a8.model.map(|m| m.name), Some("A8"));
        let clear = Chosen {
            density: None,
            label_type: Some(LabelType::Transparent),
        };
        assert_eq!(
            PrintOptions::chosen(&a8, clear).unwrap_err(),
            BadSetting::LabelType {
                model: "A8",
                label_type: LabelType::Transparent
            }
        );
        assert_eq!(Settings::defaults(a8.model).label_type, LabelType::Black);
        assert_eq!(Settings::defaults(identity(Some(2305)).model).density, 2);
    }
}
