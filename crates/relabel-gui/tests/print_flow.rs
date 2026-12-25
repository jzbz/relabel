//! The print pane and the printer link, driven through the probe window as an
//! operator and an assistive technology drive them.
//!
//! Every probe is wired by `relabel_gui::wire_window`, the one wiring the
//! application runs, with a printer link that keeps every order and hears only
//! what the test says it heard: nothing here touches Bluetooth, and nothing
//! prints - a Print is an order kept, and its job only the news the test says.
//! Every file a test writes is under the build's scratch space.

#[path = "support/mod.rs"]
mod support;

use i_slint_backend_testing::{AccessibleLiveness, AccessibleRole, ElementHandle};
use relabel_core::link::mock::{self, D110_M_NAME, MockDevice, MockOpener};
use relabel_core::link::{DeviceKey, Facts, Failure, Heard, LinkAfter, Order, Seen};
use relabel_core::{
    Chosen, HandshakeStep, JobError, Reached, RunEnd, RunNews, RunReport, SessionError, Setting,
    Settings, TransportError,
};
use relabel_gui::choose::Chooser;
use relabel_gui::plug::{NativePlug, Plug};
use relabel_gui::printing::{MAX_CHOICES, Sent, failure_says, job_says};
use relabel_gui::view::Opening;
use relabel_gui::{Started, start, wire_window};
use relabel_proto::payload::IDENTITY_READS;
use relabel_proto::{LabelType, PrinterErrorCode};
use relabel_render::GreyMap;
use relabel_render::document::{Element, ElementOrRaw, Label};
use relabel_render::target::Dpmm;
use slint::ComponentHandle;
use slint::platform::{Key, WindowEvent};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use support::{
    HeldPlug, IMAGES, InlineImporter, Scripted, art_label, button_of, down, field_of, find_button,
    frame_of, group_of, press, reference_label, rows_of, status_of, tmp_dir, type_text,
};

include!(concat!(env!("OUT_DIR"), "/ins-probe.rs"));

relabel_gui::impl_canvas_host!(InsProbe, ElRow);
relabel_gui::impl_ins_host!(InsProbe, InsSlot);
relabel_gui::impl_view_host!(InsProbe);
relabel_gui::impl_edit_host!(InsProbe, Tool, Grips);
relabel_gui::impl_file_host!(InsProbe, SizePreset, MediaForm);
relabel_gui::impl_print_host!(InsProbe, IssueRow, ChoiceRow);

type Wired = relabel_gui::Wired<InsProbe>;

/// The probe at scale 1 on the label at `path`, wired as the application wires it
/// with `plug` for the printer link, shown, with the change handlers the first
/// layout queued already run.
fn probe(path: &Path, plug: Rc<dyn Plug>) -> (InsProbe, Wired) {
    probe_on(start(Some(path)), plug, 1.0)
}

fn probe_on(started: Started, plug: Rc<dyn Plug>, scale: f32) -> (InsProbe, Wired) {
    probe_with(started, Rc::new(Scripted::default()), plug, scale)
}

fn probe_with(
    started: Started,
    chooser: Rc<dyn Chooser>,
    plug: Rc<dyn Plug>,
    scale: f32,
) -> (InsProbe, Wired) {
    support::ensure_platform();
    let ui = InsProbe::new().expect("the probe window");
    ui.window().dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    let importer = Rc::new(InlineImporter);
    let wired = wire_window(&ui, started, chooser, plug, importer, Opening::Fit);
    ui.show().expect("showing a headless window");
    settle();
    (ui, wired)
}

/// Run the change handlers a push queued, as the event loop would before the next
/// frame: the pane moves the keyboard in one (print.slint, `focus-serial`).
fn settle() {
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
}

/// A scratch directory holding the reference label as `a.relabel`, and the path of
/// each.
fn with_a(test: &str) -> (PathBuf, PathBuf) {
    with_label(test, &reference_label())
}

fn with_label(test: &str, label: &Label) -> (PathBuf, PathBuf) {
    let dir = tmp_dir(&format!("print_flow/{test}"));
    let a = dir.join("a.relabel");
    fs::write(&a, label.to_json().expect("the label saves")).expect("writing the label");
    (dir, a)
}

fn ctrl(ui: &InsProbe, k: &str) {
    press(ui.window(), k, false, true);
    settle();
}

fn key(ui: &InsProbe, k: Key) {
    press(ui.window(), k, false, false);
    settle();
}

/// A button's default action, which is how an assistive technology presses it.
fn activate(ui: &InsProbe, name: &str) {
    button_of(ui, name).invoke_accessible_default_action();
    settle();
}

fn hear(plug: &HeldPlug, heard: Heard) {
    plug.hear(heard);
    settle();
}

/// A text node's value, by the name it announces, inside the Preview pane.
fn pane_text(ui: &InsProbe, label: &str) -> String {
    let wanted = label.to_string();
    group_of(ui, "Print")
        .expect("the preview is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(move |h| h.accessible_label().is_some_and(|l| l == wanted.as_str()))
        .find_first()
        .unwrap_or_else(|| panic!("no text in the pane is called {label:?}"))
        .accessible_value()
        .unwrap_or_default()
        .to_string()
}

fn verdict(ui: &InsProbe) -> String {
    pane_text(ui, "Verdict")
}

fn heard_printer(key: u32, name: &str, heard: bool) -> Seen {
    Seen {
        key: DeviceKey(key),
        name: name.into(),
        heard,
        rssi: None,
    }
}

fn d110_m() -> Facts {
    mock::facts(2320, D110_M_NAME)
}

/// What a print on the D110_M sends with nothing chosen.
const D3_GAP: Settings = Settings {
    density: 3,
    label_type: LabelType::Gap,
};

/// The same, as Print orders it: the pane sends what it shows.
const D110_M_OWN: Chosen = Chosen {
    density: Some(3),
    label_type: Some(LabelType::Gap),
};

/// Control+P, Connect, one D110_M found, chosen, and connected on the first ticket.
fn connected(ui: &InsProbe, plug: &HeldPlug, facts: Facts) {
    ctrl(ui, "p");
    activate(ui, "Connect");
    hear(
        plug,
        Heard::Found {
            ticket: 1,
            seen: vec![heard_printer(0, &facts.name, true)],
        },
    );
    activate(ui, &facts.name);
    hear(plug, Heard::Ready { ticket: 1, facts });
}

/// Return held down: auto-repeat's presses with no release between them, each after
/// the change handlers the last one queued, as the event loop runs them.
fn hold_return(ui: &InsProbe) {
    for _ in 0..2 {
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Return.into(),
        });
        settle();
    }
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Return.into(),
    });
    settle();
}

/// From Close back one Tab stop: to the primary slot, when nothing is connected.
/// Connected to a printer relabel prints on, the job slot and Copies come
/// between.
fn back_to_primary(ui: &InsProbe) {
    press(ui.window(), Key::Tab, true, false);
    settle();
}

fn feed_of(wired: &Wired, id: u32) -> i32 {
    frame_of(wired.canvas.borrow().doc().label(), id).feed
}

/// No Bluetooth before Connect: opening the pane orders nothing, and Connect holds
/// the keyboard, so Return presses it.
#[test]
fn control_p_opens_the_preview_with_connect_holding_the_keyboard() {
    let (_dir, a) = with_a("control_p");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    let pane = group_of(&ui, "Print").expect("the preview is shown");
    let verdict = pane
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Verdict"))
        .find_first()
        .expect("the verdict");
    assert_eq!(
        verdict.accessible_live_region(),
        Some(AccessibleLiveness::Polite)
    );
    assert!(
        verdict
            .accessible_value()
            .is_some_and(|v| v.starts_with("Nothing is refused.")),
        "{:?}",
        verdict.accessible_value()
    );
    assert_eq!(plug.orders(), [], "nothing is sent before Connect");
    key(&ui, Key::Return);
    assert_eq!(plug.orders(), [(1, Order::Find { secs: 4 })]);
    assert!(group_of(&ui, "Print").is_some());
}

/// The preview covers the digits in a field: the file command commits it first.
#[test]
fn control_p_from_a_field_commits_the_field_first() {
    let (_dir, a) = with_a("control_p_field");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug);
    key(&ui, Key::Tab);
    key(&ui, Key::F6);
    key(&ui, Key::Tab);
    type_text(ui.window(), "37");
    ctrl(&ui, "p");
    assert_eq!(feed_of(&wired, 1), 37);
    let proof = wired.prints.proof().expect("a proof was drawn");
    assert_eq!(proof.rev, wired.canvas.borrow().doc().revision());
    assert!(group_of(&ui, "Print").is_some());
}

#[test]
fn connect_orders_a_scan_and_one_printer_requires_choice_before_opening() {
    let (_dir, a) = with_a("connect_one");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    activate(&ui, "Connect");
    assert_eq!(plug.orders(), [(1, Order::Find { secs: 4 })]);
    assert_eq!(ui.get_status(), "Looking for printers.");
    assert_eq!(ui.get_printer_line(), "Looking for printers");
    hear(
        &plug,
        Heard::Found {
            ticket: 1,
            seen: vec![heard_printer(7, D110_M_NAME, true)],
        },
    );
    // Single discovered printer must wait for explicit choice rather than
    // auto-connecting unasked.
    assert_eq!(plug.orders(), [(1, Order::Find { secs: 4 })]);
    assert_eq!(ui.get_status(), "Found 1 printer: choose it to connect.");
    assert_eq!(
        ui.get_printer_line(),
        format!("Choose a printer ({})", relabel_gui::chord("P"))
    );
    activate(&ui, D110_M_NAME);
    assert_eq!(
        plug.orders().last(),
        Some(&(1, Order::Open { key: DeviceKey(7) }))
    );
    assert_eq!(ui.get_status(), "Connecting to D110_M-GB28010920.");
    assert_eq!(
        pane_text(&ui, "Printer link"),
        "Connecting to D110_M-GB28010920 (up to 15 seconds)"
    );
}

/// Return on Connect, then Return again or Return held down: the primary slot is
/// Stop waiting by then, and the keyboard has left it for Close, so the second
/// press closes the pane and the scan goes on behind it.
#[test]
fn return_twice_or_held_on_connect_closes_the_pane_and_never_stops_the_scan() {
    for held in [false, true] {
        let (_dir, a) = with_a(&format!("return_twice_{held}"));
        let plug = Rc::new(HeldPlug::default());
        let (ui, _wired) = probe(&a, plug.clone());
        ctrl(&ui, "p");
        if held {
            hold_return(&ui);
        } else {
            key(&ui, Key::Return);
            assert_eq!(plug.orders(), [(1, Order::Find { secs: 4 })]);
            key(&ui, Key::Return);
        }
        assert_eq!(
            plug.orders(),
            [(1, Order::Find { secs: 4 })],
            "held {held}: nothing was stopped"
        );
        assert!(
            group_of(&ui, "Print").is_none(),
            "held {held}: Return pressed Close"
        );
        assert_eq!(ui.get_printer_line(), "Looking for printers");
        assert_eq!(ui.get_status(), "Looking for printers.");
    }
}

/// Choosing a printer moves the keyboard to Close so a second Return never stops
/// the connect it just started.
#[test]
fn choosing_one_printer_takes_the_keyboard_off_stop_waiting() {
    let (_dir, a) = with_a("opened_unasked");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    key(&ui, Key::Return);
    // Back to the primary slot, which is Stop waiting while it looks.
    back_to_primary(&ui);
    hear(
        &plug,
        Heard::Found {
            ticket: 1,
            seen: vec![heard_printer(7, D110_M_NAME, false)],
        },
    );
    // Focus landed on the single printer choice: first Return chooses it,
    // second Return presses Close instead of Stop waiting.
    key(&ui, Key::Return);
    assert_eq!(
        plug.orders().last(),
        Some(&(1, Order::Open { key: DeviceKey(7) }))
    );
    key(&ui, Key::Return);
    assert!(
        !plug.orders().iter().any(|(_, o)| *o == Order::StopWaiting),
        "{:?}",
        plug.orders()
    );
    assert!(group_of(&ui, "Print").is_none(), "Return pressed Close");
    assert_eq!(ui.get_printer_line(), "Connecting to D110_M-GB28010920");
}

/// Return on Stop waiting, then Return again or Return held down: the primary slot
/// is Connect by then, and the keyboard has left it for Close, so the second press
/// closes the pane and never starts the scan the first one stopped.
#[test]
fn return_twice_or_held_on_stop_waiting_closes_the_pane_and_never_looks_again() {
    for held in [false, true] {
        let (_dir, a) = with_a(&format!("stop_twice_{held}"));
        let plug = Rc::new(HeldPlug::default());
        let (ui, _wired) = probe(&a, plug.clone());
        ctrl(&ui, "p");
        key(&ui, Key::Return);
        back_to_primary(&ui);
        let stopped = [(1, Order::Find { secs: 4 }), (2, Order::StopWaiting)];
        if held {
            hold_return(&ui);
        } else {
            key(&ui, Key::Return);
            assert_eq!(plug.orders(), stopped);
            assert_eq!(ui.get_status(), "Stopped looking for printers.");
            key(&ui, Key::Return);
        }
        assert_eq!(plug.orders(), stopped, "held {held}: nothing more was sent");
        assert!(
            group_of(&ui, "Print").is_none(),
            "held {held}: Return pressed Close"
        );
        assert_eq!(ui.get_printer_line(), "No printer connected");
    }
}

