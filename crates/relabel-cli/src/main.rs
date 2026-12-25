//! Bring-up driver for NIIMBOT printers.
//!
//! Not a shipped binary. This is how the protocol stack gets pointed at real
//! hardware before there is a GUI, and how the questions that only a printer can
//! answer get answered: whether the counter bytes matter, whether pacing is
//! needed, whether a model silently caps a multi-copy job at one page.
//!
//! Every subcommand that talks to a printer accepts `--trace`, which dumps the
//! frames in both directions afterwards. That output is the single most useful
//! thing to attach to a bug report.

mod bitmap;
mod label;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use relabel_core::job::{
    BadSetting, Chosen, PrintOptions, Setting, Settings, Timeouts, print, print_saying,
};
use relabel_core::printer::Identity;
use relabel_core::transport::ble::{self, BleTransport};
use relabel_core::transport::serial::{self, SerialTransport};
use relabel_core::{Session, Transport, handshake};
use relabel_proto::{
    Frame, HeadSpec, PrintDirection, PrintFlow, encode_page,
    image::CountsMode,
    parse::{self, TagRead},
    payload,
};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "relabel-cli", about = "Bring-up driver for NIIMBOT printers")]
struct Cli {
    /// Match a printer by name or id substring. Without it, the first printer
    /// that looks like one is used.
    #[arg(long, global = true)]
    device: Option<String>,

    /// How long to scan for, in seconds (1..=300).
    #[arg(long, global = true, default_value = "4", value_parser = clap::value_parser!(u64).range(1..=300))]
    scan_secs: u64,

    /// Dump the protocol log when the command finishes.
    #[arg(long, global = true)]
    trace: bool,

    /// Milliseconds to wait between writes (0..=10000). Zero disables pacing.
    #[arg(long, global = true, value_parser = clap::value_parser!(u64).range(0..=10_000))]
    pace_ms: Option<u64>,

    /// Connect directly to a USB serial or paired Classic Bluetooth serial port
    /// (e.g. /dev/ttyUSB0, /dev/cu.usbserial-10, COM4) instead of scanning BLE.
    #[arg(long, global = true)]
    serial: Option<String>,

    /// Override the negotiated print flow (M5 escape hatch for untested models).
    #[arg(long, global = true, value_enum)]
    flow: Option<FlowArg>,

    /// Override the printer's printhead width in dots (M5 escape hatch for
    /// unknown or disputed models).
    #[arg(long, global = true, value_parser = clap::value_parser!(u16).range(8..=2048))]
    head_override: Option<u16>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum FlowArg {
    Base,
    Mid,
    High,
    V4,
    V5,
}

impl From<FlowArg> for PrintFlow {
    fn from(f: FlowArg) -> PrintFlow {
        match f {
            FlowArg::Base => PrintFlow::Base,
            FlowArg::Mid => PrintFlow::Mid,
            FlowArg::High => PrintFlow::High,
            FlowArg::V4 => PrintFlow::V4,
            FlowArg::V5 => PrintFlow::V5,
        }
    }
}

/// Mirrors [`PrintDirection`] so it can be a command-line value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Dir {
    Top,
    Left,
}

