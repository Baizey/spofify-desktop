//! Synthetic native fixture. Build with `SLINT_STYLE=fluent-dark cargo build
//! --example output_picker_acceptance` to match the app's build style. Run with
//! `SLINT_BACKEND=winit-software` on an isolated display; pass a new screenshot
//! directory and optionally `review` (960×1080), `compact`, or `large`
//! (150% text at 480×440). Fit the requested viewport inside the test display.
//! No application runtime, account, audio, or socket is started.
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, SharedString, Timer, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

slint::slint! {
    import { DeviceRow, OutputPicker } from "../ui/output-picker.slint";
    import { Theme } from "../ui/theme.slint";
    export { Theme, DeviceRow }
    export component Fixture inherits Window {
        in property <length> fixture-width: 900px;
        in property <length> fixture-height: 550px;
        in property <[DeviceRow]> roster;
        in property <string> output-glyph;
        in property <bool> offline;
        in property <string> context: "synthetic-room";
        out property <bool> open: picker.open;
        in property <string> binding: "synthetic-binding";
        callback action(string, string, string, string);
        width: root.fixture-width; height: root.fixture-height;
        background: Theme.bg;
        picker := OutputPicker {
            x: root.fixture-width - 100px; y: root.fixture-height - 58px;
            width: 36px; window-width: root.fixture-width;
            devices: root.roster; output-glyph: root.output-glyph;
            offline: root.offline; context-key: root.context; binding-key: root.binding;
            device-action(op, id, name, binding) => { root.action(op, id, name, binding); }
        }
    }
}

type RowAction = (String, String, String);
type Point = (f32, f32);
const PANEL: [u8; 3] = [30, 35, 36];
const HOVER: [u8; 3] = [41, 48, 50];
const FOCUS: [u8; 3] = [223, 189, 120];
const MINT: [u8; 3] = [102, 227, 180];

fn row(
    id: &str,
    name: &str,
    glyph: &str,
    selected: bool,
    available: bool,
    can_play: bool,
) -> DeviceRow {
    DeviceRow {
        id: id.into(),
        name: name.into(),
        glyph: glyph.into(),
        selected,
        available,
        can_play,
    }
}
fn baseline() -> Vec<DeviceRow> {
    vec![
        row("current", "Workstation", "desktop-output", true, true, true),
        row("first", "Studio", "desktop-output", false, true, true),
        row("second", "Studio", "mobile-output", false, true, true),
        row(
            "controller",
            "Library controller",
            "neutral-output",
            false,
            true,
            false,
        ),
        row("disconnected", "Travel laptop", "", false, false, true),
    ]
}
fn set(ui: &Fixture, rows: Vec<DeviceRow>) {
    ui.set_output_glyph(
        rows.iter()
            .find(|row| row.selected && row.available && row.can_play)
            .map_or_else(|| "neutral-output".into(), |row| row.glyph.clone()),
    );
    ui.set_roster(ModelRc::new(VecModel::from(rows)));
}
fn pointer(ui: &Fixture, p: Point, pressed: Option<bool>) {
    let position = LogicalPosition::new(p.0, p.1);
    let button = PointerEventButton::Left;
    ui.window().dispatch_event(match pressed {
        None => WindowEvent::PointerMoved { position },
        Some(true) => WindowEvent::PointerPressed { position, button },
        Some(false) => WindowEvent::PointerReleased { position, button },
    });
}
fn click(ui: &Fixture, p: Point) {
    pointer(ui, p, None);
    pointer(ui, p, Some(true));
    pointer(ui, p, Some(false));
}
fn keys(ui: &Fixture, text: SharedString) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}
fn key(ui: &Fixture, key: Key) {
    keys(ui, key.into());
}
fn held_key(ui: &Fixture, key: Key, repeats: usize) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
    for _ in 0..repeats {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressRepeated { text: key.into() });
    }
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
}
fn type_name(ui: &Fixture, name: &str) {
    for c in name.chars() {
        keys(ui, c.to_string().into());
    }
}
fn receipt(actions: &RefCell<Vec<RowAction>>, expected: RowAction) {
    assert_eq!(actions.take(), vec![expected]);
}
fn no_action(actions: &RefCell<Vec<RowAction>>) {
    assert!(actions.borrow().is_empty());
}
fn snapshot(ui: &Fixture) -> image::RgbaImage {
    let frame = ui.window().take_snapshot().expect("native render");
    image::RgbaImage::from_raw(frame.width(), frame.height(), frame.as_bytes().to_vec()).unwrap()
}
fn color(frame: &image::RgbaImage, p: Point) -> [u8; 3] {
    frame.get_pixel(p.0 as u32, p.1 as u32).0[..3]
        .try_into()
        .unwrap()
}
fn band(y: f32, height: f32, x: f32, width: f32, frame: &image::RgbaImage, rgb: [u8; 3]) -> usize {
    (y as u32..(y + height) as u32)
        .map(|row| {
            (x as u32..(x + width) as u32)
                .filter(|col| color(frame, (*col as f32, row as f32)) == rgb)
                .count()
        })
        .sum()
}