/// Return on Cancel while choosing, then Return again or Return held down: Cancel is
/// Connect by then, and the keyboard has left it for Close.
#[test]
fn return_twice_or_held_on_cancel_closes_the_pane_and_never_looks_again() {
    for held in [false, true] {
        let (_dir, a) = with_a(&format!("cancel_twice_{held}"));
        let plug = Rc::new(HeldPlug::default());
        let (ui, _wired) = probe(&a, plug.clone());
        ctrl(&ui, "p");
        activate(&ui, "Connect");
        hear(
            &plug,
            Heard::Found {
                ticket: 1,
                seen: vec![
                    heard_printer(3, "B21-X", true),
                    heard_printer(5, D110_M_NAME, true),
                ],
            },
        );
        // From the first printer, past the second, to Cancel.
        key(&ui, Key::Tab);
        key(&ui, Key::Tab);
        if held {
            hold_return(&ui);
        } else {
            key(&ui, Key::Return);
            assert_eq!(ui.get_status(), "No printer was chosen.");
            key(&ui, Key::Return);
        }
        assert_eq!(
            plug.orders(),
            [(1, Order::Find { secs: 4 })],
            "held {held}: nothing more was sent"
        );
        assert!(
            group_of(&ui, "Print").is_none(),
            "held {held}: Return pressed Close"
        );
        assert_eq!(ui.get_printer_line(), "No printer connected");
    }
}

/// News that turns the primary slot into Connect under the keyboard - none found, a
/// failure while looking or connecting, a dropped link - moves the keyboard to
/// Close, so a Return meant to stop the wait, or to disconnect, starts no scan.
#[test]
fn news_that_turns_the_primary_slot_into_connect_takes_the_keyboard_off_it() {
    let one = || Heard::Found {
        ticket: 1,
        seen: vec![heard_printer(7, D110_M_NAME, true)],
    };
    let cases: [(&str, Vec<Heard>, Heard); 4] = [
        (
            "none found",
            vec![],
            Heard::Found {
                ticket: 1,
                seen: vec![],
            },
        ),
        (
            "a failure while looking",
            vec![],
            Heard::Failed {
                ticket: 1,
                failure: Failure::NoAdapter,
            },
        ),
        (
            "a failure while connecting",
            vec![one()],
            Heard::Failed {
                ticket: 1,
                failure: Failure::DroppedWhileConnecting {
                    name: D110_M_NAME.into(),
                },
            },
        ),
        (
            "a dropped link",
            vec![
                one(),
                Heard::Ready {
                    ticket: 1,
                    facts: d110_m(),
                },
            ],
            Heard::Dropped { ticket: 1 },
        ),
    ];
    for (i, (how, before, news)) in cases.into_iter().enumerate() {
        let (_dir, a) = with_a(&format!("news_moves_{i}"));
        let plug = Rc::new(HeldPlug::default());
        let (ui, _wired) = probe(&a, plug.clone());
        ctrl(&ui, "p");
        key(&ui, Key::Return);
        for h in before {
            let choose = matches!(&h, Heard::Found { seen, .. } if !seen.is_empty());
            hear(&plug, h);
            if choose {
                activate(&ui, D110_M_NAME);
            }
        }
        // Stop waiting; or Disconnect once connected, past Print and Copies.
        back_to_primary(&ui);
        if how == "a dropped link" {
            back_to_primary(&ui);
            back_to_primary(&ui);
        }
        hear(&plug, news);
        assert_eq!(ui.get_printer_line(), "No printer connected", "{how}");
        let sent = plug.orders();
        key(&ui, Key::Return);
        assert_eq!(plug.orders(), sent, "{how}: nothing more was sent");
        assert!(
            group_of(&ui, "Print").is_none(),
            "{how}: Return pressed Close"
        );
    }
}

/// The pane's image is the proof's plane, dot for dot: every pixel read back
/// from what the window was handed, at the whole number of pixels a dot the
/// pane chose.
fn shows_the_plane(ui: &InsProbe, plane: &relabel_proto::BitPlane) {
    let px = ui.get_preview_plane().to_rgb8().expect("an RGB image");
    let k = px.width() as usize / usize::from(plane.width());
    assert!(k >= 1, "shown at a whole number of pixels a dot");
    assert_eq!(px.width() as usize, usize::from(plane.width()) * k);
    assert_eq!(px.height() as usize, usize::from(plane.height()) * k);
    let (w, bytes) = (px.width() as usize, px.as_bytes());
    let mut inked = 0;
    for y in 0..plane.height() {
        for x in 0..plane.width() {
            let at = (usize::from(y) * k * w + usize::from(x) * k) * 3;
            let ink = bytes[at] < 128;
            assert_eq!(ink, plane.get(x, y), "dot ({x}, {y})");
            inked += usize::from(ink);
        }
    }
    assert!(inked > 0, "the label prints something");
}

/// The pane's grey half is `grey`, dot for dot: every pixel's three bytes read
/// back as its dot's grey, not inverted, at the whole number of pixels a dot the
/// dots beside it were shown at.
fn shows_the_grey(ui: &InsProbe, grey: &GreyMap) {
    let px = ui.get_preview_grey().to_rgb8().expect("an RGB image");
    let k = px.width() as usize / usize::from(grey.w);
    assert!(k >= 1, "shown at a whole number of pixels a dot");
    assert_eq!(px.width() as usize, usize::from(grey.w) * k);
    assert_eq!(px.height() as usize, usize::from(grey.h) * k);
    let (w, bytes) = (px.width() as usize, px.as_bytes());
    for y in 0..grey.h {
        for x in 0..grey.w {
            let at = (usize::from(y) * k * w + usize::from(x) * k) * 3;
            let v = grey.at(x, y);
            assert_eq!(&bytes[at..at + 3], [v, v, v], "dot ({x}, {y})");
        }
    }
}

/// The images in the pane, in tree order: the dots first, then the grey half
/// when it is shown.
fn images_in_pane(ui: &InsProbe) -> Vec<ElementHandle> {
    group_of(ui, "Print")
        .expect("the print pane is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Image)
        .find_all()
}

/// Connected, the label is checked against the printer, the Printer line says what
/// it is, and the keyboard is on Close: Return closes the pane and cannot
/// disconnect.
#[test]
fn ready_redraws_the_preview_for_the_printer() {
    let (_dir, a) = with_a("ready");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    let before = wired.prints.proof();
    connected(&ui, &plug, d110_m());
    assert!(
        verdict(&ui)
            .starts_with("Nothing is refused. This is what would print on D110_M-GB28010920."),
        "{}",
        verdict(&ui)
    );
    assert!(
        ui.get_printer_line()
            .starts_with("D110_M-GB28010920: a D110_M"),
        "{}",
        ui.get_printer_line()
    );
    let proof = wired.prints.proof().expect("proved");
    assert_ne!(
        before.map(|p| p.generation),
        Some(proof.generation),
        "drawn again for the printer"
    );
    shows_the_plane(&ui, proof.plane.as_ref().expect("a plane"));
    let orders = plug.orders().len();
    key(&ui, Key::Return);
    assert!(group_of(&ui, "Print").is_none(), "Return pressed Close");
    assert_eq!(plug.orders().len(), orders, "and nothing was disconnected");
    assert!(
        ui.get_printer_line()
            .starts_with("D110_M-GB28010920: a D110_M")
    );
}

/// Two printers are offered in the pane itself, with the keyboard on the first,
/// and no other popup opens for the choice.
#[test]
fn several_printers_are_choices_inside_the_same_pane() {
    let found = || Heard::Found {
        ticket: 1,
        seen: vec![
            heard_printer(3, "B21-X", false),
            heard_printer(5, D110_M_NAME, true),
        ],
    };
    for (how, key_wanted) in [("Return", 5), ("the second button", 3)] {
        let (_dir, a) = with_a(&format!(
            "choices_{}",
            if key_wanted == 5 { "first" } else { "second" }
        ));
        let plug = Rc::new(HeldPlug::default());
        let (ui, _wired) = probe(&a, plug.clone());
        ctrl(&ui, "p");
        activate(&ui, "Connect");
        hear(&plug, found());
        let pane = group_of(&ui, "Print").expect("the preview is shown");
        let choices: Vec<ElementHandle> = pane
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .match_predicate(|h| {
                h.accessible_description()
                    .is_some_and(|d| d.starts_with("Connect to "))
            })
            .find_all();
        let faces: Vec<String> = choices
            .iter()
            .filter_map(|h| h.accessible_label().map(|l| l.to_string()))
            .collect();
        assert_eq!(
            faces,
            ["D110_M-GB28010920", "B21-X, not heard just now"],
            "{how}"
        );
        assert!(group_of(&ui, "Unsaved changes").is_none());
        assert_eq!(ui.get_status(), "Found 2 printers: choose one.");
        if key_wanted == 5 {
            key(&ui, Key::Return);
        } else {
            choices[1].invoke_accessible_default_action();
            settle();
        }
        assert_eq!(
            plug.orders().last(),
            Some(&(
                1,
                Order::Open {
                    key: DeviceKey(key_wanted)
                }
            )),
            "{how}"
        );
        // The keyboard has left the choices for Close, not Stop waiting, so
        // a second Return, or Return held down, cannot stop the connect it
        // just started.
        key(&ui, Key::Return);
        assert!(
            !plug.orders().iter().any(|(_, o)| *o == Order::StopWaiting),
            "{how}: {:?}",
            plug.orders()
        );
        assert!(
            group_of(&ui, "Print").is_none(),
            "{how}: Return pressed Close"
        );
    }
}

/// A printer with another head: the label is not re-fitted, the verdict names
/// Control+N, and the New label pane then offers the connected printer.
#[test]
fn a_label_for_another_head_names_control_n() {
    let (_dir, a) = with_a("another_head");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    let b21 = mock::facts(768, "B21-AB12");
    assert_ne!(b21.head, 96, "a head other than the label's");
    assert!(b21.printable.is_ok());
    connected(&ui, &plug, b21);
    assert!(
        verdict(&ui).contains(&relabel_gui::chord("N")),
        "{}",
        verdict(&ui)
    );
    assert!(!verdict(&ui).contains("re-fitted"));
    key(&ui, Key::Escape);
    assert!(group_of(&ui, "Print").is_none());
    ctrl(&ui, "n");
    let printer = group_of(&ui, "New label")
        .expect("the New label pane")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Printer"))
        .find_first()
        .expect("the pane's printer line")
        .accessible_value();
    assert_eq!(
        printer.as_deref(),
        Some("For the B21 relabel is connected to")
    );
    // Nothing was assumed, and the status line assumes nothing either.
    activate(&ui, "Create");
    assert!(
        ui.get_status().starts_with("new ") && ui.get_status().contains(" label for a B21: "),
        "{}",
        ui.get_status()
    );
}

/// Connected to a printer relabel cannot make a label for, the New label pane
/// assumes a D110_M and says why, rather than saying nothing is connected.
#[test]
fn a_printer_that_cannot_print_is_still_said_to_be_connected_in_new() {
    let (_dir, a) = with_a("unknown_connected");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    let unknown = mock::facts(9999, "X-1234");
    assert!(unknown.printable.is_err());
    connected(&ui, &plug, unknown);
    assert_eq!(
        ui.get_printer_line(),
        "X-1234: a printer relabel does not know (id 9999)"
    );
    key(&ui, Key::Escape);
    ctrl(&ui, "n");
    let printer = group_of(&ui, "New label")
        .expect("the New label pane")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Printer"))
        .find_first()
        .expect("the pane's printer line")
        .accessible_value();
    assert_eq!(
        printer.as_deref(),
        Some(
            "For a D110_M (assumed: relabel cannot make a label for the printer it is connected to)"
        )
    );
    // And the status line says why once the label is made, as the pane did.
    activate(&ui, "Create");
    assert!(
        ui.get_status().starts_with(
            "new 30 \u{d7} 12 mm label for a D110_M (assumed: relabel cannot make a label for \
             the printer it is connected to): "
        ),
        "{}",
        ui.get_status()
    );
}

#[test]
fn escape_closes_the_preview_and_frees_the_file_commands() {
    let (_dir, a) = with_a("escape");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug);
    key(&ui, Key::Tab);
    key(&ui, Key::RightArrow);
    ctrl(&ui, "p");
    assert!(group_of(&ui, "Print").is_some());
    key(&ui, Key::Escape);
    assert!(group_of(&ui, "Print").is_none());
    assert!(!wired.filing.borrow().previewing());
    ctrl(&ui, "s");
    assert_eq!(ui.get_status(), "saved a.relabel");
    assert_eq!(frame_of(&read(&a), 1).feed, 9);
}

/// An assistive technology can press a File-bar button behind the pane, and is
/// told why nothing happened.
#[test]
fn file_commands_behind_the_preview_are_refused() {
    let (_dir, a) = with_a("behind");
    let bytes = fs::read(&a).unwrap();
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug);
    key(&ui, Key::Tab);
    key(&ui, Key::RightArrow);
    ctrl(&ui, "p");
    activate(&ui, "Save label");
    assert_eq!(ui.get_status(), "close the print pane first");
    assert_eq!(fs::read(&a).unwrap(), bytes, "nothing was written");
    assert!(group_of(&ui, "Print").is_some());
}