impl From<Dir> for PrintDirection {
    fn from(d: Dir) -> PrintDirection {
        match d {
            Dir::Top => PrintDirection::Top,
            Dir::Left => PrintDirection::Left,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// List Bluetooth devices in range.
    Scan {
        /// Show everything, not just devices whose name looks like a printer.
        #[arg(long)]
        all: bool,
    },
    /// List detected USB serial and Classic Bluetooth serial ports.
    Ports,
    /// Connect and report what the printer says about itself.
    Info,
    /// Read the label tag.
    Rfid,
    /// Poll the print status once.
    Status,
    /// Encode an image and print it.
    Print {
        /// The image to print: PNG, JPEG, BMP, GIF, WebP or SVG. An SVG's
        /// millimetres take the model's pitch; SVG text is refused.
        file: PathBuf,
        #[arg(long, default_value = "1")]
        copies: u16,
        /// Defaults to the model's own default. One outside the model's own
        /// range is refused, with the range, and nothing is printed.
        #[arg(long)]
        density: Option<u8>,
        /// Floyd-Steinberg by default: it reproduces tone across the whole
        /// range. Atkinson prints nothing at all for greys of about 224 and
        /// lighter, so a photograph's pale background would vanish.
        // The P3 print test in docs/RENDER-PLAN.md is what settles the
        // default for good; this is the measured choice until it runs.
        #[arg(long, value_enum, default_value = "floyd")]
        dither: bitmap::Dither,
        #[arg(long, default_value = "128")]
        threshold: u8,
        #[arg(long)]
        invert: bool,
        /// Encode and report, without connecting to anything.
        #[arg(long)]
        dry_run: bool,
        /// Assume this print head width for a dry run, in dots.
        #[arg(long, default_value = "96")]
        head: u16,
        /// Which axis lies across the head, for a dry run. `left` is what the
        /// D11/D110 family uses; a real print takes this from the model.
        #[arg(long, value_enum, default_value = "left")]
        direction: Dir,
        /// Send the three row counter bytes as zero, to test whether firmware
        /// checks them.
        #[arg(long)]
        zero_counters: bool,
        /// Print a text preview of the 1-bit result.
        #[arg(long)]
        preview: bool,
    },
    /// Print a millimetre ruler, to measure a label whose size is unknown.
    ///
    /// The printer never reports how long its labels are, so the label measures
    /// itself: the scale is rendered longer than the label can be, and wherever
    /// the paper runs out is the answer. Tick height encodes the scale and every
    /// centimetre is counted out in squares, so it reads without numerals.
    Ruler {
        /// How long a scale to render. Make it longer than the label.
        #[arg(long, default_value = "60")]
        length_mm: u16,
        /// Render and preview without printing.
        #[arg(long)]
        dry_run: bool,
        /// Assume this head width for a dry run, in dots.
        #[arg(long, default_value = "96")]
        head: u16,
        /// Which axis lies across the head, for a dry run.
        #[arg(long, value_enum, default_value = "left")]
        direction: Dir,
        #[arg(long)]
        preview: bool,
    },
    /// Print a .relabel file, once for each row of its data.
    ///
    /// Every row is bound, drawn and checked before anything connects, and a
    /// row that would print a wrong or missing mark stops the run there.
    Label {
        file: PathBuf,
        /// Rows to print, instead of the CSV file the label names.
        #[arg(long)]
        csv: Option<PathBuf>,
        /// The time `{dt}` prints, in RFC 3339 with its offset. Required when
        /// the label prints the time: `--now "$(date -Iseconds)"`.
        #[arg(long)]
        now: Option<String>,
        /// Copies of every label, on top of each row's `$times`.
        #[arg(long, default_value = "1")]
        copies: u16,
        /// Check every row, then stop without connecting.
        #[arg(long)]
        check: bool,
        /// Check, draw and encode every row, without connecting.
        #[arg(long)]
        dry_run: bool,
        /// Check against this head width, in dots, instead of the label's own.
        /// A real print checks against the printer's.
        #[arg(long)]
        head: Option<u16>,
        /// Which axis lies across the head, for --check and --dry-run.
        #[arg(long, value_enum, default_value = "left")]
        direction: Dir,
        /// Defaults to the model's own default. One outside the model's own
        /// range is refused, with the range, and nothing is printed.
        #[arg(long)]
        density: Option<u8>,
        /// Print a text preview of the first label.
        #[arg(long)]
        preview: bool,
    },
    /// Send a frame by hand: command byte, then payload, as hex.
    Raw {
        /// Command byte first, then the payload. For example `40 08` asks for
        /// the model id. Spaces are optional.
        hex: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run_cli().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {}", safe_terminal(&err.to_string()));
            let mut chain = err.chain().skip(1).peekable();
            if chain.peek().is_some() {
                eprintln!("\nCaused by:");
                for cause in chain {
                    eprintln!("    {}", safe_terminal(&cause.to_string()));
                }
            }
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run_cli() -> Result<()> {
    let cli = Cli::parse();
    let t = Timeouts::default();

    if matches!(cli.cmd, Cmd::Ports) {
        let ports = serial::list_ports();
        if ports.is_empty() {
            println!(
                "No USB serial or Bluetooth serial ports found. On Linux check dialout/uucp \
                 group membership; on Windows/macOS pair a Classic Bluetooth printer in OS \
                 settings first."
            );
        } else {
            for p in ports {
                println!(
                    "  {:<28} {}",
                    safe_terminal(&p.path),
                    safe_terminal(&p.label)
                );
            }
        }
        return Ok(());
    }

    // The one command that needs no printer at all.
    if let Cmd::Print {
        dry_run: true,
        file,
        head,
        direction,
        dither,
        threshold,
        invert,
        zero_counters,
        preview,
        ..
    } = &cli.cmd
    {
        return dry_run(
            file,
            &ImageOpts {
                head: *head,
                direction: (*direction).into(),
                dither: *dither,
                threshold: *threshold,
                invert: *invert,
                zero_counters: *zero_counters,
                preview: *preview,
            },
        );
    }

    if let Cmd::Ruler {
        dry_run: true,
        length_mm,
        head,
        direction,
        preview,
    } = &cli.cmd
    {
        let dir: PrintDirection = (*direction).into();
        let plane = build_ruler(*head, *length_mm, 203, dir)?;
        if *preview {
            println!("{}", bitmap::preview(&plane, 150));
        }
        let page = encode_page(&plane, &HeadSpec::new(*head, dir))?;
        println!(
            "{}x{} dots, {} frames, {} bytes on the wire.",
            page.cols,
            page.rows,
            page.frames.len(),
            page.wire_bytes()
        );
        return Ok(());
    }

    // A label is checked in full before anything connects.
    let prepared = match &cli.cmd {
        Cmd::Label {
            file,
            csv,
            now,
            copies,
            check,
            dry_run,
            head,
            direction,
            density,
            preview,
        } => match label::prepare(&label::Opts {
            file,
            csv: csv.as_deref(),
            now: now.as_deref(),
            copies: *copies,
            check: *check,
            dry_run: *dry_run,
            head: *head,
            direction: (*direction).into(),
            density: *density,
            preview: *preview,
        })? {
            None => return Ok(()),
            prepared => prepared,
        },
        _ => None,
    };

    // As `label` refuses it, and before anything connects: a job of no copies
    // would still start, send its rows and end.
    if let Cmd::Print { copies: 0, .. } = &cli.cmd {
        bail!("--copies 0 would print nothing");
    }

    let (session, link_info) = if let Some(path) = cli.serial.as_deref() {
        println!("Opening serial port {}...", safe_terminal(path));
        let mut transport = SerialTransport::open(path)?;
        if let Some(ms) = cli.pace_ms {
            transport.set_pace(Duration::from_millis(ms));
        }
        let max_write = transport.max_write();
        (
            Session::start(Box::new(transport)),
            format!("serial (max write {max_write} bytes)"),
        )
    } else {
        let adapter = ble::adapter().await?;

        if let Cmd::Scan { all } = cli.cmd {
            let found = ble::scan(&adapter, Duration::from_secs(cli.scan_secs)).await?;
            if found.is_empty() {
                println!("Nothing found. Is the printer switched on and not already connected?");
                return Ok(());
            }
            for d in &found {
                if !all && !d.likely_printer {
                    continue;
                }
                let rssi = d.rssi.map(|r| format!("{r} dBm")).unwrap_or_default();
                let mark = if d.likely_printer { "*" } else { " " };
                let name = d
                    .name
                    .as_deref()
                    .map(safe_terminal)
                    .unwrap_or_else(|| "(no name)".into());
                println!("{mark} {name:<28} {rssi:<10} {:?}", d.id);
            }
            if !all && !found.iter().any(|d| d.likely_printer) {
                println!("(no device looked like a printer; try --all)");
            }
            return Ok(());
        }

        // Everything else needs a connection.
        let found = ble::scan(&adapter, Duration::from_secs(cli.scan_secs)).await?;
        let want = cli.device.as_deref();
        let chosen = found
            .iter()
            .find(|d| match want {
                Some(w) => {
                    let hay = format!("{} {:?}", d.name.as_deref().unwrap_or(""), d.id);
                    hay.to_lowercase().contains(&w.to_lowercase())
                }
                None => d.likely_printer,
            })
            .ok_or_else(|| match want {
                Some(w) => anyhow::anyhow!("no device matched {w:?}. Try `relabel-cli scan --all`"),
                None => anyhow::anyhow!("no printer found. Try `relabel-cli scan --all`"),
            })?;

        println!(
            "Connecting to {}...",
            chosen
                .name
                .as_deref()
                .map(safe_terminal)
                .unwrap_or_else(|| "(no name)".into())
        );
        let peripheral = ble::find(&adapter, &chosen.id).await?;
        let mut transport = BleTransport::connect(peripheral).await?;
        if let Some(ms) = cli.pace_ms {
            transport.set_pace(Duration::from_millis(ms));
        }
        let mtu = transport.mtu();
        (Session::start(Box::new(transport)), format!("mtu {mtu}"))
    };

    let flow_override = cli.flow.map(PrintFlow::from);
    let head_override = cli.head_override;

    let result = match handshake(&session, &t).await {
        Ok(id) => {
            report_identity(&id, &link_info, flow_override, head_override);
            match prepared {
                Some(p) => p.print(&session, &id, flow_override, head_override).await,
                None => run(&cli, &session, &id, &t, flow_override, head_override).await,
            }
        }
        Err(e) => Err(e.into()),
    };

    if cli.trace {
        println!("\n--- protocol log ---");
        for e in session.trace().await {
            let dir = if e.outbound { "->" } else { "<-" };
            let hex: String = e.bytes.iter().map(|b| format!("{b:02x}")).collect();
            println!("{:>6}ms {dir} {:<22} {hex}", e.at_ms, e.name);
        }
    }
    session.close().await;
    result
}

async fn run(
    cli: &Cli,
    session: &Session,
    id: &Identity,
    t: &Timeouts,
    flow_override: Option<PrintFlow>,
    head_override: Option<u16>,
) -> Result<()> {
    let eff_flow = flow_override.unwrap_or_else(|| id.flow());
    match &cli.cmd {
        Cmd::Scan { .. }
        | Cmd::Ports
        | Cmd::Label { .. }
        | Cmd::Print { dry_run: true, .. }
        | Cmd::Ruler { dry_run: true, .. } => {
            unreachable!("handled earlier")
        }

        Cmd::Ruler {
            length_mm, preview, ..
        } => {
            let model = id.model;
            let head = head_override.unwrap_or_else(|| id.printhead_px());
            if head == 0 {
                bail!("this printer's head width is unknown; pass --head-override <dots>");
            }
            let dir = model.map(|m| m.direction).unwrap_or(PrintDirection::Top);
            let dpi = model.map(|m| m.dpi).unwrap_or(203);
            let plane = build_ruler(head, *length_mm, dpi, dir)?;
            if *preview {
                println!("{}", bitmap::preview(&plane, 150));
            }
            let page = encode_page(&plane, &HeadSpec::new(head, dir))?;
            println!(
                "Printing a {length_mm} mm scale: {}x{} dots, {} frames.",
                page.cols,
                page.rows,
                page.frames.len()
            );
            println!("Read off where the paper runs out - that is the label length.");
            let opts = checked_options(id, None)?;
            print(session, eff_flow, &[page], &opts, |_| {}).await?;
            println!("Done.");
            Ok(())
        }

        Cmd::Info => Ok(()),

        Cmd::Rfid => {
            match session
                .request(payload::rfid_info(), Duration::from_millis(600))
                .await
            {
                Ok(f) => match parse::RfidTag::parse(&f.data)? {
                    TagRead::NoTag => println!("No tag in the printer."),
                    TagRead::Tag(tag) => {
                        println!("  uuid       {}", tag.uuid_hex());
                        println!("  barcode    {}", safe_terminal(&tag.barcode));
                        println!("  serial     {}", safe_terminal(&tag.serial));
                        println!("  used       {} of {}", tag.used, tag.total);
                        println!("  type       {}", tag.consumable_type);
                        if let Some(c) = tag.capacity {
                            println!("  capacity   {c}");
                        }
                    }
                },
                Err(e) => {
                    // Silence is a normal third state here, not a failure.
                    println!("No tag information ({}).", safe_terminal(&e.to_string()));
                    if id.rfid_broken() {
                        println!(
                            "This model's registry lists firmware {} as one where the tag read \
                             does not work, so this is the firmware rather than the roll.",
                            safe_terminal(id.software.as_deref().unwrap_or("?"))
                        );
                    }
                }
            }
            Ok(())
        }

        Cmd::Status => {
            let f = session.request(payload::print_status(), t.status).await?;
            let s = parse::PrintStatus::parse(&f.data)?;
            println!("  page       {}", s.page);
            println!("  print      {}%", s.print_progress);
            println!("  feed       {}%", s.feed_progress);
            println!("  undecoded  {:02x?}", s.undocumented);
            if let Some(e) = s.error {
                println!("  error      {e}");
            }
            Ok(())
        }

        Cmd::Raw { hex } => {
            let bytes = parse_hex(hex)?;
            let (id_byte, data) = bytes
                .split_first()
                .context("give at least a command byte")?;
            let frame = Frame::new(*id_byte, data);
            match session.request(frame, t.default).await {
                Ok(r) => println!(
                    "<- {:02x} {}",
                    r.id,
                    r.data
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                ),
                Err(e) => println!("no reply: {}", safe_terminal(&e.to_string())),
            }
            Ok(())
        }

        Cmd::Print {
            file,
            copies,
            density,
            dither,
            threshold,
            invert,
            zero_counters,
            preview,
            ..
        } => {
            // Checked before anything is drawn or sent.
            let opts = PrintOptions {
                copies: *copies,
                ..checked_options(id, *density)?
            };
            if let Some(says) = unchecked_says(id, *density) {
                println!("{says}");
            }
            let model = id.model;
            let head = head_override.unwrap_or_else(|| id.printhead_px());
            let direction = model.map(|m| m.direction).unwrap_or(PrintDirection::Top);
            let dpmm = relabel_render::Dpmm::for_dpi(model.map(|m| m.dpi).unwrap_or(203));
            let plane = bitmap::load(file, head, direction, dpmm, *dither, *threshold, *invert)?;
            if *preview {
                println!("{}", bitmap::preview(&plane, 120));
            }

            let mut spec = HeadSpec::new(head, direction);
            if *zero_counters {
                spec.counts = CountsMode::ForceZero;
            }
            let page = encode_page(&plane, &spec)?;
            println!(
                "Encoding {}x{} dots into {} frames, {} bytes.",
                page.cols,
                page.rows,
                page.frames.len(),
                page.wire_bytes()
            );

            if opts.copies_per_job == Some(1) && *copies > 1 {
                println!(
                    "This model prints one label per job, so {copies} copies will go as \
                     {copies} separate jobs."
                );
            }
            println!(
                "Printing at density {} on {}, flow {:?}.",
                opts.density,
                opts.label_type.label(),
                eff_flow
            );

            let mut last = 0;
            let mut skipped = false;
            print_saying(
                session,
                eff_flow,
                &[page],
                &opts,
                |p| {
                    if p.page != last {
                        last = p.page;
                        println!("  page {} of {}", p.page, p.total);
                    }
                },
                |s| skipped |= s == Setting::Density,
            )
            .await?;
            println!("Done.");
            if let Some(says) = not_taken_says(id, *density, skipped) {
                println!("{says}");
            }
            Ok(())
        }
    }
}

/// The options a print on this printer goes with: the model's own density and
/// label type, or `--density` once it is checked against the model's range.
/// relabel-core's [`PrintOptions::chosen`] does the checking, so the editor's
/// Print and the command line refuse the same densities. With no `--density`
/// nothing is refused, which is how the ruler calls it. On a printer relabel
/// does not know the model of there is no range to check against, so
/// `--density` goes as given, as it always did, and [`unchecked_says`] says so.
pub(crate) fn checked_options(id: &Identity, density: Option<u8>) -> Result<PrintOptions> {
    let chosen = Chosen {
        density,
        label_type: None,
    };
    match PrintOptions::chosen(id, chosen) {
        Ok(opts) => Ok(opts),
        Err(BadSetting::NoModel) => Ok(PrintOptions::for_identity(id, density)),
        Err(bad @ BadSetting::Density { .. }) => {
            Err(anyhow::anyhow!("--{bad}, so nothing was printed"))
        }
        Err(bad) => Err(anyhow::anyhow!("{bad}")),
    }
}

/// Said before a print whose `--density` could not be checked, because relabel
/// does not know the printer's model.
pub(crate) fn unchecked_says(id: &Identity, density: Option<u8>) -> Option<String> {
    match (id.model, density) {
        (None, Some(d)) => Some(format!(
            "relabel does not know this printer's model, so --density {d} is sent unchecked."
        )),
        _ => None,
    }
}

/// Said after a print whose `--density` the printer answered "not supported",
/// as the editor says it: the label printed at the printer's own setting. A
/// density that is the default is not mentioned, since the printer's own value
/// may well be the default.
pub(crate) fn not_taken_says(id: &Identity, density: Option<u8>, skipped: bool) -> Option<String> {
    let d = density.filter(|d| skipped && *d != Settings::defaults(id.model).density)?;
    Some(format!(
        "The printer did not take density {d} and printed at its own setting."
    ))
}

#[allow(clippy::too_many_arguments)]
/// Render the calibration ruler to a 1-bit plane.
///
/// The scale is deliberately longer than the label: the whole point is that the
/// paper runs out part way through it.
fn build_ruler(
    head: u16,
    length_mm: u16,
    dpi: u16,
    dir: PrintDirection,
) -> Result<relabel_proto::BitPlane> {
    let length_px =
        relabel_render::Dpmm::for_dpi(dpi).dots_from_tenths_mm(i32::from(length_mm) * 10);
    let length_px = u16::try_from(length_px).with_context(|| {
        format!(
            "ruler length {length_mm} mm at {dpi} dpi exceeds maximum {} dots",
            u16::MAX
        )
    })?;
    let target = relabel_render::Target::for_label(head, length_px, dpi, dir)?;
    let grey = relabel_render::calibration::ruler(&target, dir == PrintDirection::Left)?;
    Ok(grey.threshold(128))
}

/// How an image becomes dots. Bundled because these travel together everywhere,
/// and an eight-argument call is an eight-argument bug waiting to happen.
struct ImageOpts {
    head: u16,
    direction: PrintDirection,
    dither: bitmap::Dither,
    threshold: u8,
    invert: bool,
    zero_counters: bool,
    preview: bool,
}

fn dry_run(file: &std::path::Path, o: &ImageOpts) -> Result<()> {
    // No model on a dry run: an SVG's millimetres are taken at 203 dpi.
    let plane = bitmap::load(
        file,
        o.head,
        o.direction,
        relabel_render::Dpmm::DPI_203,
        o.dither,
        o.threshold,
        o.invert,
    )?;
    if o.preview {
        println!("{}", bitmap::preview(&plane, 120));
    }
    let (head, direction) = (o.head, o.direction);
    let mut spec = HeadSpec::new(head, direction);
    if o.zero_counters {
        spec.counts = CountsMode::ForceZero;
    }
    let page = encode_page(&plane, &spec)?;
    println!(
        "{}x{} dots, {} frames, {} bytes on the wire.",
        page.cols,
        page.rows,
        page.frames.len(),
        page.wire_bytes()
    );
    // Throughput is dominated by the write count times the pace, not by bytes.
    let secs = page.frames.len() as f64 * 0.012;
    println!("Roughly {secs:.1}s of row streaming at a 10 ms pace.");
    println!("(dry run: assumed a {head} dot head, direction {direction:?})");
    Ok(())
}

fn report_identity(
    id: &Identity,
    link_info: &str,
    flow_override: Option<PrintFlow>,
    head_override: Option<u16>,
) {
    println!("  model      {}", safe_terminal(id.name()));
    if id.candidates.len() > 1 {
        let others: Vec<&str> = id.candidates.iter().skip(1).map(|m| m.name).collect();
        println!("             (this id also names {})", others.join(", "));
    }
    if let Some(m) = id.model_id {
        println!("  wire id    {m}");
    }
    println!(
        "  protocol   {}{}",
        id.protocol,
        if id.protocol_assumed {
            " (assumed)"
        } else {
            ""
        }
    );
    match flow_override {
        Some(f) => println!("  flow       {f:?} (override; default {:?})", id.flow()),
        None => println!("  flow       {:?}", id.flow()),
    }
    if let Some(px) = head_override {
        println!("  head       {px} dots (override)");
    } else if let Some(m) = id.model {
        println!("  head       {} dots at {} dpi", m.printhead_px, m.dpi);
        println!(
            "  density    {}..{}, default {}",
            m.density.0, m.density.1, m.density.2
        );
    }
    if let Some(s) = &id.serial {
        println!("  serial     {}", safe_terminal(s));
    }
    if let Some(s) = &id.software {
        println!("  firmware   {}", safe_terminal(s));
    }
    if let Some(s) = &id.hardware {
        println!("  hardware   {}", safe_terminal(s));
    }
    if let Some(b) = id.battery_percent {
        println!("  battery    about {b}%");
    }
    println!("  link       {link_info}");
    if let Some(st) = &id.status {
        // Surfaced rather than acted on: the exact meaning of these is not
        // confirmed, and clamping writes to a field we have guessed at would
        // break models this has never run against.
        println!(
            "  reported   packet<={} send<={} interval={}ms colour={}",
            st.single_packet_size, st.max_send_size, st.packet_interval, st.supports_color
        );
    }
    if !id.missing.is_empty() {
        println!("  unanswered {}", id.missing.join(", "));
    }
}

fn parse_hex(parts: &[String]) -> Result<Vec<u8>> {
    let joined: String = parts
        .join("")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if !joined.is_ascii() {
        bail!("hex must contain only ASCII hex digits");
    }
    if !joined.len().is_multiple_of(2) {
        bail!("hex needs an even number of digits");
    }
    (0..joined.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&joined[i..i + 2], 16)
                .with_context(|| format!("bad hex at offset {i}"))
        })
        .collect()
}

/// Escape ASCII/Unicode control characters and BiDi overrides so untrusted peer
/// names, serials, RFID fields, and file strings cannot inject terminal escape
/// sequences when printed to stdout.
pub(crate) fn safe_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        Identity, PrintOptions, checked_options, not_taken_says, parse_hex, unchecked_says,
    };
    use relabel_proto::{LabelType, models};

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

