//! Opt-in offscreen walk of the real desktop: BOXCRAFT_SHOTS names an output folder and
//! BOXCRAFT_SHOTS_SCRIPT a file of steps. Needs no screen; wgpu picks a software adapter.
use crate::Desktop;
use boxcraft_engine::{Host, Manager, Status};
use craft_ui::runtime::frame::FrameInput;
use craft_ui::shell::{SuiteFollow, app::ShellApp};
use egui::{Context, Ui};
use egui_kittest::TestRenderer as _;
use egui_kittest::wgpu::WgpuTestRenderer;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

/// The desktop needs the fixture's context, which exists only once the fixture does.
/// The library, and the preferences folder when the desktop is to read and save preferences at all.
pub(crate) struct Late(pub(crate) Option<Desktop>, pub(crate) PathBuf, pub(crate) Option<PathBuf>);
impl ShellApp for Late {
    fn frame_input(&mut self) -> FrameInput {
        self.0.as_mut().map_or_else(|| FrameInput::new(Default::default()), ShellApp::frame_input)
    }
    fn suite_follow(&mut self) -> Option<&mut SuiteFollow> {
        self.0.as_mut()?.suite_follow()
    }
    fn logic(&mut self, ctx: &Context) {
        self.0
            .get_or_insert_with(|| {
                let manager = Manager::open(Some(self.1.clone())).expect("library");
                match &self.2 {
                    Some(folder) => {
                        let preferences = boxcraft_engine::PreferenceStore::open_at(folder);
                        Desktop::with_preferences(ctx, manager, None, preferences, None)
                    }
                    None => Desktop::new(ctx, manager, None),
                }
            })
            .logic(ctx);
    }
    fn ui(&mut self, ui: &mut Ui) {
        if let Some(desktop) = &mut self.0 {
            desktop.ui(ui);
        }
    }
}

/// The widget a step names. An open menu's item wins over a button of the same name behind it, and a
/// widget inside the window over one scrolled out of it. `enabled` asks only whether one can be
/// clicked yet, wherever the page has it.
fn find(fixture: &craft_ui::testing::Fixture, label: &str, enabled: bool) -> Option<craft_ui::testing::Target> {
    let tree = fixture.tree();
    let window = fixture.ctx().content_rect();
    let mut named: Vec<_> = tree
        .keys()
        .into_iter()
        .filter(|key| tree.name_of(*key) == Some(label) && !tree.is_disabled_key(*key))
        .filter_map(|key| Some((format!("{:?}", tree.role_of(key)?), fixture.target(key)?)))
        .filter(|(role, target)| !role.contains("Label") && (enabled || window.contains(target.center())))
        .collect();
    named.sort_by_key(|(role, _)| !role.contains("MenuItem"));
    named.first().map(|(_, target)| *target).or_else(|| fixture.by_label(label).filter(|_| !enabled))
}

/// Whether a pointer step at this target reaches the app. One outside the window lands nowhere, so the
/// walk logs it instead of carrying on as if the app had ignored the click.
fn on_screen(fixture: &craft_ui::testing::Fixture, target: &craft_ui::testing::Target) -> bool {
    fixture.ctx().content_rect().contains(target.center())
}