/// Closing the window is an ordinary close: the question takes the pane's place,
/// once, and answering it leaves nothing behind.
#[test]
fn closing_the_window_with_the_preview_open_asks_once() {
    let (_dir, a) = with_a("close_asks");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug);
    key(&ui, Key::Tab);
    key(&ui, Key::RightArrow);
    ctrl(&ui, "p");
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    settle();
    assert!(ui.window().is_visible());
    assert!(group_of(&ui, "Print").is_none());
    assert!(group_of(&ui, "Unsaved changes").is_some());
    assert!(!wired.filing.borrow().previewing());
    activate(&ui, "Cancel");
    assert!(group_of(&ui, "Unsaved changes").is_none(), "asked once");
    assert!(group_of(&ui, "Print").is_none());
    assert!(ui.window().is_visible());
}

/// An assistive technology's edit reaches the canvas behind the pane, and the pane
/// follows it.
#[test]
fn an_edit_behind_the_preview_redraws_it() {
    let (_dir, a) = with_a("edit_behind");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug);
    // Taken before the pane opens: its issue rows are list items too.
    let row = rows_of(&ui)[0].clone();
    ctrl(&ui, "p");
    let before = wired.prints.proof().expect("proved");
    row.set_accessible_value("feed 40, head 16");
    settle();
    assert_eq!(feed_of(&wired, 1), 40);
    let after = wired.prints.proof().expect("proved");
    assert_eq!(after.rev, wired.canvas.borrow().doc().revision());
    assert_ne!(after.rev, before.rev);
    assert_ne!(after.stamp, before.stamp, "the image was drawn again");
}

#[test]
fn disconnect_orders_close_and_the_printer_line_returns() {
    let (_dir, a) = with_a("disconnect");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    activate(&ui, "Disconnect");
    assert_eq!(plug.orders().last(), Some(&(1, Order::Close)));
    assert_eq!(
        ui.get_printer_line(),
        "Disconnecting from D110_M-GB28010920"
    );
    assert!(
        find_button(&ui, "Disconnect").is_none(),
        "hidden while closing"
    );
    hear(&plug, Heard::Closed { ticket: 1 });
    assert_eq!(ui.get_printer_line(), "No printer connected");
    assert_eq!(ui.get_status(), "Disconnected from D110_M-GB28010920.");
    assert!(find_button(&ui, "Connect").is_some());
}

/// A fifth File-bar button like the other four: described by its chord, not a Tab
/// stop, and no row of its own, so the view keeps its pinned size.
#[test]
fn the_preview_button_is_on_the_file_bar_and_not_a_tab_stop() {
    let (_dir, a) = with_a("file_bar");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug);
    assert_eq!(
        button_of(&ui, "Print the label")
            .accessible_description()
            .as_deref(),
        Some(relabel_gui::chord("P").as_str())
    );
    assert_eq!((ui.get_view_px_w(), ui.get_view_px_h()), (709, 525));
    key(&ui, Key::Tab);
    assert_eq!(
        ui.get_selected(),
        1,
        "Tab went from the surface to element 1"
    );
    activate(&ui, "Print the label");
    assert!(group_of(&ui, "Print").is_some());
}

/// Nothing is connected at launch, and nothing is sent, so the New label pane
/// offers the open label's own printer rather than a connected one.
#[test]
fn nothing_is_connected_at_launch_and_new_offers_the_labels_printer() {
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe_on(start(None), plug.clone(), 1.0);
    assert_eq!(ui.get_printer_line(), "No printer connected");
    ctrl(&ui, "n");
    let printer = group_of(&ui, "New label")
        .expect("the New label pane")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Printer"))
        .find_first()
        .expect("the pane's printer line")
        .accessible_value();
    assert_eq!(
        printer.as_deref(),
        Some("For a D110_M, the printer the open label was made for")
    );
    assert_eq!(plug.orders(), []);
}

fn read(path: &Path) -> Label {
    Label::from_json(&fs::read_to_string(path).expect("reading the label")).expect("a label")
}

/// The application's own plug with no event loop to hear the link on, which is
/// what a failed `spawn_local` looks like: the link is let go before it is asked
/// anything, the machine is told the link has ended, and it says so in words.
#[test]
fn a_link_that_cannot_be_heard_is_said_to_have_stopped() {
    let (_dir, a) = with_a("unheard");
    let (opener, mock) = MockOpener::new(vec![MockDevice::d110_m()]);
    let plug = Rc::new(NativePlug::with_opener(Box::new(opener)));
    let (ui, _wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    activate(&ui, "Connect");
    let stopped =
        "The printer connection stopped working inside relabel; restart relabel to connect again.";
    assert_eq!(ui.get_status(), stopped);
    assert_eq!(pane_text(&ui, "Printer link"), stopped);
    assert_eq!(ui.get_printer_line(), "No printer connected");
    assert!(find_button(&ui, "Connect").is_none(), "no primary slot");
    assert_eq!(mock.opens(), 0);
    // Close holds the keyboard, so Return closes the pane.
    key(&ui, Key::Return);
    assert!(group_of(&ui, "Print").is_none());
    // Nothing is left to wait for.
    plug.finish(Duration::from_secs(5));
}

/// Twelve `{sku}` texts, each one of preflight's warnings: more than the pane
/// lists.
fn many_issues_label() -> Label {
    let elements: Vec<String> = (0..12)
        .map(|i| {
            format!(
                r#"{{"type": "text", "id": {}, "frame": {{"feed": {}, "head": 4, "feed_len": 20, "head_len": 40}}, "text": "{{sku}}", "family": "Noto Sans", "size": 12.0}}"#,
                i + 1,
                4 + 24 * i
            )
        })
        .collect();
    let json = format!(
        r#"{{"format": "relabel-label", "version": 1,
            "media": {{"feed_tenths_mm": 400, "head_tenths_mm": 120}},
            "canvas": {{"feed": 320, "head": 96, "dpmm": {{"num": 8, "den": 1}}}},
            "elements": [{}]}}"#,
        elements.join(",")
    );
    Label::from_json(&json).expect("a label of twelve texts")
}

/// The twelve `{sku}` texts with the art label's disc beside them, clear of them
/// across the head: the longest issue list and the grey half in one pane.
fn many_issues_with_art() -> Label {
    let mut label = many_issues_label();
    let mut disc = art_label().elements.pop().expect("the disc");
    let ElementOrRaw::Known(Element::Image(i)) = &mut disc else {
        panic!("the art label's last element is the disc");
    };
    i.common.frame.head = 56;
    i.common.id = 13;
    label.elements.push(disc);
    label
}

/// The labels the pane's layout is measured on: none of the issue list and the
/// longest of it, each without and with the grey half, by name.
fn layout_labels() -> [(Label, &'static str); 4] {
    [
        (reference_label(), "none"),
        (many_issues_label(), "eight"),
        (art_label(), "art"),
        (many_issues_with_art(), "art-eight"),
    ]
}

/// How many images a layout label shows: the dots, and the grey half for art.
fn halves_of(name: &str) -> usize {
    if name.starts_with("art") { 2 } else { 1 }
}

/// Every image in the pane is inside it, across and down: from its left edge to
/// its right, and ending at or above its bottom. Two halves are the same size,
/// in device pixels and on screen, with their left edges aligned.
fn images_fit(ui: &InsProbe, how: &str, halves: usize) {
    if halves == 2 {
        same_extent(ui, how);
    }
    let pane = group_of(ui, "Print").expect("the print pane is shown");
    let (width, bottom) = (pane.size().width, PANE_TOP + pane.size().height);
    let images = images_in_pane(ui);
    assert_eq!(images.len(), halves, "{how}: the images shown");
    for (i, image) in images.iter().enumerate() {
        let x = image.absolute_position().x;
        let right = x + image.size().width;
        let end = ends_at(image);
        assert!(
            x >= 0.0 && right <= width,
            "{how}: image {i} runs from {x} to {right} in a pane {width} wide"
        );
        assert!(
            end <= bottom,
            "{how}: image {i} ends at {end}, past a pane ending at {bottom}"
        );
    }
}

/// The grey half is painted at the dots' own scale: the same device pixels, the
/// same size on screen and the same left edge, so each column of dots sits above
/// its grey at every scale, a reduced one included.
fn same_extent(ui: &InsProbe, how: &str) {
    let plane_px = (ui.get_preview_plane_px_w(), ui.get_preview_plane_px_h());
    let grey_px = (ui.get_preview_grey_px_w(), ui.get_preview_grey_px_h());
    assert_eq!(grey_px, plane_px, "{how}: the grey at the dots' scale");
    let images = images_in_pane(ui);
    assert_eq!(images.len(), 2, "{how}: the dots and the greys");
    let (dots, greys) = (&images[0], &images[1]);
    assert_eq!(dots.size(), greys.size(), "{how}: the halves' sizes");
    assert_eq!(
        dots.absolute_position().x,
        greys.absolute_position().x,
        "{how}: the halves' left edges"
    );
}

/// The issue list is the first part of the pane that gives way: at its longest
/// the pane still ends inside the window, with Close on screen, and Tab still
/// reaches every row and both buttons.
#[test]
fn a_long_issue_list_scrolls_inside_a_pane_that_fits_the_window() {
    let (_dir, a) = with_label("long_list", &many_issues_label());
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    let rows = wired.prints.proof().expect("proved").issue_rows();
    assert_eq!(rows.len(), 8, "{rows:?}");
    assert!(rows[7].starts_with("and "), "{}", rows[7]);
    let pane = group_of(&ui, "Print").expect("the preview is shown");
    let room = ui.window().size().height as f32 - 84.0 - 12.0;
    assert!(
        pane.size().height <= room,
        "the pane is {} tall with {room} to spare",
        pane.size().height
    );
    let close = button_of(&ui, "Close");
    let bottom = close.absolute_position().y + close.size().height;
    assert!(
        bottom <= pane.absolute_position().y + pane.size().height,
        "Close ends at {bottom}, inside the pane"
    );
    // From Connect, round Close, every row and Connect again, to Close: the rows the
    // scroll has clipped are stops too.
    for _ in 0..rows.len() + 3 {
        key(&ui, Key::Tab);
    }
    key(&ui, Key::Return);
    assert!(group_of(&ui, "Print").is_none(), "Return pressed Close");
    assert_eq!(plug.orders(), []);
}

/// Where shell.slint puts the pane's top, in the window: at the view's, below the
/// padding and the two bars' rows. The pane is a popup, and what is inside it is
/// measured from the popup's own top.
const PANE_TOP: f32 = 84.0;

/// Where an element inside the pane ends, down the window.
fn ends_at(h: &ElementHandle) -> f32 {
    PANE_TOP + h.absolute_position().y + h.size().height
}

/// Whether the pane shows its issue list.
fn lists_issues(ui: &InsProbe) -> bool {
    group_of(ui, "Print")
        .expect("the preview is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::List)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Issues"))
        .find_first()
        .is_some()
}

/// The longest step line the link's machine words for the author's printer: every
/// failure, which the step line keeps saying, at every handshake step, with the
/// platform's own words where a failure carries them, as the machine's unit tests
/// have them. Its longest is longer than any step while looking, choosing or
/// connecting.
fn longest_failure() -> Failure {
    let name = || D110_M_NAME.to_string();
    let steps = [HandshakeStep::Connect, HandshakeStep::Status]
        .into_iter()
        .chain(
            IDENTITY_READS
                .iter()
                .zip(1..)
                .map(|(&field, n)| HandshakeStep::Info { field, n }),
        )
        .chain([HandshakeStep::Heartbeat]);
    let failures = [
        Failure::NoBluetooth("org.freedesktop.DBus.Error.FileNotFound".into()),
        Failure::NoAdapter,
        Failure::BluetoothOff,
        Failure::NotAllowed,
        Failure::ScanFailed("Operation already in progress".into()),
        Failure::NotFound { name: name() },
        Failure::TimedOut {
            name: name(),
            secs: 15,
        },
        Failure::ConnectFailed {
            name: name(),
            detail: "le-connection-abort-by-local".into(),
        },
        Failure::NoChannel { name: name() },
        Failure::DroppedWhileConnecting { name: name() },
    ];
    failures
        .into_iter()
        .chain(steps.map(|step| Failure::Handshake { name: name(), step }))
        .max_by_key(|f| failure_says(f).chars().count())
        .expect("a failure")
}

/// The pane is a popup over the panes, and it ends above the status line at every
/// scale, with the longest step line and the longest issue list, with and without
/// the grey half: the list is what gives way, so the pane's border never runs
/// through the status line's words. At 920 pixels the longest step line is one
/// line; the job-line test has the longest line that wraps.
#[test]
fn the_pane_ends_above_the_status_line_with_the_longest_step_line() {
    let failure = longest_failure();
    let words = failure_says(&failure);
    for (label, list) in layout_labels() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (_dir, a) = with_label(&format!("above_status_{list}_{scale}"), &label);
            let plug = Rc::new(HeldPlug::default());
            let (ui, _wired) = probe_on(start(Some(&a)), plug.clone(), scale);
            ctrl(&ui, "p");
            activate(&ui, "Connect");
            hear(
                &plug,
                Heard::Failed {
                    ticket: 1,
                    failure: failure.clone(),
                },
            );
            assert_eq!(pane_text(&ui, "Printer link"), words);
            assert_eq!(ui.get_status(), words, "the status line says it too");
            let pane = group_of(&ui, "Print").expect("the preview is shown");
            let text = |name: &str| {
                pane.query_descendants()
                    .match_accessible_role(AccessibleRole::Text)
                    .match_predicate({
                        let name = name.to_string();
                        move |h| h.accessible_label().is_some_and(|l| l == name.as_str())
                    })
                    .find_first()
                    .unwrap_or_else(|| panic!("no {name:?} in the pane"))
            };
            let step = text("Printer link");
            let how = format!("{list} issues at scale {scale}");
            let bottom = PANE_TOP + pane.size().height;
            let status = status_of(&ui).absolute_position().y;
            assert!(
                bottom <= status,
                "{how}: the pane ends at {bottom}, below the status line's top at {status}"
            );
            let close_end = ends_at(&button_of(&ui, "Close"));
            let step_end = ends_at(&step);
            assert!(
                close_end <= bottom && step_end <= bottom,
                "{how}: Close ends at {close_end} and the step line at {step_end}, inside a \
                 pane ending at {bottom}"
            );
            images_fit(&ui, &how, halves_of(list));
        }
    }
}