    /// `--density` is checked against the model's own range, through the same
    /// check the editor's Print uses, and refused with the range when outside
    /// it; with no `--density` the model's default goes, as before, and on a
    /// printer of no known model `--density` goes unchecked, as before.
    #[test]
    fn density_outside_the_models_range_is_refused_with_the_range() {
        let d110_m = identity(Some(2320));
        let opts = checked_options(&d110_m, None).unwrap();
        assert_eq!((opts.density, opts.label_type), (3, LabelType::Gap));
        // Inside the range, the whole of the options the old formula gave.
        assert_eq!(opts, PrintOptions::for_identity(&d110_m, None));
        for d in 1..=5 {
            let opts = checked_options(&d110_m, Some(d)).unwrap();
            assert_eq!(opts.density, d);
            assert_eq!(opts, PrintOptions::for_identity(&d110_m, Some(d)));
        }
        assert_eq!(
            checked_options(&d110_m, Some(6)).unwrap_err().to_string(),
            "--density 6 is outside the D110_M's range, 1 to 5, so nothing was printed"
        );
        assert_eq!(
            checked_options(&identity(Some(2304)), Some(5))
                .unwrap_err()
                .to_string(),
            "--density 5 is outside the D110's range, 1 to 3, so nothing was printed"
        );
        // A printer of no known model has no range: `--density` goes as given,
        // as it did before it was checked, and is said to be unchecked.
        let unknown = identity(Some(9999));
        assert_eq!(checked_options(&unknown, None).unwrap().density, 2);
        assert_eq!(unchecked_says(&unknown, None), None);
        for d in [0, 3, 9, 255] {
            let (opts, old) = (
                checked_options(&unknown, Some(d)).unwrap(),
                PrintOptions::for_identity(&unknown, Some(d)),
            );
            assert_eq!(opts.density, d);
            assert_eq!(opts, old);
        }
        assert_eq!(
            unchecked_says(&unknown, Some(3)).as_deref(),
            Some("relabel does not know this printer's model, so --density 3 is sent unchecked.")
        );
        assert_eq!(unchecked_says(&d110_m, Some(3)), None);
        // A model with one density says so, rather than "3 to 3".
        assert_eq!(
            checked_options(&identity(Some(5376)), Some(4))
                .unwrap_err()
                .to_string(),
            "--density 4 is not the ET10's one density, 3, so nothing was printed"
        );
    }