fn exercise(ui: &Fixture, actions: &RefCell<Vec<RowAction>>, output: PathBuf, density: f32) {
    let width = ui.get_fixture_width();
    let height = ui.get_fixture_height();
    let trigger = (width - 82., height - 40.);
    let left = width - 334.; // right-clamped, with 8px viewport margin
    let bottom = height - 64.;
    let save = |name: &str| {
        let frame = snapshot(ui);
        assert!(frame.width() >= width as u32 && frame.height() >= height as u32);
        let frame = image::imageops::crop_imm(&frame, 0, 0, width as u32, height as u32).to_image();
        frame.save(output.join(format!("{name}.png"))).unwrap();
        frame
    };
    let top = |frame: &image::RgbaImage| {
        (0..bottom as u32)
            .find(|y| color(frame, (left + 163., *y as f32)) == PANEL)
            .expect("visible, viewport-clamped picker") as f32
            - 1.
    };
    let header = 46f32.max(37. * density);
    let one = 38f32.max(30. * density);
    let two = 46f32.max(40. * density);
    set(ui, baseline());
    click(ui, trigger);
    assert!(ui.get_open());
    pointer(ui, (left - 10., bottom), None);
    let normal = save("01-compact");
    let y = top(&normal);
    let current_y = y + header + two / 2.;
    let first_y = y + header + two + one / 2.;
    let last_y = y + header + 2. * two + 2. * one + two / 2.;
    let pencil = (left + 296., current_y);
    let first = (left + 110., first_y);
    let probe = (left + 200., first_y);
    let glyph = |frame: &image::RgbaImage, center: f32| {
        image::imageops::crop_imm(
            frame,
            left as u32 + 16,
            (center - 10.).round() as u32,
            20,
            20,
        )
        .to_image()
    };
    assert_ne!(
        glyph(&normal, first_y),
        glyph(&normal, first_y + one),
        "duplicate labels must render different authoritative glyphs"
    );
    let mut kind_update = baseline();
    kind_update[1].glyph = "mobile-output".into();
    kind_update[3].glyph = "mobile-output".into();
    kind_update[4].glyph = "desktop-output".into();
    set(ui, kind_update);
    let refreshed_kind = save("15-kind-refresh");
    assert_eq!(
        glyph(&refreshed_kind, first_y),
        glyph(&normal, first_y + one)
    );
    set(ui, baseline());
    assert_eq!(
        glyph(&normal, last_y),
        glyph(&normal, last_y - two),
        "missing kind uses the same neutral outline as an explicit neutral glyph"
    );
    let neutral_row = glyph(&normal, last_y);
    assert!(neutral_row.pixels().any(|pixel| pixel.0[..3] != PANEL));
    assert_ne!(neutral_row, glyph(&refreshed_kind, last_y));
    assert_ne!(neutral_row, glyph(&refreshed_kind, last_y - two));
    // Check the leading-independent selection marker; outline SVGs can have
    // different numbers of fully covered mint pixels at the same size.
    assert!(band(current_y - 10., 20., left + 252., 24., &normal, MINT) > 0);
    click(ui, (left + 92., current_y));
    no_action(actions);
    pointer(ui, first, None);
    let hover = save("02-hover");
    assert_eq!(color(&normal, probe), PANEL);
    assert_eq!(color(&hover, probe), HOVER);
    assert_eq!(color(&hover, (left + 7., first_y)), PANEL);
    assert_eq!(top(&hover), y, "hover shifted the panel");
    let unavailable = (left + 170., last_y);
    click(ui, unavailable);
    let disabled = save("03-unavailable");
    assert_eq!(color(&disabled, unavailable), PANEL);
    no_action(actions);
    key(ui, Key::Tab);
    let focus = save("04-keyboard-focus");
    assert!(band(first_y - one / 2., one, left + 9., 300., &focus, FOCUS) > 80);
    assert_eq!(
        color(&focus, probe),
        PANEL,
        "focus must not paint the hover face"
    );
    key(ui, Key::Return);
    receipt(actions, ("select".into(), "first".into(), "".into()));
    assert!(!ui.get_open());
    key(ui, Key::Return);
    assert!(ui.get_open(), "selection restores trigger focus");
    key(ui, Key::Escape);
    assert!(!ui.get_open());

    click(ui, trigger);
    click(ui, pencil);
    let rename = save("05-rename");
    let editor_y = top(&rename);
    assert!(band(editor_y + header, 72., left + 16., 294., &rename, FOCUS) > 100);
    key(ui, Key::Tab); // Cancel
    key(ui, Key::Backtab); // native reverse traversal must return to the input
    type_name(ui, "New name");
    let mut same_device = baseline();
    same_device[2].name = "Refreshed sibling".into();
    set(ui, same_device);
    let renamed = save("06-rename-draft");
    // Click a sibling while editing: no select and the input keeps its draft.
    let divider = (editor_y as u32 + 100..bottom as u32 - 15)
        .find(|px| color(&rename, (left + 130., *px as f32)) == [48, 54, 56])
        .expect("visible editor divider") as f32;
    click(ui, (left + 110., divider + 9. + one / 2.));
    no_action(actions);
    assert_eq!(top(&renamed), editor_y);
    key(ui, Key::Return);
    receipt(
        actions,
        ("rename".into(), "current".into(), "New name".into()),
    );
    assert!(ui.get_open());
    key(ui, Key::Return); // restored to pencil
    held_key(ui, Key::Escape, 5);
    assert!(
        ui.get_open(),
        "holding Escape must cancel rename, not dismiss the picker"
    );
    assert_eq!(top(&save("13-held-escape")), y);
    key(ui, Key::Return); // still on pencil, reopens the editor
    assert_eq!(top(&snapshot(ui)), editor_y);
    no_action(actions);
    key(ui, Key::Escape);
    key(ui, Key::Escape); // fresh press dismisses after editor cancel
    assert!(!ui.get_open());

    click(ui, trigger);
    let duplicate = (first.0, first.1 + one);
    pointer(ui, first, None);
    pointer(ui, first, Some(true));
    let mut reordered = baseline();
    reordered.swap(1, 2);
    set(ui, reordered);
    pointer(ui, first, Some(false));
    no_action(actions);
    assert!(ui.get_open());
    click(ui, duplicate);
    receipt(actions, ("select".into(), "first".into(), "".into()));

    let model = Rc::new(VecModel::from(baseline()));
    ui.set_roster(ModelRc::from(model.clone()));
    click(ui, trigger);
    key(ui, Key::Tab);
    // Update an existing model slot as well as replacing the model. The same
    // name at the same coordinates is not the same keyboard target.
    model.set_row_data(
        1,
        row("new-studio", "Studio", "desktop-output", false, true, true),
    );
    pointer(ui, (left - 10., bottom), None);
    key(ui, Key::Return);
    no_action(actions);
    assert!(
        !ui.get_open(),
        "reused focused slot should return focus to Close"
    );

    click(ui, trigger);
    click(ui, pencil);
    type_name(ui, "Must not leak");
    let save_button_pos = |frame: &image::RgbaImage| {
        let save_y = (top(frame) as u32..bottom as u32)
            .find(|px| color(frame, (left + 296., *px as f32)) == MINT)
            .expect("visible Save button") as f32
            + 3.;
        (left + 296., save_y)
    };
    let save_button = save_button_pos(&snapshot(ui));
    pointer(ui, save_button, None);
    pointer(ui, save_button, Some(true));
    let mut replacement = baseline();
    replacement[0].id = "replacement".into();
    set(ui, replacement);
    pointer(ui, save_button, Some(false));
    key(ui, Key::Return);
    no_action(actions);
    assert!(!ui.get_open(), "invalidated edit restores Close focus");

    // Cancel with the old Save gesture still down, then remount the same
    // device's editor. Old release must not submit the new epoch's draft.
    set(ui, baseline());
    click(ui, trigger);
    click(ui, pencil);
    type_name(ui, "Discarded");
    pointer(ui, save_button, None);
    pointer(ui, save_button, Some(true));
    key(ui, Key::Escape);
    key(ui, Key::Return);
    type_name(ui, "Fresh epoch");
    pointer(ui, save_button, Some(false));
    no_action(actions);
    let fresh_save = save_button_pos(&snapshot(ui));
    click(ui, fresh_save);
    receipt(
        actions,
        ("rename".into(), "current".into(), "Fresh epoch".into()),
    );
    key(ui, Key::Escape);

    // Binding at activation must not be re-read as the replacement binding
    // when an old roster release or editor Enter reaches the event loop.
    click(ui, trigger);
    pointer(ui, first, None);
    pointer(ui, first, Some(true));
    ui.set_binding("replacement-binding".into());
    pointer(ui, first, Some(false));
    assert!(!ui.get_open());
    no_action(actions);
    click(ui, trigger);
    click(ui, pencil);
    type_name(ui, "Stale room");
    ui.set_binding("synthetic-binding".into());
    key(ui, Key::Return);
    no_action(actions);
    // Slint applies binding change handlers before delivering the key. It may
    // reach the restored trigger and open the new popup, but not save a draft.
    if ui.get_open() {
        key(ui, Key::Escape);
    }
    assert!(!ui.get_open());

    // An ambiguous synthetic owner ID invalidates a live edit even when
    // the original index/ID still matches. Production rejects duplicate IDs.
    click(ui, trigger);
    click(ui, pencil);
    type_name(ui, "Ambiguous draft");
    let mut ambiguous = baseline();
    ambiguous.push(row(
        "current",
        "Workstation",
        "desktop-output",
        false,
        true,
        true,
    ));
    set(ui, ambiguous);
    key(ui, Key::Return);
    no_action(actions);
    assert!(!ui.get_open());
    set(ui, baseline());
    click(ui, trigger);
    ui.set_context("new synthetic context".into());
    pointer(ui, trigger, None); // next event applies the deferred change handlers
    assert!(!ui.get_open());

    let mut many = baseline();
    many.extend((0..40).map(|n| {
        row(
            &format!("extra-{n}"),
            &format!("Fixture device {n:02}"),
            "desktop-output",
            false,
            true,
            true,
        )
    }));
    set(ui, many);
    click(ui, trigger);
    let long = save("07-many");
    let long_y = top(&long);
    let wheel = LogicalPosition::new(left + 180., long_y + header + two + 8.);
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: wheel,
        delta_x: 0.,
        delta_y: -420.,
    });
    pointer(ui, (left - 8., bottom), None);
    let scrolled = save("08-scrolled");
    assert_ne!(long, scrolled);
    for _ in 0..28 {
        key(ui, Key::Tab);
    }
    let keyboard_scrolled = save("09-keyboard-scroll");
    assert!(
        band(
            long_y + header + two,
            bottom - long_y - header - two,
            left + 9.,
            302.,
            &keyboard_scrolled,
            FOCUS
        ) > 80
    );
    set(ui, baseline());
    let shrunk = save("10-shrunk");
    assert_eq!(top(&shrunk), y);
    click(ui, first);
    receipt(actions, ("select".into(), "first".into(), "".into()));

    let mut ghost = baseline();
    ghost[0].available = false;
    set(ui, ghost);
    click(ui, trigger);
    let disconnected = save("11-disconnected");
    assert_eq!(
        band(
            top(&disconnected),
            bottom - top(&disconnected),
            left + 9.,
            302.,
            &disconnected,
            MINT
        ),
        0
    );
    key(ui, Key::Escape);
    let mut controller_owner = baseline();
    controller_owner[0].can_play = false;
    set(ui, controller_owner);
    click(ui, trigger);
    let controller = save("14-controller-owner");
    assert_eq!(
        band(
            top(&controller),
            bottom - top(&controller),
            left + 9.,
            302.,
            &controller,
            MINT
        ),
        0
    );
    click(ui, pencil);
    assert_eq!(
        top(&snapshot(ui)),
        top(&controller),
        "controller-only owner must not expose rename"
    );
    no_action(actions);
    ui.set_offline(true);
    let offline = save("12-offline");
    assert_eq!(
        band(
            top(&offline),
            bottom - top(&offline),
            left + 9.,
            302.,
            &offline,
            MINT
        ),
        0
    );
    key(ui, Key::Escape);
    ui.set_offline(false);
    set(ui, vec![baseline().remove(0)]);
    click(ui, trigger);
    click(ui, (left + 100., bottom - 160.)); // blank part of the fixed popup envelope
    assert!(!ui.get_open());
    no_action(actions);

    set(ui, baseline());
    click(ui, trigger);
    click(ui, (first.0, first.1 + one)); // Phone with the same label as the computer above.
    receipt(actions, ("select".into(), "second".into(), "".into()));
    assert!(!ui.get_open());
    let mut phone = baseline();
    phone[0].selected = false;
    phone[2].selected = true; // authoritative selection response
    set(ui, phone.clone());
    click(ui, trigger);
    pointer(ui, (left - 10., bottom), None);
    let selected_phone = save("16-selected-phone");
    let trigger_glyph = |frame: &image::RgbaImage| {
        image::imageops::crop_imm(frame, trigger.0 as u32 - 10, trigger.1 as u32 - 10, 20, 20)
            .to_image()
    };
    let computer = trigger_glyph(&normal);
    let mobile = trigger_glyph(&selected_phone);
    assert_ne!(mobile, computer);
    let mut unknown = phone.clone();
    unknown[2].glyph = "neutral-output".into();
    unknown[2].name = "Phone".into(); // The label is not a trusted kind.
    set(ui, unknown);
    let neutral = trigger_glyph(&save("17-unknown-kind"));
    assert_ne!(neutral, computer);
    assert_ne!(neutral, mobile);
    set(ui, phone.clone());
    ui.set_offline(true);
    assert_eq!(trigger_glyph(&save("18-phone-offline")), neutral);
    ui.set_offline(false);
    phone[2].available = false;
    set(ui, phone);
    let no_reachable_output = save("19-phone-disconnected");
    assert_eq!(trigger_glyph(&no_reachable_output), neutral);
    assert_eq!(
        band(
            top(&no_reachable_output),
            bottom - top(&no_reachable_output),
            left + 9.,
            302.,
            &no_reachable_output,
            MINT
        ),
        0
    );
    key(ui, Key::Escape);
    no_action(actions);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(args.next().expect("provide a new screenshot directory"));
    let mode = args.next();
    assert!(args.next().is_none());
    std::fs::create_dir(&output)?;
    let (width, height, density) = match mode.as_deref().and_then(|m| m.to_str()) {
        None => (900., 550., 1.),
        Some("review") => (960., 1080., 1.),
        Some("compact") => (480., 440., 1.),
        Some("large") => (480., 440., 1.5),
        _ => panic!("expected review, compact or large"),
    };
    let ui = Fixture::new()?;
    ui.set_fixture_width(width);
    ui.set_fixture_height(height);
    ui.global::<Theme>().set_density(density);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let out = actions.clone();
    ui.on_action(move |op, id, name, binding| {
        assert_eq!(binding, "synthetic-binding");
        out.borrow_mut().push((op.into(), id.into(), name.into()));
    });
    let weak = ui.as_weak();
    let result = Rc::new(RefCell::new(None));
    let done = result.clone();
    Timer::single_shot(Duration::from_millis(300), move || {
        // Do not unwind across the platform event loop.
        *done.borrow_mut() = Some(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || {
                exercise(&weak.unwrap(), &actions, output, density);
            },
        )));
        slint::quit_event_loop().unwrap();
    });
    ui.run()?;
    if let Err(failure) = result.take().expect("fixture did not finish") {
        std::panic::resume_unwind(failure);
    }
    println!("PASS native output-picker ({width}x{height}, density {density})");
    Ok(())
}