/// Every printer the pane offers, each with the longest face a choice has, on the
/// longest issue list and at every scale: the choices and Close end inside the
/// pane, and the pane above the status line. The issue list steps aside while a
/// printer is chosen, since the choices and the list together are taller than the
/// room, and comes back once the choice is cancelled. The grey half stays.
#[test]
fn the_pane_ends_above_the_status_line_with_every_choice_offered() {
    for (label, list) in layout_labels() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (_dir, a) = with_label(&format!("choices_above_status_{list}_{scale}"), &label);
            let plug = Rc::new(HeldPlug::default());
            let (ui, _wired) = probe_on(start(Some(&a)), plug.clone(), scale);
            ctrl(&ui, "p");
            let listed = lists_issues(&ui);
            assert_eq!(
                listed,
                list.ends_with("eight"),
                "{list} issues: the list is shown"
            );
            activate(&ui, "Connect");
            // More than are offered, none heard, so every face is its longest.
            let seen = (0..MAX_CHOICES + 2)
                .map(|i| heard_printer(i as u32, &format!("{D110_M_NAME}{i}"), false))
                .collect();
            hear(&plug, Heard::Found { ticket: 1, seen });
            let how = format!("{list} issues at scale {scale}");
            let pane = group_of(&ui, "Print").expect("the preview is shown");
            let choices: Vec<ElementHandle> = pane
                .query_descendants()
                .match_accessible_role(AccessibleRole::Button)
                .match_predicate(|h| {
                    h.accessible_description()
                        .is_some_and(|d| d.starts_with("Connect to "))
                })
                .find_all();
            assert_eq!(choices.len(), MAX_CHOICES, "{how}");
            assert!(!lists_issues(&ui), "{how}: the list steps aside");
            let bottom = PANE_TOP + pane.size().height;
            let status = status_of(&ui).absolute_position().y;
            assert!(
                bottom <= status,
                "{how}: the pane ends at {bottom}, below the status line's top at {status}"
            );
            for (i, choice) in choices.iter().enumerate() {
                let end = ends_at(choice);
                assert!(
                    end <= bottom,
                    "{how}: choice {i} ends at {end}, past a pane ending at {bottom}"
                );
            }
            let close_end = ends_at(&button_of(&ui, "Close"));
            assert!(
                close_end <= bottom,
                "{how}: Close ends at {close_end}, past a pane ending at {bottom}"
            );
            images_fit(&ui, &how, halves_of(list));
            activate(&ui, "Cancel");
            assert_eq!(lists_issues(&ui), listed, "{how}: the list is back");
        }
    }
}

// --- Printing ---

/// The corpus label with one element of every kind, two of them bound to a
/// `{sku}` the editor has no value for, one of which preflight refuses. Read,
/// never written: a test saves a copy of its own.
const KITCHEN_SINK: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../relabel-render/tests/corpus/v1/kitchen-sink.relabel"
));

/// A label whose one text prints the date, which the editor stops.
fn clock_label() -> Label {
    Label::from_json(
        r#"{"format": "relabel-label", "version": 1,
            "media": {"feed_tenths_mm": 400, "head_tenths_mm": 120},
            "canvas": {"feed": 320, "head": 96, "dpmm": {"num": 8, "den": 1}},
            "elements": [{"type": "text", "id": 1,
                "frame": {"feed": 8, "head": 8, "feed_len": 200, "head_len": 40},
                "text": "{dt}", "family": "Noto Sans", "size": 12.0}]}"#,
    )
    .expect("a label that prints the date")
}

/// What the link says of the job on the open's ticket.
fn news(plug: &HeldPlug, news: RunNews) {
    hear(plug, Heard::Job { ticket: 1, news });
}

/// The job ends, with the link still up.
fn ended(plug: &HeldPlug, printed: u16, of: u16, end: RunEnd) {
    hear(
        plug,
        Heard::JobEnded {
            ticket: 1,
            report: RunReport { printed, of, end },
            link: LinkAfter::Up,
        },
    );
}

/// The prints ordered so far, as (ticket, labels).
fn prints_of(plug: &HeldPlug) -> Vec<(u64, u16)> {
    plug.orders()
        .into_iter()
        .filter_map(|(t, o)| match o {
            Order::Print { labels, .. } => Some((t, labels)),
            _ => None,
        })
        .collect()
}

fn stops_of(plug: &HeldPlug) -> usize {
    plug.orders()
        .iter()
        .filter(|(_, o)| *o == Order::StopAfterLabel)
        .count()
}

/// The pane's Copies field.
fn copies_field(ui: &InsProbe) -> ElementHandle {
    group_of(ui, "Print")
        .expect("the print pane is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::TextInput)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Copies"))
        .find_first()
        .expect("the Copies field")
}

/// Copies written as an assistive technology writes it, which is also how the
/// field's `edited` is reached.
fn set_copies(ui: &InsProbe, text: &str) {
    copies_field(ui).set_accessible_value(text);
    settle();
}

/// The pane's image, and what it is called.
fn image_label(ui: &InsProbe) -> String {
    group_of(ui, "Print")
        .expect("the print pane is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Image)
        .find_first()
        .expect("the image")
        .accessible_label()
        .unwrap_or_default()
        .to_string()
}

/// Print from the keyboard: from Close, the job slot is the Tab stop before it.
fn print_by_keyboard(ui: &InsProbe) {
    back_to_primary(ui);
    key(ui, Key::Return);
}

/// Print sends the proof's own page, the one the pane shows, never encoded again:
/// one label from the job slot, then three once Copies says so.
#[test]
fn print_sends_the_proofs_own_page() {
    let (_dir, a) = with_a("print_page");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    let proof = wired.prints.proof().expect("proved");
    assert!(proof.printable(), "{:?}", proof.stops);
    let page = proof.page.clone().expect("a page");
    print_by_keyboard(&ui);
    assert_eq!(
        plug.orders().last(),
        Some(&(
            1,
            Order::Print {
                page: page.clone(),
                labels: 1,
                chosen: D110_M_OWN,
            }
        ))
    );
    assert_eq!(ui.get_status(), "Printing on D110_M-GB28010920.");
    assert!(wired.prints.busy());
    ended(&plug, 1, 1, RunEnd::Done);
    assert_eq!(ui.get_status(), "Printed on D110_M-GB28010920.");
    assert!(!wired.prints.busy());

    // Past Print to Copies, whose text arrival selects; then back to Print.
    back_to_primary(&ui);
    back_to_primary(&ui);
    type_text(ui.window(), "3");
    settle();
    assert_eq!(copies_field(&ui).accessible_value().as_deref(), Some("3"));
    key(&ui, Key::Tab);
    key(&ui, Key::Return);
    assert_eq!(
        plug.orders().last(),
        Some(&(
            1,
            Order::Print {
                page,
                labels: 3,
                chosen: D110_M_OWN
            }
        ))
    );
    assert_eq!(ui.get_status(), "Printing 3 labels on D110_M-GB28010920.");
}

fn later_data_label() -> Label {
    Label::from_json(
        r#"{"format": "relabel-label", "version": 1,
            "media": {"feed_tenths_mm": 400, "head_tenths_mm": 120},
            "canvas": {"feed": 320, "head": 96, "dpmm": {"num": 8, "den": 1}},
            "data": {"kind": "future_sheet"},
            "elements": [{"type": "text", "id": 1,
                "frame": {"feed": 8, "head": 8, "feed_len": 200, "head_len": 40},
                "text": "Hi", "family": "Noto Sans", "size": 12.0}]}"#,
    )
    .expect("a label with future data")
}

/// The job slot's action, as an assistive technology can invoke it on a button
/// that is hidden, prints nothing whenever there is nothing the machine would
/// print, and the status line says why where the machine has something to say.
#[test]
fn an_action_on_a_hidden_print_prints_nothing() {
    let other: Label = Label::from_json(KITCHEN_SINK).expect("the kitchen sink");
    let cases: [(&str, Label, Option<Facts>); 4] = [
        ("while off", reference_label(), None),
        ("later-version data", later_data_label(), Some(d110_m())),
        (
            "a label for another printer",
            reference_label(),
            Some(mock::facts(768, "B21-AB12")),
        ),
        ("a preflight refusal", other, Some(d110_m())),
    ];
    for (i, (how, label, facts)) in cases.into_iter().enumerate() {
        let (_dir, a) = with_label(&format!("hidden_print_{i}"), &label);
        let plug = Rc::new(HeldPlug::default());
        let (ui, wired) = probe(&a, plug.clone());
        match facts {
            Some(facts) => connected(&ui, &plug, facts),
            None => ctrl(&ui, "p"),
        }
        // Drawn for no printer, or stopped or refused.
        let proof = wired.prints.proof().expect("proved");
        assert!(
            proof.printer.is_none() || !proof.printable(),
            "{how}: nothing here prints"
        );
        ui.invoke_preview_act(2);
        settle();
        assert_eq!(prints_of(&plug), [], "{how}");
        assert!(
            ui.get_status().starts_with("Nothing printed"),
            "{how}: {}",
            ui.get_status()
        );
        assert!(!wired.prints.busy(), "{how}");
    }

    // While a job of one label runs, the slot is hidden, and its action is Stop
    // after this label, which one label leaves nothing to stop.
    let (_dir, a) = with_a("hidden_print_printing");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    print_by_keyboard(&ui);
    assert!(find_button(&ui, "Stop after this label").is_none());
    let sent = plug.orders();
    ui.invoke_preview_act(2);
    settle();
    assert_eq!(plug.orders(), sent, "no second Print, and no stop");
    assert_eq!(ui.get_status(), "Printing on D110_M-GB28010920.");
}

/// Return held on Print: the first press prints, the job slot is Stop's or hidden
/// by the second, and the keyboard is on Close, which the second press presses.
#[test]
fn holding_return_on_print_prints_once() {
    let (_dir, a) = with_a("hold_print");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    back_to_primary(&ui);
    hold_return(&ui);
    assert_eq!(prints_of(&plug), [(1, 1)]);
    assert_eq!(stops_of(&plug), 0);
    assert!(group_of(&ui, "Print").is_none(), "Return pressed Close");
}

/// Return in the Copies field does nothing: only the job slot prints.
#[test]
fn return_in_copies_never_prints() {
    let (_dir, a) = with_a("return_in_copies");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    back_to_primary(&ui);
    back_to_primary(&ui);
    let sent = plug.orders();
    for _ in 0..3 {
        key(&ui, Key::Return);
    }
    assert_eq!(plug.orders(), sent);
    assert!(group_of(&ui, "Print").is_some(), "the pane stays open");
}

/// Return held on Connect through the scan, the connect and the preview drawn
/// again for the printer: the keyboard has gone to Close, so the repeat closes the
/// pane, and nothing prints.
#[test]
fn the_return_that_connected_cannot_print() {
    let (_dir, a) = with_a("return_connected");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    let pressed = || {
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Return.into(),
        });
        settle();
    };
    pressed();
    hear(
        &plug,
        Heard::Found {
            ticket: 1,
            seen: vec![heard_printer(0, D110_M_NAME, true)],
        },
    );
    // First Return chooses the discovered printer, moving focus to Close.
    pressed();
    hear(
        &plug,
        Heard::Ready {
            ticket: 1,
            facts: d110_m(),
        },
    );
    assert!(find_button(&ui, "Print").is_some(), "Print is offered");
    pressed();
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Return.into(),
    });
    settle();
    assert_eq!(
        plug.orders(),
        [
            (1, Order::Find { secs: 4 }),
            (1, Order::Open { key: DeviceKey(0) })
        ]
    );
    assert!(
        group_of(&ui, "Print").is_none(),
        "the keyboard was on Close"
    );
}