    /// A `--density` the printer answered "not supported" is said after the
    /// print, unless it was the model's default or the printer took it.
    #[test]
    fn a_density_not_taken_is_said_unless_it_is_the_default() {
        let d110_m = identity(Some(2320));
        assert_eq!(
            not_taken_says(&d110_m, Some(5), true).as_deref(),
            Some("The printer did not take density 5 and printed at its own setting.")
        );
        assert_eq!(not_taken_says(&d110_m, Some(5), false), None, "taken");
        assert_eq!(not_taken_says(&d110_m, Some(3), true), None, "the default");
        assert_eq!(not_taken_says(&d110_m, None, true), None, "nothing chosen");
        let d110 = identity(Some(2304));
        assert_eq!(
            not_taken_says(&d110, Some(2), true),
            None,
            "the D110's default"
        );
        assert!(not_taken_says(&d110, Some(3), true).is_some());
        let unknown = identity(Some(9999));
        assert_eq!(not_taken_says(&unknown, Some(2), true), None);
        assert!(not_taken_says(&unknown, Some(4), true).is_some());
    }

    #[test]
    fn hex_accepts_spaced_and_joined_forms() {
        let want = vec![0x40u8, 0x08];
        assert_eq!(parse_hex(&["40".into(), "08".into()]).unwrap(), want);
        assert_eq!(parse_hex(&["4008".into()]).unwrap(), want);
        assert_eq!(parse_hex(&["40 08".into()]).unwrap(), want);
    }