#[test]
#[ignore = "writes screenshots: set BOXCRAFT_SHOTS, BOXCRAFT_SHOTS_LIBRARY and BOXCRAFT_SHOTS_SCRIPT"]
fn walk_the_desktop_offscreen() {
    let out = PathBuf::from(std::env::var_os("BOXCRAFT_SHOTS").expect("BOXCRAFT_SHOTS"));
    let library = PathBuf::from(std::env::var_os("BOXCRAFT_SHOTS_LIBRARY").expect("BOXCRAFT_SHOTS_LIBRARY"));
    let script = std::fs::read_to_string(std::env::var_os("BOXCRAFT_SHOTS_SCRIPT").expect("script")).expect("script");
    std::fs::create_dir_all(&out).expect("output folder");
    // A walk can name a scratch preferences folder. Without one nothing is read or saved.
    let preferences = std::env::var_os("BOXCRAFT_SHOTS_PREFERENCES").map(PathBuf::from);
    let app = Rc::new(RefCell::new(Late(None, library, preferences)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.record_paint();
    fixture.settle();
    let mut renderer = WgpuTestRenderer::new();
    let mut log = String::new();
    for line in script.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (step, rest) = line.split_once(' ').unwrap_or((line, ""));
        match step {
            "shot" => {
                fixture.idle(2);
                let mut paint = fixture.take_paint().expect("recorded paint");
                renderer.handle_delta(&mut paint.textures_delta);
                let image = renderer.render(fixture.ctx(), &paint).expect("render");
                let file = std::fs::File::create(out.join(format!("{rest}.png"))).expect("png");
                craft_png::write_8bit(file, image.width(), image.height(), craft_png::Layout::Rgba, image.as_raw())
                    .expect("encode");
                let tree = fixture.tree();
                let mut names: Vec<String> = tree
                    .keys()
                    .into_iter()
                    .filter_map(|key| {
                        Some(format!(
                            "{:?} {:?}{}",
                            tree.role_of(key)?,
                            tree.name_of(key)?,
                            if tree.is_disabled_key(key) { " (disabled)" } else { "" }
                        ))
                    })
                    .collect();
                names.dedup();
                std::fs::write(out.join(format!("{rest}.txt")), names.join("\n")).expect("labels");
            }
            "click" | "rclick" => match find(&fixture, rest, false) {
                Some(target) if !on_screen(&fixture, &target) => log += &format!("OFF SCREEN {rest}\n"),
                Some(target) if step == "click" => {
                    fixture.click(&target);
                    fixture.settle();
                }
                Some(target) => {
                    let at = target.center();
                    fixture.frame(vec![egui::Event::PointerMoved(at)]);
                    fixture.frame(vec![craft_ui::testing::pointer::secondary(at, true)]);
                    fixture.frame(vec![craft_ui::testing::pointer::secondary(at, false)]);
                    fixture.settle();
                }
                None => log += &format!("NOT FOUND {rest}\n"),
            },
            // Keyboard focus, as a screen reader or Tab puts it there. `key Enter` or `key Space` then presses it.
            "focus-on" => match find(&fixture, rest, false) {
                Some(target) => {
                    fixture.access(craft_ui::testing::focus::AccessActionKind::Focus, &target);
                    fixture.settle();
                }
                None => log += &format!("NOT FOUND {rest}\n"),
            },
            "double" => match fixture.by_label(rest) {
                Some(target) if !on_screen(&fixture, &target) => log += &format!("OFF SCREEN {rest}\n"),
                Some(target) => {
                    let pos = target.center();
                    // Apart from any click before it, so the two count as one double click.
                    fixture.advance(1.);
                    fixture.frame(vec![egui::Event::PointerMoved(pos)]);
                    for pressed in [true, false, true, false] {
                        let button = egui::PointerButton::Primary;
                        fixture.frame(vec![egui::Event::PointerButton {
                            pos,
                            button,
                            pressed,
                            modifiers: Default::default(),
                        }]);
                    }
                    fixture.settle();
                }
                None => log += &format!("NOT FOUND {rest}\n"),
            },
            "move" => {
                let mut xy = rest.split(' ').map(|n| n.parse::<f32>().expect("number"));
                fixture
                    .frame(vec![egui::Event::PointerMoved(egui::pos2(xy.next().expect("x"), xy.next().expect("y")))]);
                fixture.settle();
            }
            "scroll" => {
                let mut n = rest.split(' ').map(|n| n.parse::<f32>().expect("number"));
                let at = egui::pos2(n.next().expect("x"), n.next().expect("y"));
                fixture.frame(vec![egui::Event::PointerMoved(at)]);
                fixture.frame(vec![craft_ui::testing::pointer::wheel(n.next().expect("dy"))]);
                fixture.settle();
            }
            "at" => {
                let mut xy = rest.split(' ').map(|n| n.parse::<f32>().expect("number"));
                fixture.click_at(egui::pos2(xy.next().expect("x"), xy.next().expect("y")));
                fixture.settle();
            }
            "type" => {
                fixture.type_text(rest);
                fixture.settle();
            }
            // Key presses, as a guest reads them. `type` sends text, which only host fields read.
            "keys" => {
                for letter in rest.chars() {
                    let plain = "`1234567890-=[]\\;',./";
                    let shifted = "~!@#$%^&*()_+{}|:\"<>?";
                    let (base, shift) = match shifted.find(letter) {
                        Some(at) => (plain[at..].chars().next().expect("same length"), true),
                        None => (letter.to_ascii_lowercase(), letter.is_ascii_uppercase()),
                    };
                    let name = match base {
                        ' ' => "Space".into(),
                        '`' => "Backtick".into(),
                        '-' => "Minus".into(),
                        '=' => "Equals".into(),
                        '[' => "OpenBracket".into(),
                        ']' => "CloseBracket".into(),
                        '\\' => "Backslash".into(),
                        ';' => "Semicolon".into(),
                        '\'' => "Quote".into(),
                        ',' => "Comma".into(),
                        '.' => "Period".into(),
                        '/' => "Slash".into(),
                        other => other.to_ascii_uppercase().to_string(),
                    };
                    let modifiers = if shift { egui::Modifiers::SHIFT } else { egui::Modifiers::NONE };
                    fixture.key(egui::Key::from_name(&name).expect("key on a US keyboard"), modifiers);
                }
                fixture.settle();
            }
            "key" => {
                let key = egui::Key::from_name(rest).expect("key name");
                fixture.key(key, egui::Modifiers::NONE);
                fixture.settle();
            }
            // A key with modifiers, such as `chord cmd+N` or `chord shift+Tab`.
            "chord" => {
                let mut modifiers = egui::Modifiers::NONE;
                let parts: Vec<&str> = rest.split('+').collect();
                for part in &parts[..parts.len() - 1] {
                    match *part {
                        "cmd" => modifiers |= egui::Modifiers::COMMAND,
                        "ctrl" => modifiers |= egui::Modifiers::CTRL,
                        "alt" => modifiers |= egui::Modifiers::ALT,
                        "shift" => modifiers |= egui::Modifiers::SHIFT,
                        other => panic!("modifier {other}"),
                    }
                }
                let key = egui::Key::from_name(parts[parts.len() - 1]).expect("key name");
                fixture.key(key, modifiers);
                fixture.settle();
            }
            // Log the node that has keyboard focus, as a screen reader is told: `FOCUS <tag>: <role> <name>`.
            "focus" => {
                let tree = fixture.tree();
                let key = craft_ui::testing::access::focused_key(tree);
                log += &format!("FOCUS {rest}: {:?} {:?}\n", tree.role_of(key), tree.name_of(key));
            }
            "size" => {
                let mut xy = rest.split(' ').map(|n| n.parse::<f32>().expect("number"));
                fixture.window(egui::vec2(xy.next().expect("w"), xy.next().expect("h")));
                fixture.settle();
            }
            // A verification, an installation or a boot ends when its button can be clicked.
            "until" => {
                let (ms, label) = rest.split_once(' ').expect("until MS LABEL");
                let end = std::time::Instant::now() + std::time::Duration::from_millis(ms.parse().expect("ms"));
                while find(&fixture, label, true).is_none() {
                    if std::time::Instant::now() > end {
                        log += &format!("TIMED OUT {label}\n");
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    fixture.idle(3);
                }
            }
            "wait" => {
                std::thread::sleep(std::time::Duration::from_millis(rest.parse().expect("ms")));
                fixture.idle(3);
            }
            // macOS draws the main menu in the system menu bar, which no click reaches from here.
            #[cfg(target_os = "macos")]
            "menu" => {
                if !app.borrow_mut().0.as_mut().is_some_and(|desktop| desktop.choose_native_menu_item(rest)) {
                    log += &format!("UNAVAILABLE {rest}\n");
                }
                fixture.settle();
            }
            "iso" => {
                if let Some(desktop) = &mut app.borrow_mut().0 {
                    let selected = desktop.selection;
                    desktop.attach(selected, PathBuf::from(rest));
                }
                fixture.settle();
            }
            // File dialogs are not drawn here: the next one asked for answers with this path.
            "pick" => {
                if let Some(desktop) = &mut app.borrow_mut().0 {
                    let path = PathBuf::from(rest);
                    desktop
                        .dialogs
                        .set_override(Some(Box::new(move |_| craft_dialogs::Answer::Paths(vec![path.clone()]))));
                }
            }
            "host" => {
                let reason = match rest {
                    "disabled" => {
                        "Hyper-V · Hyper-V is not enabled. Turn on the Hyper-V Windows feature, then restart."
                    }
                    "denied" => {
                        "Hyper-V · Hyper-V needs permission for this account. Add it to the Hyper-V Administrators group, then sign out and back in."
                    }
                    _ => "",
                };
                if let Some(desktop) = &mut app.borrow_mut().0 {
                    desktop.host = Host::probe();
                    if !reason.is_empty() {
                        desktop.host.status = Status::Unavailable { reason: reason.into() };
                    }
                    if rest == "no-whpx" {
                        desktop.host.backend = "Hyper-V";
                        desktop.host.status = Status::NativeReady;
                        desktop.host.fallback = Some(format!(
                            "Guests run in Hyper-V. {}",
                            "Windows Hypervisor Platform is not turned on. Turn on the Windows Hypervisor Platform feature, then restart."
                        ));
                    }
                }
                fixture.settle();
            }
            other => log += &format!("UNKNOWN {other}\n"),
        }
    }
    std::fs::write(out.join("log.txt"), log).expect("log");
}

/// A control that is off says why when pointed at. The Machine menu's keys reach the manager without a
/// click, and a command that is off ignores its key.
#[test]
fn a_disabled_start_says_why_and_machine_keys_run_only_the_commands_that_are_on() {
    use craft_keymap::{Chord, Key, Mods};
    let folder = std::env::temp_dir().join(format!("boxcraft-keys-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let mut manager = Manager::open(Some(library.clone())).expect("library");
    manager.create(boxcraft_engine::Definition { name: "Keys".into(), ..Default::default() }).expect("machine");
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    let asked = |app: &Rc<RefCell<Late>>| {
        let app = app.borrow();
        let desktop = app.0.as_ref().expect("desktop");
        (desktop.confirm_power.is_some(), desktop.confirm_remove)
    };
    // Start is off without an ISO, and pointing at it says what is missing.
    let start = fixture.by_label("Start from ISO").expect("start button");
    fixture.frame(vec![egui::Event::PointerMoved(start.center())]);
    fixture.advance(1.5);
    fixture.idle(3);
    let tree = fixture.tree();
    let tips: Vec<_> =
        tree.keys().into_iter().filter_map(|key| tree.name_of(key)).filter(|name| name.contains("ISO first")).collect();
    assert_eq!(tips.len(), 1, "{tips:?}");
    // The selected machine is powered off, so the reset key has nothing to reset.
    fixture.chord(Chord::new(Mods::CMD, Key::T));
    fixture.settle();
    assert_eq!(asked(&app), (false, false));
    // The remove key asks before anything is removed.
    fixture.chord(Chord::new(Mods::CMD, Key::R));
    fixture.settle();
    assert_eq!(asked(&app), (false, true));
    assert_eq!(app.borrow().0.as_ref().expect("desktop").manager.machines().len(), 1);
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// A field's accessible name starts with the text it shows, so voice control reaches it by what is on screen.
#[test]
fn the_download_pages_search_field_is_named_by_what_it_shows() {
    let folder = std::env::temp_dir().join(format!("boxcraft-search-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let app = Rc::new(RefCell::new(Late(None, folder.join("library.json"), None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    let download = find(&fixture, "Download ISO", false).expect("Download ISO");
    fixture.click(&download);
    fixture.settle();
    fixture.idle(2);
    // Each empty text field on the page, by its name, and the text drawn inside it: its placeholder.
    let tree = fixture.tree();
    let fields: Vec<(&str, Vec<&str>)> = tree
        .keys()
        .into_iter()
        .filter(|key| tree.role_of(*key).is_some_and(|role| format!("{role:?}").contains("TextInput")))
        .filter_map(|key| {
            let rect = fixture.target(key)?.rect;
            let shown = fixture.texts().iter().filter(|run| rect.contains_rect(run.rect)).map(|run| run.text.as_str());
            Some((tree.name_of(key).unwrap_or_default(), shown.collect()))
        })
        .collect();
    assert!(fields.iter().any(|(_, shown)| !shown.is_empty()), "no field shows a placeholder: {fields:?}");
    for (name, shown) in &fields {
        for text in shown {
            assert!(name.starts_with(text), "a field shows {text:?} but is named {name:?}");
        }
    }
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// Save changes says every refusal beside the field it is about, in the category that holds it, with the focus there
/// and an alert for a screen reader, and the status line repeats it. A refusal about no field is said above Save.
#[test]
fn a_refused_save_is_said_beside_its_field_and_reads_out() {
    let folder = std::env::temp_dir().join(format!("boxcraft-refused-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let mut manager = Manager::open(Some(library.clone())).expect("library");
    manager.create(boxcraft_engine::Definition { name: "Zed".into(), ..Default::default() }).expect("machine");
    manager.create(boxcraft_engine::Definition { name: "Fedora lab".into(), ..Default::default() }).expect("machine");
    let app = Rc::new(RefCell::new(Late(None, library.clone(), None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    let click = |fixture: &mut craft_ui::testing::Fixture, label: &str| {
        // Save changes sits below the window on a long page, and the categories above it once scrolled down. The
        // page shows between the toolbar and the status line.
        let page = egui::Rect::from_x_y_ranges(0.0..=1000., 100.0..=650.);
        for wheel in [2000., -2000.] {
            if find(fixture, label, false).is_some_and(|target| page.contains(target.center())) {
                break;
            }
            fixture.frame(vec![egui::Event::PointerMoved(egui::pos2(600., 400.))]);
            fixture.frame(vec![craft_ui::testing::pointer::wheel(wheel)]);
            fixture.settle();
        }
        let target = find(fixture, label, false).unwrap_or_else(|| panic!("{label} on screen"));
        fixture.click(&target);
        fixture.settle();
    };
    let replace = |fixture: &mut craft_ui::testing::Fixture, field: &str, text: &str| {
        click(fixture, field);
        fixture.key(egui::Key::A, egui::Modifiers::COMMAND);
        fixture.type_text(text);
        fixture.settle();
    };
    // What the page says: the alerts, the category rows marked, the focused field and the status line.
    let said = |fixture: &craft_ui::testing::Fixture, app: &Rc<RefCell<Late>>| {
        let tree = fixture.tree();
        let named = |role: &str| -> Vec<String> {
            tree.keys()
                .into_iter()
                .filter(|key| tree.role_of(*key).is_some_and(|r| format!("{r:?}").contains(role)))
                .filter_map(|key| tree.name_of(key).map(str::to_owned))
                .collect()
        };
        let categories = ["General", "System"];
        let marked: Vec<String> = named("ListItem")
            .into_iter()
            .filter(|name| categories.iter().any(|c| name.starts_with(&format!("{c},"))))
            .collect();
        let rect = fixture.ctx().memory(|m| m.focused()).and_then(|id| fixture.ctx().read_response(id)).map(|r| r.rect);
        let focused = tree
            .keys()
            .into_iter()
            .filter(|key| tree.role_of(*key).is_some_and(|r| format!("{r:?}").contains("TextInput")))
            .find(|key| fixture.target(*key).zip(rect).is_some_and(|(target, rect)| rect.contains(target.center())))
            .and_then(|key| tree.name_of(key).map(str::to_owned));
        let status = app.borrow().0.as_ref().expect("desktop").message.clone();
        (named("Alert"), marked, focused, status)
    };
    click(&mut fixture, "Settings");
    replace(&mut fixture, "Name", "Fedora lab");
    click(&mut fixture, "Save changes");
    let (alerts, marked, focused, status) = said(&fixture, &app);
    assert!(status.contains("already exists"), "{status}");
    assert_eq!(alerts, std::slice::from_ref(&status), "the refusal is on the page as an alert");
    assert!(marked.len() == 1 && marked[0].starts_with("General"), "{marked:?}");
    assert_eq!(focused.as_deref(), Some("Name"));
    let names: Vec<_> =
        app.borrow().0.as_ref().expect("desktop").manager.machines().iter().map(|m| m.config.name.clone()).collect();
    assert_eq!(names, ["Zed", "Fedora lab"], "nothing was saved");

    // A field of another category: that category is selected and its field takes the focus.
    replace(&mut fixture, "Name", "Zed");
    click(&mut fixture, "System");
    replace(&mut fixture, "Memory (MiB)", "abc");
    click(&mut fixture, "General");
    click(&mut fixture, "Save changes");
    let (alerts, marked, focused, status) = said(&fixture, &app);
    assert!(!status.is_empty() && alerts == std::slice::from_ref(&status), "{alerts:?} {status}");
    assert!(marked.len() == 1 && marked[0].starts_with("System"), "{marked:?}");
    assert_eq!(focused.as_deref(), Some("Memory (MiB)"));
    assert!(find(&fixture, "Memory (MiB)", false).is_some(), "System is shown");

    // A refusal about no field: the machine went away under the open page.
    replace(&mut fixture, "Memory (MiB)", "2048");
    let mut other = Manager::open(Some(library)).expect("library");
    let zed = other.machines()[0].id;
    other.remove(zed).expect("removed elsewhere");
    click(&mut fixture, "Save changes");
    let (alerts, marked, _, status) = said(&fixture, &app);
    assert!(!status.is_empty() && alerts == std::slice::from_ref(&status), "{alerts:?} {status}");
    assert!(marked.is_empty(), "{marked:?}");
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// Arm64 has no BIOS, so the New machine form turns that choice off and says why, and turns it back on for x86-64.
#[test]
fn the_bios_choice_is_off_with_a_reason_while_the_architecture_is_arm64() {
    use boxcraft_engine::{Architecture, Definition};
    let folder = std::env::temp_dir().join(format!("boxcraft-arm-bios-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let app = Rc::new(RefCell::new(Late(None, folder.join("library.json"), None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 900.));
    fixture.settle();
    let mut form = |architecture| {
        let config = Definition { architecture, ..Default::default() };
        app.borrow_mut().0.as_mut().expect("desktop").editor = Some(crate::editor::Editor::new(None, config));
        fixture.settle();
        let tree = fixture.tree();
        let bios = tree.keys().into_iter().find(|key| tree.name_of(*key) == Some("BIOS")).expect("BIOS choice");
        let off = tree.is_disabled_key(bios);
        fixture.frame(vec![egui::Event::PointerMoved(fixture.target(bios).expect("BIOS on screen").center())]);
        fixture.advance(1.5);
        fixture.idle(3);
        let tree = fixture.tree();
        let why =
            tree.keys().into_iter().filter_map(|key| tree.name_of(key)).any(|name| name.contains("UEFI firmware"));
        (off, why)
    };
    assert_eq!(form(Architecture::Aarch64), (true, true));
    assert_eq!(form(Architecture::X86_64), (false, false));
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// Settings of a running machine opens with what the engine lets a running guest change editable, and the rest
/// off under one sentence that says why.
#[test]
fn a_running_machines_settings_keep_only_notes_and_list_labels_editable() {
    use boxcraft_engine::Definition;
    let folder = std::env::temp_dir().join(format!("boxcraft-running-settings-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let config = Definition { name: "Lab".into(), ..Default::default() };
    let id = Manager::open(Some(library.clone())).expect("library").create(config.clone()).expect("machine");
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 900.));
    fixture.settle();
    let mut page = |running| {
        let mut editor = crate::editor::Editor::new(Some(id), config.clone());
        editor.running = running;
        {
            let mut app = app.borrow_mut();
            let desktop = app.0.as_mut().expect("desktop");
            if running {
                desktop.background.insert(id);
                desktop.next_probe = Some(std::time::Instant::now() + std::time::Duration::from_secs(3600));
            } else {
                desktop.background.remove(&id);
            }
            desktop.editor = Some(editor);
        }
        fixture.settle();
        let tree = fixture.tree();
        let off = |label: &str| {
            let key = tree.keys().into_iter().find(|key| tree.name_of(*key) == Some(label)).expect(label);
            tree.is_disabled_key(key)
        };
        let why = fixture.texts().iter().any(|run| run.text.contains("power off the machine first"));
        (off("Name"), off("Notes"), why)
    };
    assert_eq!(page(false), (false, false, false));
    assert_eq!(page(true), (true, false, true), "the name waits for a power-off, the notes do not");
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// Every action of a machine's page is in the row under its name: Shared folders follows Settings,
/// Remove ends the row, nothing is left under the sections, and a narrow window wraps the row.
#[test]
fn a_machines_actions_are_one_row_under_its_name_and_wrap_in_a_narrow_window() {
    let folder = std::env::temp_dir().join(format!("boxcraft-actions-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let mut manager = Manager::open(Some(library.clone())).expect("library");
    manager.create(boxcraft_engine::Definition { name: "Actions".into(), ..Default::default() }).expect("machine");
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    for width in [1000., 640.] {
        fixture.window(egui::vec2(width, 700.));
        fixture.settle();
        let tree = fixture.tree();
        let bounds = |role: &str, name: &str| -> Vec<egui::Rect> {
            let named = tree.keys().into_iter().filter(|key| tree.name_of(*key) == Some(name));
            let of_role =
                named.filter(|key| tree.role_of(*key).is_some_and(|found| format!("{found:?}").contains(role)));
            of_role.filter_map(|key| Some(fixture.target(key)?.rect)).collect()
        };
        // The page is to the right of the machine list, and its first section is under the row.
        let general = bounds("Label", "General").pop().expect("General section");
        let rows = tree.keys().into_iter().filter(|key| format!("{:?}", tree.role_of(*key)).contains("TreeItem"));
        let list = rows.filter_map(|key| Some(fixture.target(key)?.rect)).next().expect("the machine's row");
        let mut page: Vec<(&str, egui::Rect)> = tree
            .keys()
            .into_iter()
            .filter(|key| tree.role_of(*key).is_some_and(|role| format!("{role:?}").contains("Button")))
            .filter_map(|key| Some((tree.name_of(key)?, fixture.target(key)?.rect)))
            .filter(|(_, rect)| rect.left() > list.right())
            .collect();
        // A section may carry its own button, as Shared folders does. No machine action is down there.
        let in_section = |name: &str| ["Add a folder…", "Change shared folders…"].contains(&name);
        let under: Vec<_> = page
            .iter()
            .filter(|(name, rect)| rect.top() > general.top() && !in_section(name))
            .map(|(name, _)| *name)
            .collect();
        assert!(under.is_empty(), "{width}: buttons under the sections: {under:?}");
        if crate::SHARES_HOST {
            // Shared folders is a section of its own with its button in it, not an action of the row.
            let section = bounds("Label", "Shared folders").pop().expect("Shared folders section");
            let add = bounds("Button", "Add a folder…").pop().expect("the section's button");
            assert!(section.top() > general.top() && add.top() > section.bottom(), "{width}: {section:?} {add:?}");
        }
        // The row itself: under the toolbar's buttons, which share one line.
        let toolbar = bounds("Button", "New").pop().expect("toolbar");
        page.retain(|(_, rect)| rect.top() > toolbar.bottom());
        page.sort_by(|a, b| (a.1.top(), a.1.left()).partial_cmp(&(b.1.top(), b.1.left())).expect("finite"));
        page.retain(|(name, _)| !in_section(name));
        let names: Vec<_> = page.iter().map(|(name, _)| *name).collect();
        assert!(names.contains(&"Settings") && !names.contains(&"Shared folders…"), "{width}: {names:?}");
        assert_eq!(names.last(), Some(&"Remove…"), "{width}: {names:?}");
        let window = fixture.ctx().content_rect();
        for (name, rect) in &page {
            assert!(window.contains_rect(*rect), "{width}: {name} is cut off at {rect:?}");
        }
        if width < 1000. {
            assert!(page.last().expect("row").1.top() > page[0].1.bottom(), "{width}: the row did not wrap");
        }
    }
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// Removing a running guest names the folder that stays, as the question for a powered-off one does, and offers
/// to power off and remove only the definition.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn removing_a_running_machine_names_the_folder_that_stays() {
    use std::os::unix::fs::DirBuilderExt as _;
    let folder = std::env::temp_dir().join(format!("boxcraft-remove-running-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let (id, disk) = (boxcraft_engine::MachineId::new_v4(), boxcraft_engine::MachineId::new_v4());
    let profile = r#""gib": 8, "architecture": "x86_64", "firmware": "bios""#;
    std::fs::write(
        &library,
        format!(
            r#"{{"version": 2, "library": {{"machines": [{{"id": "{id}", "config": {{"name": "Busy", "guest": "Other", "cpus": 1, "memory_mib": 512, "disk_gib": 8, "network": "disconnected", "architecture": "x86_64", "firmware": "bios"}}, "disk": {{"id": "{disk}", {profile}}}}}]}}}}"#
        ),
    )
    .expect("library");
    let dir = folder.join("library.json.machines").join(id.to_string());
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).expect("machine folder");
    std::fs::write(dir.join("disk.qcow2"), [0; 4096]).expect("disk");
    // The identity file says which engine runs the disk. Nothing reads it here.
    std::fs::write(dir.join("spec.json"), b"{}").expect("identity");
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    {
        let mut app = app.borrow_mut();
        let desktop = app.0.as_mut().expect("desktop");
        assert_eq!(desktop.selection, Some(id));
        // As the probe finds a guest that runs outside this window, and no probe comes before the question is read.
        desktop.background.insert(id);
        desktop.next_probe = Some(std::time::Instant::now() + std::time::Duration::from_secs(3600));
        desktop.confirm_remove = true;
    }
    fixture.settle();
    let tree = fixture.tree();
    let names: Vec<_> = tree.keys().into_iter().filter_map(|key| tree.name_of(key)).collect();
    assert!(names.iter().any(|name| name.contains("Power off")), "not the running question: {names:?}");
    let shown = std::path::absolute(&dir).expect("absolute").display().to_string();
    assert!(names.iter().any(|name| name.contains(&shown)), "{shown} is not named: {names:?}");
    assert!(names.contains(&"Power off and keep its files"), "{names:?}");
    assert!(names.contains(&"Power off and delete its files…"), "{names:?}");
    // Nothing is powered off or removed until a choice is made.
    assert!(app.borrow().0.as_ref().expect("desktop").remove_when_off.is_none());
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// Removing an Apple Virtualization disk machine offers to delete its files, says how much that frees and that it
/// cannot be undone, starts on the button that changes nothing, and deletes the folder only on the second button.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn removing_an_apple_disk_machine_offers_to_delete_its_files_and_frees_the_space() {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let folder = tempfile::tempdir().expect("scratch folder");
    let library = folder.path().join("library.json");
    let (id, disk) = (boxcraft_engine::MachineId::new_v4(), boxcraft_engine::MachineId::new_v4());
    let profile = r#""gib": 1, "architecture": "aarch64", "firmware": "uefi""#;
    std::fs::write(
        &library,
        format!(
            r#"{{"version": 2, "library": {{"machines": [{{"id": "{id}", "config": {{"name": "macOS 27", "guest": "macOS", "cpus": 2, "memory_mib": 4096, "disk_gib": 1, "network": "disconnected", "architecture": "aarch64", "firmware": "uefi"}}, "disk": {{"id": "{disk}", {profile}}}}}]}}}}"#
        ),
    )
    .expect("library");
    let dir = folder.path().join("library.json.machines").join(id.to_string());
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).expect("machine folder");
    let private = |name: &str, bytes: &[u8]| {
        let mut file =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(name)).expect(name);
        std::io::Write::write_all(&mut file, bytes).expect(name);
        file
    };
    private(
        "apple-disk.json",
        format!(r#"{{"version":1,"machine":"{id}","disk":{{"id":"{disk}",{profile}}}}}"#).as_bytes(),
    );
    private("disk.raw", &[9; 1 << 20]).set_len(1 << 30).expect("sparse image");
    private("apple-efi", &[1; 4096]);
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    let click = |fixture: &mut craft_ui::testing::Fixture, label: &str| {
        let target = find(fixture, label, false).unwrap_or_else(|| panic!("{label} on the page"));
        fixture.click(&target);
        fixture.settle();
    };
    {
        // As the Remove… button and its key do.
        let mut app = app.borrow_mut();
        let desktop = app.0.as_mut().expect("desktop");
        desktop.confirm_remove = true;
        desktop.focus_question = true;
    }
    fixture.settle();
    let focused = |fixture: &craft_ui::testing::Fixture| {
        let tree = fixture.tree();
        tree.name_of(craft_ui::testing::access::focused_key(tree)).map(str::to_owned)
    };
    assert_eq!(focused(&fixture).as_deref(), Some("Cancel"), "the keyboard starts on what removes nothing");
    click(&mut fixture, "Delete its files…");
    let tree = fixture.tree();
    let names: Vec<_> = tree.keys().into_iter().filter_map(|key| tree.name_of(key)).collect();
    assert!(names.iter().any(|name| name.contains("cannot be undone") && name.contains("MiB")), "{names:?}");
    assert_eq!(focused(&fixture).as_deref(), Some("Back"));
    assert!(dir.join("disk.raw").is_file(), "nothing is deleted before the second button");
    click(&mut fixture, "Delete files");
    assert!(!dir.exists(), "the folder is gone");
    let desktop = app.borrow();
    let desktop = desktop.0.as_ref().expect("desktop");
    assert!(desktop.manager.machines().is_empty());
    assert!(desktop.message.contains("freed"), "{}", desktop.message);
}

/// The machine list is one Tab stop whose arrow keys move the selection and the keyboard focus together, and
/// Cmd+N's page starts in its Name field and closes with Escape.
#[test]
fn the_machine_list_is_one_tab_stop_with_arrow_keys_and_new_takes_the_focus() {
    use craft_keymap::{Chord, Key, Mods};
    use egui::{Key as K, Modifiers};
    let folder = std::env::temp_dir().join(format!("boxcraft-list-keys-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let mut manager = Manager::open(Some(library.clone())).expect("library");
    for name in ["Ant", "Bee", "Cat", "Dog", "Eel"] {
        let definition = boxcraft_engine::Definition { name: name.into(), guest: "Other".into(), ..Default::default() };
        manager.create(definition).expect("machine");
    }
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    // The names in list order, and the name of the node with the keyboard focus.
    let order: Vec<String> = {
        let app = app.borrow();
        let desktop = app.0.as_ref().expect("desktop");
        desktop.manager.listing(desktop.sort, &desktop.starts).iter().map(|m| m.config.name.clone()).collect()
    };
    let selected = |app: &Rc<RefCell<Late>>| {
        let app = app.borrow();
        let desktop = app.0.as_ref().expect("desktop");
        desktop.selection.and_then(|id| desktop.manager.get(id).ok()).map(|m| m.config.name.clone())
    };
    let focused = |fixture: &craft_ui::testing::Fixture| {
        let tree = fixture.tree();
        tree.name_of(craft_ui::testing::access::focused_key(tree)).unwrap_or_default().to_owned()
    };
    let row = |name: &str| format!("{name}, Other   ·   Powered off");
    let first = fixture.by_label(&row(&order[0])).expect("first row");
    fixture.click(&first);
    fixture.settle();
    assert_eq!(selected(&app).as_deref(), Some(order[0].as_str()));
    assert_eq!(focused(&fixture), row(&order[0]), "a click puts the focus on the row");
    for (key, at) in [(K::ArrowDown, 1), (K::ArrowDown, 2), (K::ArrowUp, 1), (K::End, order.len() - 1), (K::Home, 0)] {
        fixture.key(key, Modifiers::NONE);
        fixture.settle();
        assert_eq!(selected(&app).as_deref(), Some(order[at].as_str()), "{key:?} selects the row");
        assert_eq!(focused(&fixture), row(&order[at]), "{key:?} moves the focus with the selection");
    }
    // Tab leaves the list from any row: no other row is a stop of its own.
    fixture.key(K::ArrowDown, Modifiers::NONE);
    fixture.key(K::Tab, Modifiers::NONE);
    fixture.settle();
    let after = focused(&fixture);
    assert!(!order.iter().any(|name| after == row(name)), "Tab went to another row: {after}");
    fixture.key(K::Tab, Modifiers::SHIFT);
    fixture.settle();
    assert_eq!(focused(&fixture), row(&order[1]), "Shift+Tab comes back to the selected row");
    // New starts in its first field, and Escape closes the page.
    fixture.chord(Chord::new(Mods::CMD, Key::N));
    fixture.settle();
    assert_eq!(focused(&fixture), "Name");
    fixture.key(K::Escape, Modifiers::NONE);
    fixture.settle();
    assert!(app.borrow().0.as_ref().expect("desktop").editor.is_none(), "Escape cancels New");
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}

/// A command key pressed while the search field has the keys is not a manager command: the field is being typed in.
#[test]
fn machine_keys_do_nothing_while_a_text_field_has_the_keys() {
    use craft_keymap::{Chord, Key, Mods};
    let folder = std::env::temp_dir().join(format!("boxcraft-typing-{}", std::process::id()));
    std::fs::create_dir_all(&folder).expect("scratch folder");
    let library = folder.join("library.json");
    let mut manager = Manager::open(Some(library.clone())).expect("library");
    manager.create(boxcraft_engine::Definition { name: "Keys".into(), ..Default::default() }).expect("machine");
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    // Whether Remove asked its question, and whether another page (New machine, Settings) took the manager's place.
    let state = |app: &Rc<RefCell<Late>>| {
        let app = app.borrow();
        let desktop = app.0.as_ref().expect("desktop");
        (desktop.confirm_remove, desktop.busy())
    };
    let search = fixture.by_label("Search machines").expect("search field");
    fixture.click(&search);
    fixture.settle();
    fixture.type_text("ke");
    fixture.settle();
    for key in [Key::R, Key::N, Key::S, Key::O, Key::L, Key::E] {
        fixture.chord(Chord::new(Mods::CMD, key));
        fixture.settle();
        assert_eq!(state(&app), (false, false), "{key:?} ran a command from the search field");
    }
    assert_eq!(app.borrow().0.as_ref().expect("desktop").filter, "ke");
    // Away from the field the same key asks its question again.
    fixture.key(egui::Key::Escape, egui::Modifiers::NONE);
    fixture.key(egui::Key::Tab, egui::Modifiers::NONE);
    fixture.settle();
    fixture.chord(Chord::new(Mods::CMD, Key::R));
    fixture.settle();
    assert_eq!(state(&app), (true, false));
    drop(fixture);
    let _ = std::fs::remove_dir_all(folder);
}