/// News that changes the job slot under the keyboard moves the keyboard to Close:
/// a drop takes Print away, and the last label's start takes Stop away. Either
/// way the next Return presses Close and orders nothing.
#[test]
fn news_moves_the_keyboard_off_a_changed_slot() {
    // On Print when the link drops.
    let (_dir, a) = with_a("slot_moves_drop");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    back_to_primary(&ui);
    hear(&plug, Heard::Dropped { ticket: 1 });
    let sent = plug.orders();
    key(&ui, Key::Return);
    assert_eq!(plug.orders(), sent, "a drop: nothing more was sent");
    assert!(
        group_of(&ui, "Print").is_none(),
        "a drop: Return pressed Close"
    );

    // On Stop when the last label starts.
    let (_dir, a) = with_a("slot_moves_last");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    set_copies(&ui, "2");
    print_by_keyboard(&ui);
    assert_eq!(prints_of(&plug), [(1, 2)]);
    // Copies and Disconnect are hidden while printing: Stop is the stop before
    // Close.
    back_to_primary(&ui);
    news(&plug, RunNews::Checking);
    news(&plug, RunNews::Starting { n: 1, of: 2 });
    assert!(find_button(&ui, "Stop after this label").is_some());
    news(&plug, RunNews::Printed { n: 1, of: 2 });
    news(&plug, RunNews::Starting { n: 2, of: 2 });
    assert!(find_button(&ui, "Stop after this label").is_none());
    let sent = plug.orders();
    key(&ui, Key::Return);
    assert_eq!(plug.orders(), sent, "the last label: nothing more was sent");
    assert_eq!(stops_of(&plug), 0);
    assert!(
        group_of(&ui, "Print").is_none(),
        "the last label: Return pressed Close"
    );
}

/// Stop after this label is its own order, on the open's ticket: the slot hides
/// under the keyboard that pressed it, and the ending counts what printed.
#[test]
fn stop_after_this_label_stops_after_it() {
    let (_dir, a) = with_a("stop_after");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    set_copies(&ui, "3");
    print_by_keyboard(&ui);
    news(&plug, RunNews::Checking);
    news(&plug, RunNews::Starting { n: 1, of: 3 });
    back_to_primary(&ui);
    key(&ui, Key::Return);
    assert_eq!(plug.orders().last(), Some(&(1, Order::StopAfterLabel)));
    assert_eq!(
        ui.get_status(),
        "Stopping after the label in progress; no other label will start."
    );
    assert!(find_button(&ui, "Stop after this label").is_none());
    // The keyboard went to Close, so a second Return closes the pane.
    key(&ui, Key::Return);
    assert!(group_of(&ui, "Print").is_none());
    assert_eq!(stops_of(&plug), 1);
    ended(&plug, 1, 3, RunEnd::Stopped);
    assert_eq!(
        ui.get_status(),
        "Stopped after label 1 of 3: 1 printed, 2 not printed."
    );
    assert_eq!(prints_of(&plug), [(1, 3)]);
}

/// The job line counts labels printed, and says in words what the printer is
/// doing, while the status line keeps the job's start.
#[test]
fn the_job_line_counts_labels() {
    let (_dir, a) = with_a("job_line");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    set_copies(&ui, "3");
    activate(&ui, "Print");
    assert_eq!(prints_of(&plug), [(1, 3)]);
    assert_eq!(
        pane_text(&ui, "Print job"),
        "Checking that the printer answers."
    );
    news(&plug, RunNews::Checking);
    news(&plug, RunNews::Starting { n: 1, of: 3 });
    news(
        &plug,
        RunNews::Printer {
            n: 1,
            of: 3,
            print_percent: 60,
            feed_percent: 0,
        },
    );
    assert_eq!(
        pane_text(&ui, "Print job"),
        "Label 1 of 3: the printer says 60% printed, 0% fed."
    );
    news(&plug, RunNews::Printed { n: 1, of: 3 });
    news(&plug, RunNews::Starting { n: 2, of: 3 });
    assert_eq!(pane_text(&ui, "Print job"), "Label 2 of 3: sending.");
    let bar = group_of(&ui, "Print")
        .expect("the print pane is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::ProgressIndicator)
        .find_first()
        .expect("the job bar");
    let done: f64 = bar
        .accessible_value()
        .expect("a value")
        .parse()
        .expect("a number");
    assert!((done - 1.0 / 3.0).abs() < 1e-6, "{done}");
    assert_eq!(
        ui.get_printer_line(),
        "D110_M-GB28010920: printing label 2 of 3"
    );
    assert_eq!(ui.get_status(), "Printing 3 labels on D110_M-GB28010920.");
    ended(&plug, 3, 3, RunEnd::Done);
    assert_eq!(ui.get_status(), "Printed 3 labels on D110_M-GB28010920.");
    assert_eq!(
        pane_text(&ui, "Printer link"),
        "Printed 3 labels on D110_M-GB28010920."
    );
    assert!(find_button(&ui, "Print").is_some(), "Print is back");
    assert!(
        ui.get_printer_line()
            .starts_with("D110_M-GB28010920: a D110_M")
    );
}

/// While a job runs the pane shows the job's own proof, whatever is edited behind
/// it, and the document's once the job has ended.
#[test]
fn the_pane_shows_what_is_printing() {
    let (_dir, a) = with_a("what_is_printing");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    assert_eq!(image_label(&ui), "What will print");
    activate(&ui, "Print");
    let job = wired.prints.proof().expect("proved");
    assert_eq!(image_label(&ui), "What is printing");
    key(&ui, Key::Escape);
    assert!(group_of(&ui, "Print").is_none());
    let before = feed_of(&wired, 1);
    key(&ui, Key::Tab);
    key(&ui, Key::RightArrow);
    assert_ne!(feed_of(&wired, 1), before, "the element moved");
    ctrl(&ui, "p");
    let shown = wired.prints.proof().expect("proved");
    assert_eq!(shown.stamp, job.stamp, "the job's own proof");
    assert_eq!(shown.rev, job.rev);
    assert_eq!(image_label(&ui), "What is printing");
    ended(&plug, 1, 1, RunEnd::Done);
    let after = wired.prints.proof().expect("proved");
    assert_ne!(after.stamp, job.stamp, "drawn for the edited document");
    assert_eq!(after.rev, wired.canvas.borrow().doc().revision());
    assert_eq!(image_label(&ui), "What will print");
}

/// Closing the window during a job keeps it until the label in hand has printed,
/// then closes it as the close button would have: at once when nothing is
/// unsaved, with the question once when something is, and not at all while an
/// element is held.
#[test]
fn closing_the_window_during_a_job_waits_then_closes() {
    for case in ["clean", "dirty", "held"] {
        let (_dir, a) = with_a(&format!("close_during_{case}"));
        let plug = Rc::new(HeldPlug::default());
        let (ui, wired) = probe(&a, plug.clone());
        if case == "dirty" {
            key(&ui, Key::Tab);
            key(&ui, Key::RightArrow);
            key(&ui, Key::Escape);
        }
        connected(&ui, &plug, d110_m());
        set_copies(&ui, "2");
        activate(&ui, "Print");
        news(&plug, RunNews::Checking);
        news(&plug, RunNews::Starting { n: 1, of: 2 });
        let w = ui.window();
        let held_at = if case == "held" {
            key(&ui, Key::Escape);
            let row = &rows_of(&ui)[0];
            let (at, size) = (row.absolute_position(), row.size());
            let centre =
                slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
            down(w, centre);
            assert!(wired.canvas.borrow().doc().pressed());
            Some(centre)
        } else {
            None
        };
        w.dispatch_event(WindowEvent::CloseRequested);
        settle();
        assert!(w.is_visible(), "{case}: held for the job");
        assert_eq!(stops_of(&plug), 1, "{case}");
        assert_eq!(
            ui.get_status(),
            "Closing once the label in progress has printed; no other label will start.",
            "{case}"
        );
        assert!(group_of(&ui, "Unsaved changes").is_none(), "{case}");
        ended(&plug, 1, 2, RunEnd::Stopped);
        match case {
            "clean" => assert!(!w.is_visible(), "closed once the label printed"),
            "dirty" => {
                assert!(w.is_visible());
                assert!(group_of(&ui, "Unsaved changes").is_some(), "asked once");
                assert!(group_of(&ui, "Print").is_none());
                activate(&ui, "Cancel");
                assert!(group_of(&ui, "Unsaved changes").is_none(), "asked once");
                assert!(w.is_visible());
            }
            _ => {
                assert!(w.is_visible());
                assert_eq!(
                    ui.get_status(),
                    "nothing was closed: let go of the element first"
                );
                support::up(w, held_at.expect("held"));
                settle();
                assert!(w.is_visible(), "the release closes nothing");
            }
        }
    }
}

/// With the pane closed, a job goes on behind the file commands: New and Open are
/// allowed, nothing is ordered for them, and the job keeps its own proof.
#[test]
fn new_and_open_are_allowed_during_a_job() {
    let (_dir, a) = with_a("new_open_during");
    let plug = Rc::new(HeldPlug::default());
    let chooser = Rc::new(Scripted::default());
    let (ui, wired) = probe_with(start(Some(&a)), chooser.clone(), plug.clone(), 1.0);
    connected(&ui, &plug, d110_m());
    activate(&ui, "Print");
    let job = wired.prints.proof().expect("proved");
    key(&ui, Key::Escape);
    let sent = plug.orders();
    ctrl(&ui, "n");
    assert!(group_of(&ui, "New label").is_some(), "{}", ui.get_status());
    activate(&ui, "Cancel");
    assert!(group_of(&ui, "New label").is_none());
    ctrl(&ui, "o");
    assert_eq!(chooser.asked().len(), 1, "the chooser was asked");
    assert_eq!(plug.orders(), sent, "nothing reached the plug");
    assert!(wired.prints.busy());
    let shown = wired.prints.proof().expect("proved");
    assert_eq!((shown.stamp, shown.rev), (job.stamp, job.rev));
}

/// Copies is kept for the life of the window: the pane opens again on what was
/// typed, and Print prints that many.
#[test]
fn copies_text_is_kept_for_the_run() {
    let (_dir, a) = with_a("copies_kept");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    // To Copies, selected as in `print_sends_the_proofs_own_page`.
    back_to_primary(&ui);
    back_to_primary(&ui);
    type_text(ui.window(), "3");
    settle();
    key(&ui, Key::Escape);
    assert!(group_of(&ui, "Print").is_none());
    ctrl(&ui, "p");
    assert_eq!(copies_field(&ui).accessible_value().as_deref(), Some("3"));
    print_by_keyboard(&ui);
    assert_eq!(prints_of(&plug), [(1, 3)]);
}

/// Tab to Copies and type a count, and it replaces the count shown on every
/// platform, including macOS where print.slint selects Copies on arrival.
#[test]
fn a_count_typed_after_tab_replaces_copies() {
    let (_dir, a) = with_a("copies_after_tab");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    back_to_primary(&ui);
    back_to_primary(&ui);
    assert_eq!(copies_field(&ui).accessible_value().as_deref(), Some("1"));
    type_text(ui.window(), "3");
    settle();
    assert_eq!(copies_field(&ui).accessible_value().as_deref(), Some("3"));
}

/// The longest ending a job of the author's printer can have on the step line:
/// every fault the printer can report and every other way a job fails, at every
/// point, for jobs of one label and of the most.
fn longest_job_failure() -> RunReport {
    let mut errors: Vec<JobError> = (0..=u8::MAX)
        .map(|b| JobError::Session(SessionError::Printer(PrinterErrorCode::from_byte(b))))
        .collect();
    errors.extend(
        [
            SessionError::Transport(TransportError::Disconnected),
            SessionError::Timeout {
                what: "PrintStatus",
                ms: 900,
            },
            SessionError::OneWayCommand(0x85),
            SessionError::Ended,
        ]
        .map(JobError::Session),
    );
    errors.extend(
        [
            "SetLabelType",
            "SetDensity",
            "PrintStart",
            "PrintClear",
            "PageStart",
            "PageEnd",
        ]
        .map(|step| JobError::Refused { step }),
    );
    errors.extend([
        JobError::Stalled {
            reached: 0,
            expected: 1,
        },
        JobError::DeadlineExceeded { ms: 25_000 },
        JobError::Cancelled,
    ]);
    let mut reports = Vec::new();
    for error in &errors {
        for reached in [
            Reached::Check,
            Reached::Settings,
            Reached::Rows,
            Reached::Waiting,
        ] {
            for (label, printed, of) in [(1, 0, 1), (1, 0, 99), (98, 97, 99)] {
                let label = if reached == Reached::Check { 1 } else { label };
                let printed = if reached == Reached::Check {
                    0
                } else {
                    printed
                };
                reports.push(RunReport {
                    printed,
                    of,
                    end: RunEnd::Failed {
                        label,
                        reached,
                        error: error.clone(),
                    },
                });
            }
        }
    }
    reports
        .into_iter()
        .max_by_key(|r| {
            job_says(D110_M_NAME, r, LinkAfter::Up, &Sent::at(D3_GAP))
                .chars()
                .count()
        })
        .expect("a failure")
}

/// The pane with its job line, and with the longest job failure on its step line,
/// wrapped, ends above the status line at every scale, with and without the grey
/// half, with the job line, the step line, Close and every image inside it, and
/// the view keeps its pinned size.
#[test]
fn the_pane_fits_with_the_job_line() {
    let report = longest_job_failure();
    let words = job_says(D110_M_NAME, &report, LinkAfter::Up, &Sent::at(D3_GAP));
    for (label, list) in layout_labels() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for case in ["printing", "failed"] {
                let (_dir, a) = with_label(&format!("fits_{case}_{list}_{scale}"), &label);
                let plug = Rc::new(HeldPlug::default());
                let (ui, _wired) = probe_on(start(Some(&a)), plug.clone(), scale);
                let how = format!("{case} with {list} issues at scale {scale}");
                if scale == 1.0 {
                    assert_eq!((ui.get_view_px_w(), ui.get_view_px_h()), (709, 525));
                }
                connected(&ui, &plug, d110_m());
                set_copies(&ui, "99");
                activate(&ui, "Print");
                assert_eq!(prints_of(&plug), [(1, 99)], "{how}");
                news(
                    &plug,
                    RunNews::Printer {
                        n: 99,
                        of: 99,
                        print_percent: 100,
                        feed_percent: 100,
                    },
                );
                let line = "Label 99 of 99: the printer says 100% printed, 100% fed.";
                let watched = if case == "printing" {
                    assert_eq!(pane_text(&ui, "Print job"), line, "{how}");
                    "Print job"
                } else {
                    hear(
                        &plug,
                        Heard::JobEnded {
                            ticket: 1,
                            report: report.clone(),
                            link: LinkAfter::Up,
                        },
                    );
                    assert_eq!(pane_text(&ui, "Printer link"), words, "{how}");
                    assert!(find_button(&ui, "Print").is_some(), "{how}");
                    "Printer link"
                };
                let pane = group_of(&ui, "Print").expect("the print pane is shown");
                let bottom = PANE_TOP + pane.size().height;
                let status = status_of(&ui).absolute_position().y;
                assert!(
                    bottom <= status,
                    "{how}: the pane ends at {bottom}, below the status line's top at {status}"
                );
                let text = pane
                    .query_descendants()
                    .match_accessible_role(AccessibleRole::Text)
                    .match_predicate(move |h| h.accessible_label().is_some_and(|l| l == watched))
                    .find_first()
                    .expect("the watched line");
                if case == "failed" {
                    let facts = pane
                        .query_descendants()
                        .match_accessible_role(AccessibleRole::Text)
                        .match_predicate(|h| {
                            h.accessible_label()
                                .is_some_and(|l| l == "Size and sending")
                        })
                        .find_first()
                        .expect("the facts line");
                    assert!(
                        text.size().height >= 1.5 * facts.size().height,
                        "{how}: the step line wraps: {} against {}",
                        text.size().height,
                        facts.size().height
                    );
                }
                for (name, end) in [
                    (watched, ends_at(&text)),
                    ("Close", ends_at(&button_of(&ui, "Close"))),
                ] {
                    assert!(
                        end <= bottom,
                        "{how}: {name} ends at {end}, past a pane ending at {bottom}"
                    );
                }
                // Once the job has ended, the density and the label types, each
                // inside the pane.
                let mut inside = Vec::new();
                let settings: Vec<ElementHandle> = pane
                    .query_descendants()
                    .match_predicate(|h| {
                        matches!(
                            h.accessible_role(),
                            Some(AccessibleRole::Spinbox | AccessibleRole::RadioButton)
                        )
                    })
                    .find_all();
                if case == "failed" {
                    assert_eq!(settings.len(), 3, "{how}: the density and two label types");
                    for s in &settings {
                        inside.push(("a setting", ends_at(s)));
                        let right = s.absolute_position().x + s.size().width;
                        assert!(
                            right <= pane.size().width,
                            "{how}: a setting ends at {right} across a pane {} wide",
                            pane.size().width
                        );
                    }
                } else {
                    assert_eq!(settings.len(), 0, "{how}: none during the job");
                }
                for (name, end) in inside {
                    assert!(
                        end <= bottom,
                        "{how}: {name} ends at {end}, past a pane ending at {bottom}"
                    );
                }
                // Across: the button row, at its widest once the job has ended,
                // stays inside the pane, measured from the pane's own left.
                if case == "failed" {
                    let width = pane.size().width;
                    let copies = copies_field(&ui);
                    let close = button_of(&ui, "Close");
                    let right = close.absolute_position().x + close.size().width;
                    assert!(
                        copies.absolute_position().x >= 0.0 && right <= width,
                        "{how}: the row runs from {} to {right} in a pane {width} wide",
                        copies.absolute_position().x
                    );
                }
                images_fit(&ui, &how, halves_of(list));
            }
        }
    }
}