    #[test]
    fn hex_rejects_an_odd_digit_count() {
        assert!(parse_hex(&["400".into()]).is_err());
        assert!(parse_hex(&["zz".into()]).is_err());
    }

    #[test]
    fn hex_rejects_non_ascii_without_panicking() {
        assert!(parse_hex(&["€a".into()]).is_err());
        assert!(parse_hex(&["€€".into()]).is_err());
    }

    #[test]
    fn build_ruler_refuses_lengths_that_overflow_u16() {
        use super::build_ruler;
        use relabel_proto::PrintDirection;
        assert!(build_ruler(96, 8192, 203, PrintDirection::Left).is_err());
        assert!(build_ruler(96, 8193, 203, PrintDirection::Left).is_err());
        assert!(build_ruler(96, 5549, 300, PrintDirection::Left).is_err());
    }

    #[test]
    fn safe_terminal_escapes_ansi_control_and_bidi_sequences() {
        use super::safe_terminal;
        assert_eq!(safe_terminal("D110_M-1234"), "D110_M-1234");
        let hostile = "D110\x1b]0;pwned\x07\r\n\u{202e}fake";
        let cleaned = safe_terminal(hostile);
        assert!(!cleaned.chars().any(|c| c.is_control()));
        assert!(!cleaned.contains('\u{202e}'));
        assert!(cleaned.contains("\\u{1b}"));
    }
}