// --- Density and label type ---

fn density_field(ui: &InsProbe) -> Option<ElementHandle> {
    group_of(ui, "Print")
        .expect("the print pane is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Spinbox)
        .match_predicate(|h| h.accessible_label().is_some_and(|l| l == "Density"))
        .find_first()
}

/// A density chosen in the pane draws nothing again: the proof, its revision
/// and its generation stay, the keyboard stays on the density through each
/// step's push, and Print straight after sends the proof's own page with the
/// choice. The job's skip of a chosen density is said after its ending, on the
/// status line and the step line.
#[test]
fn a_chosen_density_draws_nothing_again_and_goes_with_the_print() {
    let (_dir, a) = with_a("density_print");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    let before = wired.prints.proof().expect("proved");
    let page = before.page.clone().expect("a page");
    let status = ui.get_status();
    // From Close, six stops back is the density; each Down after the first
    // reaches it only if the push the step before took left the keyboard there.
    for _ in 0..6 {
        press(ui.window(), Key::Tab, true, false);
        settle();
    }
    let value = |ui: &InsProbe| {
        density_field(ui)
            .and_then(|f| f.accessible_value())
            .map(|v| v.to_string())
    };
    for want in ["2", "1", "1"] {
        key(&ui, Key::DownArrow);
        assert_eq!(value(&ui).as_deref(), Some(want), "1 is the least");
    }
    // And back to Close.
    for _ in 0..6 {
        press(ui.window(), Key::Tab, false, false);
        settle();
    }
    let after = wired.prints.proof().expect("proved");
    assert_eq!(
        (after.rev, after.generation, after.stamp),
        (before.rev, before.generation, before.stamp)
    );
    assert_eq!(ui.get_status(), status, "a step says nothing");
    assert!(
        pane_text(&ui, "Size and sending").ends_with(" \u{b7} density 1, labels with gaps"),
        "{}",
        pane_text(&ui, "Size and sending")
    );

    print_by_keyboard(&ui);
    assert_eq!(
        plug.orders().last(),
        Some(&(
            1,
            Order::Print {
                page,
                labels: 1,
                chosen: Chosen {
                    density: Some(1),
                    label_type: Some(LabelType::Gap),
                },
            }
        ))
    );
    news(&plug, RunNews::Checking);
    news(&plug, RunNews::Starting { n: 1, of: 1 });
    news(
        &plug,
        RunNews::Skipped {
            n: 1,
            of: 1,
            setting: Setting::Density,
        },
    );
    ended(&plug, 1, 1, RunEnd::Done);
    let said = "Printed on D110_M-GB28010920. D110_M-GB28010920 did not take density 1 and \
                printed at its own setting.";
    assert_eq!(ui.get_status(), said);
    assert_eq!(pane_text(&ui, "Printer link"), said);
    // The choice is still there for the next print.
    assert_eq!(
        density_field(&ui)
            .and_then(|f| f.accessible_value())
            .as_deref(),
        Some("1")
    );
}

/// A choice lasts the window's life, per model: it is there again when the
/// pane is closed and opened again, and when the D110_M is disconnected, a D110
/// connected and the D110_M connected once more; the D110 starts from its own
/// defaults meanwhile.
#[test]
fn a_choice_survives_closing_the_pane_and_a_reconnect() {
    let (_dir, a) = with_a("choice_kept");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    for _ in 0..2 {
        density_field(&ui)
            .expect("the density")
            .invoke_accessible_increment_action();
        settle();
    }
    type_radio(&ui, "Transparent").invoke_accessible_default_action();
    settle();
    let chosen = |ui: &InsProbe| {
        (
            density_field(ui)
                .and_then(|f| f.accessible_value())
                .map(|v| v.to_string()),
            type_radio(ui, "Transparent").accessible_checked(),
            type_radio(ui, "Gap").accessible_checked(),
        )
    };
    let five_clear = (Some("5".to_string()), Some(true), Some(false));
    assert_eq!(chosen(&ui), five_clear);

    key(&ui, Key::Escape);
    assert!(group_of(&ui, "Print").is_none(), "Escape closed it");
    ctrl(&ui, "p");
    assert_eq!(chosen(&ui), five_clear, "after Escape and Control+P");

    for (closed, (name, facts, want)) in (1..).zip([
        (
            "D110-X",
            mock::facts(2304, "D110-X"),
            (Some("2".to_string()), Some(false), Some(true)),
        ),
        (D110_M_NAME, d110_m(), five_clear.clone()),
    ]) {
        activate(&ui, "Disconnect");
        hear(&plug, Heard::Closed { ticket: closed });
        let ticket = closed + 1;
        activate(&ui, "Connect");
        hear(
            &plug,
            Heard::Found {
                ticket,
                seen: vec![heard_printer(0, name, true)],
            },
        );
        activate(&ui, name);
        hear(&plug, Heard::Ready { ticket, facts });
        assert_eq!(chosen(&ui), want, "{name}");
    }
}

fn type_radio(ui: &InsProbe, face: &str) -> ElementHandle {
    let wanted = face.to_string();
    group_of(ui, "Print")
        .expect("the print pane is shown")
        .query_descendants()
        .match_accessible_role(AccessibleRole::RadioButton)
        .match_predicate(move |h| h.accessible_label().is_some_and(|l| l == wanted.as_str()))
        .find_first()
        .unwrap_or_else(|| panic!("no label type {face:?} in the pane"))
}

/// The range is the connected model's: a D110 has its own, nothing is offered
/// once it is disconnected, and a D110_M connected next has its.
#[test]
fn the_range_is_the_connected_models() {
    let (_dir, a) = with_a("range_per_model");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    assert!(density_field(&ui).is_none(), "nothing connected");
    activate(&ui, "Connect");
    hear(
        &plug,
        Heard::Found {
            ticket: 1,
            seen: vec![heard_printer(0, "D110-X", true)],
        },
    );
    activate(&ui, "D110-X");
    hear(
        &plug,
        Heard::Ready {
            ticket: 1,
            facts: mock::facts(2304, "D110-X"),
        },
    );
    let field = density_field(&ui).expect("the D110's density");
    assert_eq!(
        (
            field.accessible_value().as_deref(),
            field.accessible_value_minimum(),
            field.accessible_value_maximum()
        ),
        (Some("2"), Some(1.0), Some(3.0))
    );
    activate(&ui, "Disconnect");
    hear(&plug, Heard::Closed { ticket: 1 });
    assert!(density_field(&ui).is_none());

    activate(&ui, "Connect");
    hear(
        &plug,
        Heard::Found {
            ticket: 2,
            seen: vec![heard_printer(0, D110_M_NAME, true)],
        },
    );
    activate(&ui, D110_M_NAME);
    hear(
        &plug,
        Heard::Ready {
            ticket: 2,
            facts: d110_m(),
        },
    );
    let field = density_field(&ui).expect("the D110_M's density");
    assert_eq!(
        (
            field.accessible_value().as_deref(),
            field.accessible_value_minimum(),
            field.accessible_value_maximum()
        ),
        (Some("3"), Some(1.0), Some(5.0))
    );
}

// --- The grey half ---

/// The corpus's checker alone on its 40 by 12 mm label, pure black and white,
/// under a threshold of `threshold`: printed as it is up to 254, and with its
/// 512 white dots inked at 255.
fn checker_alone(threshold: u8) -> Label {
    let mut label = Label::from_json(IMAGES).expect("the images corpus label");
    label.elements.truncate(1);
    let ElementOrRaw::Known(Element::Image(i)) = &mut label.elements[0] else {
        panic!("the corpus's first element is the checker");
    };
    assert_eq!(i.path, "checker.png");
    i.threshold = Some(threshold);
    label
}

/// Artwork whose dots print otherwise than its greys look shows the greys under
/// the dots: the same size, left edges aligned, the dots first, each named for
/// itself.
#[test]
fn the_grey_half_shows_under_the_dots_for_artwork() {
    let (_dir, a) = with_label("grey_under_dots", &art_label());
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug);
    ctrl(&ui, "p");
    let images = images_in_pane(&ui);
    assert_eq!(images.len(), 2);
    assert_eq!(
        images[0].accessible_label().as_deref(),
        Some("What will print")
    );
    assert_eq!(
        images[1].accessible_label().as_deref(),
        Some("Greys, before dots")
    );
    let plane_px = (ui.get_preview_plane_px_w(), ui.get_preview_plane_px_h());
    let grey_px = (ui.get_preview_grey_px_w(), ui.get_preview_grey_px_h());
    assert_eq!(plane_px, (320, 96), "one pixel to the dot at scale 1");
    assert_eq!(grey_px, plane_px);
    let (dots, greys) = (&images[0], &images[1]);
    let below = dots.absolute_position().y + dots.size().height + 8.0;
    assert!(
        greys.absolute_position().y >= below - 0.01,
        "the greys start at {}, under dots ending at {below} less the spacing",
        greys.absolute_position().y
    );
    assert_eq!(dots.absolute_position().x, greys.absolute_position().x);
    let proof = wired.prints.proof().expect("proved");
    let grey = proof.grey.as_ref().expect("a grey half");
    shows_the_plane(&ui, proof.plane.as_ref().expect("a plane"));
    shows_the_grey(&ui, &grey.map);
    assert_eq!(
        greys.accessible_description().as_deref(),
        Some(proof.grey_says(None).as_str())
    );
}

/// A label whose greys are already its dots shows the dots alone, in the single
/// image's larger box: two pixels to the dot at scale 1, as before the grey half.
#[test]
fn a_black_and_white_label_shows_one_image() {
    let (_dir, a) = with_a("one_image");
    let plug = Rc::new(HeldPlug::default());
    let (ui, _wired) = probe(&a, plug);
    ctrl(&ui, "p");
    let images = images_in_pane(&ui);
    assert_eq!(images.len(), 1);
    assert_eq!(
        images[0].accessible_label().as_deref(),
        Some("What will print")
    );
    assert_eq!(ui.get_preview_grey_px_w(), 0);
    assert_eq!(
        (ui.get_preview_plane_px_w(), ui.get_preview_plane_px_h()),
        (640, 192)
    );
}

/// The art label's elements on a stock `feed` dots long, 96 across the head.
fn art_on(feed: i32) -> Label {
    let mut label = Label::new(feed, 96, Dpmm::DPI_203);
    label.elements = art_label().elements;
    label
}

/// The single box is the pane less 60 by 200, with no cap of its own: a 50 mm
/// black-and-white label is shown at two pixels to the dot at scale 1, where the
/// 640-pixel box before the grey half showed it at one, and a 100 mm one at one,
/// where that box halved it.
#[test]
fn a_wider_black_and_white_label_fills_the_single_box() {
    for (feed, px) in [(400, (800, 192)), (800, (800, 96))] {
        let mut label = reference_label();
        label.media = Label::new(feed, 96, Dpmm::DPI_203).media;
        label.canvas.feed = feed;
        let (_dir, a) = with_label(&format!("single_box_{feed}"), &label);
        let plug = Rc::new(HeldPlug::default());
        let (ui, _wired) = probe(&a, plug);
        ctrl(&ui, "p");
        assert_eq!(images_in_pane(&ui).len(), 1, "{feed} dots");
        assert_eq!(
            (ui.get_preview_plane_px_w(), ui.get_preview_plane_px_h()),
            px,
            "{feed} dots"
        );
    }
}

/// A label the dots are shown reduced for shows its grey reduced with them, at
/// the same scale and so the same size, and the grey's description ends with
/// the reduction the dots' description says. A 200 mm label at scale 1 is
/// halved to fit each half's 824 by 96 box; at scale 2 the 1648 by 192 box
/// holds it at one pixel to the dot.
#[test]
fn a_reduced_label_shows_its_grey_at_the_dots_scale() {
    for (scale, px, reduced) in [(1.0, (800, 48), true), (2.0, (1600, 96), false)] {
        let (_dir, a) = with_label(&format!("grey_reduced_{scale}"), &art_on(1600));
        let plug = Rc::new(HeldPlug::default());
        let (ui, wired) = probe_on(start(Some(&a)), plug, scale);
        ctrl(&ui, "p");
        let how = format!("200 mm at scale {scale}");
        images_fit(&ui, &how, 2);
        assert_eq!(
            (ui.get_preview_plane_px_w(), ui.get_preview_plane_px_h()),
            px,
            "{how}"
        );
        let proof = wired.prints.proof().expect("proved");
        let clause = "shown reduced: one pixel is 2 by 2 dots";
        let images = images_in_pane(&ui);
        let says = |i: usize| images[i].accessible_description().unwrap_or_default();
        assert_eq!(says(0).contains(clause), reduced, "{how}: {}", says(0));
        assert_eq!(says(1).ends_with(clause), reduced, "{how}: {}", says(1));
        let k = if reduced { 2 } else { 1 };
        assert_eq!(says(1), proof.grey_says(Some(k)), "{how}");
    }
}

/// An assistive technology's edit behind the pane proves it again, and the grey
/// half comes and goes with the proof. Two writes rather than Control+Z, which
/// does not reach the document while the pane is open.
#[test]
fn an_edit_behind_the_pane_brings_and_takes_the_grey_half() {
    let (_dir, a) = with_label("grey_comes_and_goes", &checker_alone(128));
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug);
    ui.invoke_select(1);
    settle();
    // Taken before the pane opens, behind which it is still reached.
    let threshold = field_of(&ui, "threshold");
    ctrl(&ui, "p");
    assert_eq!(images_in_pane(&ui).len(), 1);
    threshold.set_accessible_value("255");
    settle();
    let proof = wired.prints.proof().expect("proved");
    assert_eq!(proof.rev, wired.canvas.borrow().doc().revision());
    assert_eq!(images_in_pane(&ui).len(), 2);
    assert_eq!(
        (ui.get_preview_grey_px_w(), ui.get_preview_grey_px_h()),
        (ui.get_preview_plane_px_w(), ui.get_preview_plane_px_h())
    );
    assert!(group_of(&ui, "Print").is_some(), "the pane is still open");
    threshold.set_accessible_value("128");
    settle();
    assert_eq!(images_in_pane(&ui).len(), 1);
    assert_eq!(ui.get_preview_grey_px_w(), 0);
}

/// While a job runs the pane shows the job's own grey beside the job's own
/// dots, whatever is edited behind it, and the document's once the job ends.
#[test]
fn the_grey_half_follows_the_job() {
    let (_dir, a) = with_label("grey_follows_job", &checker_alone(255));
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    ui.invoke_select(1);
    settle();
    let threshold = field_of(&ui, "threshold");
    connected(&ui, &plug, d110_m());
    assert_eq!(images_in_pane(&ui).len(), 2);
    activate(&ui, "Print");
    assert_eq!(prints_of(&plug), [(1, 1)]);
    assert_eq!(image_label(&ui), "What is printing");
    let job = wired.prints.proof().expect("the job's proof");
    threshold.set_accessible_value("128");
    settle();
    assert_eq!(images_in_pane(&ui).len(), 2);
    let shown = wired.prints.proof().expect("proved");
    assert_eq!(shown.rev, job.rev, "the job's own proof");
    assert_ne!(shown.rev, wired.canvas.borrow().doc().revision());
    shows_the_grey(&ui, &shown.grey.as_ref().expect("a grey half").map);
    ended(&plug, 1, 1, RunEnd::Done);
    assert_eq!(images_in_pane(&ui).len(), 1);
    assert_eq!(image_label(&ui), "What will print");
    assert_eq!(ui.get_preview_grey_px_w(), 0);
}

/// The longest issue list and the grey half together: the list scrolls, the pane
/// fits the window with Close inside it, and the images add no Tab stop.
#[test]
fn a_long_issue_list_with_art_scrolls_inside_the_pane() {
    let (_dir, a) = with_label("long_list_art", &many_issues_with_art());
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    ctrl(&ui, "p");
    let rows = wired.prints.proof().expect("proved").issue_rows();
    assert_eq!(rows.len(), 8, "{rows:?}");
    assert_eq!(images_in_pane(&ui).len(), 2);
    let pane = group_of(&ui, "Print").expect("the preview is shown");
    let room = ui.window().size().height as f32 - 84.0 - 12.0;
    assert!(
        pane.size().height <= room,
        "the pane is {} tall with {room} to spare",
        pane.size().height
    );
    let close = button_of(&ui, "Close");
    let bottom = close.absolute_position().y + close.size().height;
    assert!(
        bottom <= pane.absolute_position().y + pane.size().height,
        "Close ends at {bottom}, inside the pane"
    );
    // From Connect, round Close, every row and Connect again, to Close.
    for _ in 0..rows.len() + 3 {
        key(&ui, Key::Tab);
    }
    key(&ui, Key::Return);
    assert!(group_of(&ui, "Print").is_none(), "Return pressed Close");
    assert_eq!(plug.orders(), []);
}

/// The probe at `width` by `height` logical pixels, as about_flow sizes it, with
/// the window's own size given in device pixels: the testing backend hands back
/// a logical size it is given as that many device pixels, so at any scale but 1
/// print.rs would otherwise fit the image to a narrower window than the pane is
/// laid out in.
fn sized(ui: &InsProbe, width: f32, height: f32) {
    let scale = ui.window().scale_factor();
    ui.set_probe_width(width);
    ui.set_probe_height(height);
    ui.window().set_size(slint::PhysicalSize::new(
        (width * scale).round() as u32,
        (height * scale).round() as u32,
    ));
    settle();
}

/// Whether the dots of a page `dots` tall are drawn at a whole number of pixels
/// to the dot, or of dots to the pixel, never at a fraction: a height of `dots`
/// times a whole number, or `dots` shared out a whole number to the pixel, the
/// last pixel taking what is left.
fn whole_dots(ui: &InsProbe, dots: u32) -> bool {
    let px = u32::try_from(ui.get_preview_plane_px_h()).unwrap_or(0);
    px > 0 && (px % dots == 0 || (1..=64).any(|k| dots.div_ceil(k) == px))
}

/// Everything a connected pane offers - each setting, Copies, Print and Close -
/// runs across inside the pane and ends at or above its bottom, and so does
/// every image.
fn all_inside(ui: &InsProbe, how: &str, halves: usize) {
    let pane = group_of(ui, "Print").expect("the print pane is shown");
    let (pane_w, bottom) = (pane.size().width, PANE_TOP + pane.size().height);
    let mut offered: Vec<ElementHandle> = pane
        .query_descendants()
        .match_predicate(|h| {
            matches!(
                h.accessible_role(),
                Some(AccessibleRole::Spinbox | AccessibleRole::RadioButton)
            )
        })
        .find_all();
    assert!(!offered.is_empty(), "{how}: the settings are shown");
    offered.extend([
        copies_field(ui),
        button_of(ui, "Print"),
        button_of(ui, "Close"),
    ]);
    for h in &offered {
        let (x, right) = (
            h.absolute_position().x,
            h.absolute_position().x + h.size().width,
        );
        assert!(
            x >= 0.0 && right <= pane_w && ends_at(h) <= bottom,
            "{how}: {:?} runs from {x} to {right} and ends at {}, in a pane {pane_w} wide \
             ending at {bottom}",
            h.accessible_label(),
            ends_at(h)
        );
    }
    images_fit(ui, how, halves);
}

/// The density, the label types and Close stay inside the connected pane in
/// smaller windows, for the D110_M and for a model with five label types (the
/// B18, wire id 3584): in a pane too narrow for the whole row the label types
/// go under the density, on one line of their own. The pane is 920 pixels wide
/// in a window 960 or wider, so 1200 stands for those; measured headless under
/// Slint 1.19, the B18's row stays on one line in a pane 801 wide and wraps in
/// one 800 wide, a window 840 wide, so 900 and 800 stand either side.
///
/// Down, the pane gives way rather than the row: past the room the issue list
/// scrolls to its least, and then the image is fitted to what is left, at a
/// whole number of pixels to the dot or of dots to the pixel. So in 12i's 1093
/// by 560 window, freshly connected and after the longest job failure wrapped on
/// the step line, the settings, Copies, Print and Close lie inside the pane at
/// every scale, with and without the grey half, and so does the 960 by 480
/// window. What is asserted is that containment, never a height a face decides.
/// In a window 1093 wide and far shorter - 440 tall for the reference label, 520
/// with the longest issue list and the grey half - the image gives way whatever
/// the face; in the default window it keeps its whole box, and it has it back
/// once a short window grows again.
#[test]
fn the_settings_stay_inside_the_pane_in_smaller_windows() {
    for (width, height) in [
        (1200.0, 676.0),
        (900.0, 676.0),
        (800.0, 600.0),
        (700.0, 560.0),
        (1093.0, 560.0),
        (960.0, 480.0),
    ] {
        for (wire, name) in [(2320u16, D110_M_NAME), (3584, "B18-X")] {
            let (_dir, a) = with_a(&format!("smaller_{width}_{height}_{wire}"));
            let plug = Rc::new(HeldPlug::default());
            let (ui, _wired) = probe(&a, plug.clone());
            sized(&ui, width, height);
            connected(&ui, &plug, mock::facts(wire, name));
            let how = format!("{name} in {width} x {height}");
            let pane = group_of(&ui, "Print").expect("the print pane is shown");
            let settings: Vec<ElementHandle> = pane
                .query_descendants()
                .match_predicate(|h| {
                    matches!(
                        h.accessible_role(),
                        Some(AccessibleRole::Spinbox | AccessibleRole::RadioButton)
                    )
                })
                .find_all();
            let types = if wire == 2320 { 2 } else { 5 };
            assert_eq!(settings.len(), 1 + types, "{how}");
            all_inside(&ui, &how, 1);
            assert!(
                whole_dots(&ui, 96),
                "{how}: {}",
                ui.get_preview_plane_px_h()
            );
            // One line while the row fits, two once it does not.
            let wrapped = settings[1].absolute_position().y > settings[0].absolute_position().y;
            assert_eq!(wrapped, wire != 2320 && width <= 840.0, "{how}");
        }
    }

    // At scale 1, measured headless, each short window is over 100 pixels short
    // of what the pane needs with the whole image, and over 60 taller than what it
    // needs once the image has given way.
    for (label, list, short_h) in [
        (reference_label(), "none", 440.0),
        (many_issues_with_art(), "art-eight", 520.0),
    ] {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for failed in [false, true] {
                let how = format!("{list} issues at scale {scale}, failed {failed}");
                let (_dir, a) =
                    with_label(&format!("smaller_short_{list}_{scale}_{failed}"), &label);
                let plug = Rc::new(HeldPlug::default());
                let (ui, _wired) = probe_on(start(Some(&a)), plug.clone(), scale);
                sized(&ui, 1200.0, 672.0);
                connected(&ui, &plug, d110_m());
                let full = ui.get_preview_plane_px_h();
                all_inside(&ui, &format!("{how}, 1200 x 672"), halves_of(list));
                // Made short with the pane open.
                sized(&ui, 1093.0, 560.0);
                if failed {
                    set_copies(&ui, "99");
                    activate(&ui, "Print");
                    hear(
                        &plug,
                        Heard::JobEnded {
                            ticket: 1,
                            report: longest_job_failure(),
                            link: LinkAfter::Up,
                        },
                    );
                    assert!(find_button(&ui, "Print").is_some(), "{how}: Print is back");
                }
                all_inside(&ui, &format!("{how}, 1093 x 560"), halves_of(list));
                assert!(ui.get_preview_plane_px_h() <= full, "{how}");
                assert!(whole_dots(&ui, 96), "{how}");
                sized(&ui, 1093.0, short_h);
                all_inside(&ui, &format!("{how}, 1093 x {short_h}"), halves_of(list));
                let short = ui.get_preview_plane_px_h();
                assert!(short < full, "{how}: {short} of {full} in 1093 x {short_h}");
                assert!(whole_dots(&ui, 96), "{how}: {short}");
                sized(&ui, 1200.0, 672.0);
                assert_eq!(ui.get_preview_plane_px_h(), full, "{how}: given back");
                all_inside(&ui, &format!("{how}, 1200 x 672 again"), halves_of(list));
            }
        }
    }
}

#[test]
fn preview_callbacks_are_ignored_while_print_pane_is_closed() {
    let (_dir, a) = with_a("closed_pane_callbacks");
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    // Close the print pane cleanly.
    activate(&ui, "Close");
    assert!(!wired.filing.borrow().previewing());
    let orders_before = plug.orders();
    // Stale/AT invocations of preview callbacks while closed must be no-ops.
    ui.invoke_preview_act(2);
    ui.invoke_preview_act(0);
    ui.invoke_preview_copies_edited("5".into());
    ui.invoke_preview_density_stepped(1);
    settle();
    assert_eq!(plug.orders(), orders_before);
    assert!(!wired.prints.busy());
}

#[test]
fn a_clock_label_proves_and_prints_in_the_editor() {
    let (_dir, a) = with_label("clock_prints", &clock_label());
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());
    let proof = wired.prints.proof().expect("proved");
    assert!(proof.printable(), "{:?}", proof.stops);
    assert!(proof.plane.is_some());
    activate(&ui, "Print");
    assert_eq!(prints_of(&plug), [(1, 1)]);
}

#[test]
fn a_csv_label_auto_loads_browses_rows_and_prints_a_batch() {
    let label = Label::from_json(
        r#"{"format": "relabel-label", "version": 1,
            "media": {"feed_tenths_mm": 400, "head_tenths_mm": 120},
            "canvas": {"feed": 320, "head": 96, "dpmm": {"num": 8, "den": 1}},
            "data": {"kind": "csv_file", "path": "items.csv"},
            "elements": [{"type": "text", "id": 1,
                "frame": {"feed": 8, "head": 8, "feed_len": 200, "head_len": 40},
                "text": "{name}", "family": "Noto Sans", "size": 16.0}]}"#,
    )
    .expect("csv label");
    let (dir, a) = with_label("csv_batch", &label);
    fs::write(
        dir.join("items.csv"),
        "name,$times\nAlpha,2\nSkip,0\nBeta,1\n",
    )
    .unwrap();

    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());
    connected(&ui, &plug, d110_m());

    let p0 = wired.prints.proof().expect("proved row 0");
    assert!(p0.printable(), "{:?}", p0.stops);
    assert_eq!(p0.batch.as_ref().unwrap().preview_row, 0);
    assert_eq!(p0.batch.as_ref().unwrap().total_labels, 3);
    assert!(ui.get_preview_csv_shown());
    assert!(ui.get_preview_csv_says().contains("row 1 of 3"));

    // Step to row 2 (Beta vs Skip) via the Next row button.
    activate(&ui, "Next row");
    activate(&ui, "Next row");
    let p2 = wired.prints.proof().expect("proved row 2");
    assert_eq!(p2.batch.as_ref().unwrap().preview_row, 2);
    assert_ne!(
        p2.stamp, p0.stamp,
        "row 2 renders different text than row 0"
    );

    // Print sends Order::PrintBatch with Alpha x2 and Beta x1 (3 labels total).
    activate(&ui, "Print");
    match plug.orders().last() {
        Some((1, Order::PrintBatch { items, .. })) => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].1, 2);
            assert_eq!(items[1].1, 1);
        }
        other => panic!("expected Order::PrintBatch, got {other:?}"),
    }
    assert_eq!(ui.get_status(), "Printing 3 labels on D110_M-GB28010920.");
}

#[test]
fn a_missing_csv_can_be_chosen_from_the_print_pane_and_printed() {
    let label = Label::from_json(
        r#"{"format": "relabel-label", "version": 1,
            "media": {"feed_tenths_mm": 400, "head_tenths_mm": 120},
            "canvas": {"feed": 320, "head": 96, "dpmm": {"num": 8, "den": 1}},
            "data": {"kind": "csv_file", "path": "missing.csv"},
            "elements": [{"type": "text", "id": 1,
                "frame": {"feed": 8, "head": 8, "feed_len": 200, "head_len": 40},
                "text": "{name}", "family": "Noto Sans", "size": 16.0}]}"#,
    )
    .expect("csv label");
    let (dir, a) = with_label("csv_pick", &label);
    let picked_csv = dir.join("picked.csv");
    fs::write(&picked_csv, "name\nOne\nTwo\n").unwrap();

    let chooser = Rc::new(Scripted::new([relabel_gui::choose::Picked::Path(
        picked_csv,
    )]));
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe_with(start(Some(&a)), chooser, plug.clone(), 1.0);
    connected(&ui, &plug, d110_m());
    assert!(!wired.prints.proof().expect("proved").printable());
    assert!(ui.get_preview_csv_shown());

    activate(&ui, "Load CSV");
    let proof = wired.prints.proof().expect("reproved after pick");
    assert!(proof.printable(), "{:?}", proof.stops);
    assert_eq!(proof.batch.as_ref().unwrap().rows, 2);
    activate(&ui, "Print");
    assert!(matches!(
        plug.orders().last(),
        Some((1, Order::PrintBatch { items, .. })) if items.len() == 2
    ));
}

#[test]
fn printer_pane_scans_reads_rfid_runs_actions_shows_trace_and_persists_prefs() {
    let (_dir, a) = with_label("printer_pane_flow", &reference_label());
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());

    // Open Printer, Devices & Protocol Log pane from File bar.
    button_of(&ui, "Printer, devices and protocol log").invoke_accessible_default_action();
    settle();
    assert!(group_of(&ui, "Printer, devices and protocol log").is_some());

    // Toggle Show all devices and scan BLE -> Order::FindAll.
    button_of(&ui, "Show all devices: off").invoke_accessible_default_action();
    settle();
    assert!(ui.get_printer_pane_show_all());
    button_of(&ui, "Scan BLE").invoke_accessible_default_action();
    settle();
    assert!(matches!(
        plug.orders().last(),
        Some((1, Order::FindAll { secs: 4 }))
    ));

    // Deliver scan result with RSSI and connect from Devices tab.
    hear(
        &plug,
        Heard::Found {
            ticket: 1,
            seen: vec![Seen {
                key: DeviceKey(3),
                name: D110_M_NAME.into(),
                heard: true,
                rssi: Some(-54),
            }],
        },
    );
    button_of(&ui, &format!("{D110_M_NAME} (-54 dBm)")).invoke_accessible_default_action();
    settle();
    assert!(matches!(
        plug.orders().last(),
        Some((1, Order::Open { key: DeviceKey(3) }))
    ));
    hear(
        &plug,
        Heard::Ready {
            ticket: 1,
            facts: d110_m(),
        },
    );
    assert!(ui.get_printer_pane_connected());
    assert!(ui.get_printer_pane_identity().contains("D110_M"));
    assert_eq!(wired.prefs.snapshot().saved_printers.len(), 1);

    // Switch to Printer & RFID tab, read tag, and remember roll size.
    button_of(&ui, "Printer & RFID").invoke_accessible_default_action();
    settle();
    button_of(&ui, "Read RFID tag").invoke_accessible_default_action();
    settle();
    assert!(matches!(plug.orders().last(), Some((1, Order::ReadRfid))));
    let tag = relabel_proto::parse::RfidTag {
        uuid: [1, 2, 3, 4, 5, 6, 7, 8],
        barcode: "T1240".into(),
        serial: "SN42".into(),
        total: 160,
        used: 12,
        consumable_type: 1,
        capacity: Some(160),
    };
    hear(
        &plug,
        Heard::Rfid {
            ticket: 1,
            result: relabel_core::link::RfidResult::Tag(Box::new(tag)),
        },
    );
    assert!(ui.get_printer_pane_rfid().contains("T1240"));
    assert!(ui.get_printer_pane_can_remember_roll());
    button_of(&ui, "Remember roll size").invoke_accessible_default_action();
    settle();
    assert!(wired.prefs.snapshot().roll_for("T1240").is_some());
    assert!(ui.get_printer_pane_rfid().contains("Remembered roll size"));

    // Run an auto-shutdown setting action.
    button_of(&ui, "30 min").invoke_accessible_default_action();
    settle();
    assert!(matches!(
        plug.orders().last(),
        Some((
            1,
            Order::PrinterAction(relabel_core::link::PrinterAction::SetAutoShutdown(2))
        ))
    ));
    hear(
        &plug,
        Heard::ActionDone {
            ticket: 1,
            action: relabel_core::link::PrinterAction::SetAutoShutdown(2),
            result: Ok("Auto-shutdown set to level 2.".into()),
        },
    );
    assert!(
        ui.get_printer_pane_action_note()
            .contains("Auto-shutdown set to level 2.")
    );

    // Switch to Protocol log tab -> orders GetTrace and renders formatted frames.
    button_of(&ui, "Protocol log").invoke_accessible_default_action();
    settle();
    assert!(matches!(plug.orders().last(), Some((1, Order::GetTrace))));
    hear(
        &plug,
        Heard::Trace {
            ticket: 1,
            entries: vec![relabel_core::TraceEntry {
                outbound: true,
                at_ms: 15,
                id: 0xC1,
                name: "Connect",
                bytes: vec![0x03, 0x55, 0x55, 0xC1, 0x01, 0x01, 0xC1, 0xAA, 0xAA],
            }],
        },
    );
    assert!(ui.get_printer_pane_trace().contains("TX 0xC1 Connect"));
    assert!(ui.get_printer_pane_trace_summary().contains("1 frames"));

    // Close pane with Escape.
    key(&ui, Key::Escape);
    assert!(group_of(&ui, "Printer, devices and protocol log").is_none());
}

#[test]
fn serial_ports_and_m5_overrides_connect_disambiguate_and_persist() {
    let (_dir, a) = with_label("serial_and_overrides", &reference_label());
    let plug = Rc::new(HeldPlug::default());
    let (ui, wired) = probe(&a, plug.clone());

    // Open Printer pane and enumerate serial ports.
    button_of(&ui, "Printer, devices and protocol log").invoke_accessible_default_action();
    settle();
    button_of(&ui, "Scan serial").invoke_accessible_default_action();
    settle();
    assert!(matches!(plug.orders().last(), Some((0, Order::ListSerial))));

    hear(
        &plug,
        Heard::SerialPorts {
            ticket: 0,
            ports: vec![relabel_core::transport::serial::SerialPortInfo {
                path: "/dev/ttyUSB0".into(),
                label: "/dev/ttyUSB0 (USB serial)".into(),
            }],
        },
    );
    button_of(&ui, "/dev/ttyUSB0 (USB serial)").invoke_accessible_default_action();
    settle();
    assert!(matches!(
        plug.orders().last(),
        Some((1, Order::OpenSerial { path })) if path == "/dev/ttyUSB0"
    ));

    // Deliver ambiguous model (2305: D110 vs Hi-D110) over serial.
    hear(
        &plug,
        Heard::Ready {
            ticket: 1,
            facts: mock::facts(2305, "/dev/ttyUSB0"),
        },
    );
    assert_eq!(wired.prefs.snapshot().saved_printers[0].transport, "serial");

    // Switch to Printer & RFID tab, pick "Use D110", and apply V4 flow override.
    button_of(&ui, "Printer & RFID").invoke_accessible_default_action();
    settle();
    button_of(&ui, "Use D110").invoke_accessible_default_action();
    settle();
    match plug.orders().last() {
        Some((1, Order::SetOverrides(ov))) => {
            assert_eq!(ov.model_choice.as_deref(), Some("D110"));
        }
        other => panic!("expected SetOverrides, got {other:?}"),
    }
    assert!(
        ui.get_printer_pane_overrides_banner()
            .contains("Non-default overrides active: model D110")
    );

    button_of(&ui, "V4 flow").invoke_accessible_default_action();
    settle();
    button_of(&ui, "Apply overrides").invoke_accessible_default_action();
    settle();
    match plug.orders().last() {
        Some((1, Order::SetOverrides(ov))) => {
            assert_eq!(ov.flow, Some(relabel_proto::PrintFlow::V4));
            assert_eq!(ov.model_choice.as_deref(), Some("D110"));
        }
        other => panic!("expected SetOverrides with V4, got {other:?}"),
    }
    assert_eq!(wired.prefs.snapshot().overrides.flow.as_deref(), Some("V4"));

    // Reset overrides clears banner and persisted overrides.
    button_of(&ui, "Reset overrides").invoke_accessible_default_action();
    settle();
    assert!(ui.get_printer_pane_overrides_banner().is_empty());
    assert!(wired.prefs.snapshot().overrides.is_default());
}
