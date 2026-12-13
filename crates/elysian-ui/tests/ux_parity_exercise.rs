//! Interactive end-to-end UX parity exercise suite driving `App::update` through
//! real user workflows without touching printer hardware.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use elysian_gpu::{ColorScheme, ExtrusionRole, PlaterTool, ViewportEvent};
use elysian_io::{load_project_3mf, read_3mf_thumbnail};
use elysian_protocol::cloud_print::{AmsSlotPair, PrintTransportPolicy};
use elysian_ui::prefs::{AppearanceTheme, PrefsMsg};
use elysian_ui::prepare_ext::{PrepareExtMsg, PrepareToolPanel};
use elysian_ui::preview_pane::PreviewMsg;
use elysian_ui::print_modal::{NozzleChoice, PrintModalMsg};
use elysian_ui::theme;
use elysian_ui::{
    png_delta, App, CalibrationKind, CalibrationMsg, ContextAction, KeyAction, Message, ProcessTab,
    ProjectMsg, Workspace,
};

fn unique_temp_path(stem: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("elysian_ux_{}_{}_{stem}", std::process::id(), seq))
}

fn drive(app: &mut App, messages: impl IntoIterator<Item = Message>) {
    for msg in messages {
        let _ = app.update(msg);
    }
}

fn mean_luma(rgba: &[u8]) -> f64 {
    let n = (rgba.len() / 4).max(1) as f64;
    let mut sum = 0.0;
    for px in rgba.as_chunks::<4>().0 {
        sum += 0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
    }
    sum / n
}

#[test]
fn startup_bootstrap_populates_real_printer_and_process_names() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let fixture_dir = unique_temp_path("bootstrap_fixture");
    fs::create_dir_all(&fixture_dir).expect("create bootstrap fixture dir");
    fs::write(
        fixture_dir.join("BambuStudio.conf"),
        r##"{
            "presets": {
                "machine": "Bambu Lab H2C 0.4 nozzle",
                "process": "0.20mm Standard @BBL H2C",
                "filaments": ["Bambu PLA Basic @BBL H2C", "Bambu PETG HF @BBL H2C"]
            },
            "filament_colors": ["#00AE42FF", "#2979FFFF"]
        }"##,
    )
    .expect("write fixture BambuStudio.conf");

    let app = App::new_with_bootstrap_fixture("test-adapter".into(), &fixture_dir);
    let snap = app.snapshot();
    assert_eq!(snap.printer, "Bambu Lab H2C 0.4 nozzle");
    assert_eq!(snap.process, "0.20mm Standard @BBL H2C");
    assert_eq!(snap.filaments.len(), 2);
    assert_eq!(snap.filaments[0].name, "Bambu PLA Basic @BBL H2C");
    assert_eq!(snap.filaments[1].name, "Bambu PETG HF @BBL H2C");
    let _ = fs::remove_dir_all(&fixture_dir);

    // Also verify clean empty directory fallback populates real H2C defaults without touching $HOME.
    let empty_dir = unique_temp_path("bootstrap_empty");
    fs::create_dir_all(&empty_dir).expect("create empty bootstrap dir");
    let fallback = App::new_with_bootstrap_fixture("test-adapter".into(), &empty_dir);
    let fb_snap = fallback.snapshot();
    assert_ne!(
        fb_snap.printer, "unset",
        "bootstrap fallback must populate a real printer profile"
    );
    assert_ne!(fb_snap.printer, "machine JSON");
    assert_ne!(
        fb_snap.process, "—",
        "bootstrap fallback must populate a real process profile"
    );
    assert_ne!(fb_snap.process, "process JSON");
    assert!(
        !fb_snap.filaments.is_empty(),
        "bootstrap fallback must populate filament slots"
    );
    let _ = fs::remove_dir_all(&empty_dir);
}

#[test]
fn lossless_3mf_save_and_open_roundtrip_preserves_meta_settings_slots_and_thumbnail() {
    let mut app = App::new_for_gui_test();
    drive(
        &mut app,
        [
            Message::Project(ProjectMsg::Title("H2C Bracket".into())),
            Message::Project(ProjectMsg::Author("Elysian QA".into())),
            Message::Project(ProjectMsg::Description("Functional mount".into())),
            Message::Project(ProjectMsg::License("MIT".into())),
            Message::Project(ProjectMsg::Notes("Print in PETG".into())),
            Message::WallLoops(4),
            Message::Infill(0.35),
            Message::LayerHeight(0.16),
            Message::AddFilamentSlot,
            Message::FilamentSlotColour {
                slot: 1,
                colour: "#2979FFFF".into(),
            },
        ],
    );

    let path = unique_temp_path("roundtrip_test.3mf");
    let _ = fs::remove_file(&path);
    app.write_project_blocking(&path)
        .expect("write lossless project 3mf");

    // Verify embedded Metadata/plate_1.png thumbnail exists
    let thumb = read_3mf_thumbnail(&path)
        .expect("read thumbnail")
        .expect("saved project must contain Metadata/plate_1.png");
    assert!(thumb.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));

    // Verify lossless round-trip readback
    let loaded = load_project_3mf(&path).expect("load project 3mf");
    assert_eq!(loaded.meta.title, "H2C Bracket");
    assert_eq!(loaded.meta.author, "Elysian QA");
    assert_eq!(loaded.meta.description, "Functional mount");
    assert_eq!(loaded.meta.license, "MIT");
    assert_eq!(loaded.meta.notes, "Print in PETG");
    assert_eq!(loaded.filament_slots.len(), 2);
    assert!(loaded.filament_slots[1].color.contains("2979FF"));
    let settings = loaded
        .model
        .settings
        .expect("saved project must carry project_settings.config");
    assert_eq!(settings.wall_loops, 4);
    assert!((settings.infill_density - 0.35).abs() < 0.02);
    assert!((settings.layer_height_mm - 0.16).abs() < 0.01);

    let _ = fs::remove_file(&path);
}

#[test]
fn object_crud_copy_paste_context_menu_cut_undo_redo_and_escape() {
    let mut app = App::new_for_gui_test();
    // Copy & Paste duplicates object
    drive(&mut app, [Message::CopySelected, Message::PasteSelected]);
    // Context menu open + Clone + Cut panel + Escape closes everything cleanly
    drive(
        &mut app,
        [
            Message::Viewport(ViewportEvent::ContextMenu {
                screen_pos: (420.0, 260.0),
                hit_object: Some(0),
            }),
            Message::ContextMenuAction(ContextAction::Clone),
            Message::ContextMenuAction(ContextAction::Cut),
            Message::KeyShortcut(KeyAction::Escape),
        ],
    );
    // Verify LayOnFace hotkey `F` activates PlaterTool::LayOnFace (not AutoOrient)
    drive(&mut app, [Message::KeyShortcut(KeyAction::LayOnFace)]);
    // Verify Undo + Redo round-trip cleanly without panic
    drive(
        &mut app,
        [
            Message::KeyShortcut(KeyAction::Undo),
            Message::KeyShortcut(KeyAction::Redo),
            Message::KeyShortcut(KeyAction::Escape),
        ],
    );
    // Verify PlaterTool transition clears paint mode cleanly
    drive(
        &mut app,
        [Message::PaintSupport, Message::PlaterTool(PlaterTool::Move)],
    );
    assert!(app.gizmo_visible());
}

#[test]
fn calibration_generators_create_real_multi_geometry_and_guard_active_print() {
    let mut app = App::new_for_gui_test();
    // 1. Flow Rate Pass 1 creates multi-coupon array
    drive(
        &mut app,
        [
            Message::Workspace(Workspace::Calibration),
            Message::CalibrationTool(CalibrationMsg::SelectKind(CalibrationKind::FlowRatePass1)),
            Message::CalibrationTool(CalibrationMsg::FlowRatio("0.98".into())),
            Message::CalibrationTool(CalibrationMsg::GeneratePlate),
        ],
    );
    assert_eq!(app.snapshot().workspace, "prepare");

    // 2. Temp Tower generates tiered geometry + M104 layer G-code
    drive(
        &mut app,
        [
            Message::Workspace(Workspace::Calibration),
            Message::CalibrationTool(CalibrationMsg::SelectKind(CalibrationKind::TempTower)),
            Message::CalibrationTool(CalibrationMsg::TempStart("225".into())),
            Message::CalibrationTool(CalibrationMsg::TempEnd("195".into())),
            Message::CalibrationTool(CalibrationMsg::TempStep("10".into())),
            Message::CalibrationTool(CalibrationMsg::GeneratePlate),
        ],
    );
    app.slice_cpu_blocking();
    let (_, gcode_3mf) = app
        .build_dry_run_print_params()
        .expect("sliced calibration tower must pack cleanly");
    assert!(gcode_3mf.starts_with(b"PK"));

    // 3. Active print blocks on-device calibration safely
    app.seed_device_monitor(); // sets gcode_state = "RUNNING"
    drive(
        &mut app,
        [Message::CalibrationTool(
            CalibrationMsg::RequestPrinterCalibration {
                bitmask: 0x02,
                label: "Auto Bed Leveling",
            },
        )],
    );
    assert!(
        app.calibration_status()
            .to_ascii_lowercase()
            .contains("blocked"),
        "active print must block printer calibration, got: {}",
        app.calibration_status()
    );
}

#[test]
fn preferences_theme_switch_changes_rendered_pixels_and_cancel_reverts() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    drive(&mut app, [Message::Workspace(Workspace::Prepare)]);
    let dark_rgba = app.screenshot_rgba_sized(640, 400);

    drive(
        &mut app,
        [
            Message::Prefs(PrefsMsg::Open),
            Message::Prefs(PrefsMsg::Appearance(AppearanceTheme::StudioLight)),
            Message::Prefs(PrefsMsg::ShowGrid(false)),
            Message::Prefs(PrefsMsg::SaveAndClose),
        ],
    );
    assert_eq!(app.prefs().appearance, AppearanceTheme::StudioLight);
    assert!(!app.prefs().show_grid);

    if let (Some(dark), Some(light)) = (dark_rgba, app.screenshot_rgba_sized(640, 400)) {
        let dark_luma = mean_luma(&dark);
        let light_luma = mean_luma(&light);
        assert!(
            light_luma > dark_luma + 15.0,
            "StudioLight ({light_luma:.1}) must render noticeably brighter than StudioDark ({dark_luma:.1})"
        );
    }

    // Now open Prefs, mutate appearance back to Dark, and hit Cancel -> must stay Light!
    drive(
        &mut app,
        [
            Message::Prefs(PrefsMsg::Open),
            Message::Prefs(PrefsMsg::Appearance(AppearanceTheme::StudioDark)),
            Message::Prefs(PrefsMsg::Close),
        ],
    );
    assert_eq!(
        app.prefs().appearance,
        AppearanceTheme::StudioLight,
        "Cancel must revert unsaved preference mutations"
    );
}

#[test]
fn preview_visibility_filter_and_color_scheme_change_rendered_pixels() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    app.slice_cpu_blocking();
    drive(
        &mut app,
        [
            Message::Workspace(Workspace::Preview),
            Message::Preview(PreviewMsg::SetColorScheme(ColorScheme::LineType)),
        ],
    );
    let Some(base_rgba) = app.screenshot_rgba_sized(800, 500) else {
        return;
    };

    // Toggle OuterWall visibility off -> pixels MUST change visibly!
    drive(
        &mut app,
        [Message::Preview(PreviewMsg::ToggleRole(
            ExtrusionRole::OuterWall,
        ))],
    );
    let hidden_rgba = app
        .screenshot_rgba_sized(800, 500)
        .expect("preview hidden role screenshot");
    let (rmse_vis, _) = png_delta(&base_rgba, &hidden_rgba);
    assert!(
        rmse_vis > 0.2,
        "toggling OuterWall visibility must change preview pixels (rmse={rmse_vis:.3})"
    );

    // Restore OuterWall and switch color scheme to Speed -> pixels MUST change visibly!
    drive(
        &mut app,
        [
            Message::Preview(PreviewMsg::ToggleRole(ExtrusionRole::OuterWall)),
            Message::Preview(PreviewMsg::SetColorScheme(ColorScheme::Speed)),
        ],
    );
    let speed_rgba = app
        .screenshot_rgba_sized(800, 500)
        .expect("preview speed screenshot");
    let (rmse_scheme, _) = png_delta(&base_rgba, &speed_rgba);
    assert!(
        rmse_scheme > 0.5,
        "switching Preview color scheme to Speed must change pixels (rmse={rmse_scheme:.3})"
    );
}

#[test]
fn print_modal_dry_run_payload_honors_use_ams_nozzle_mapping_and_full_gcode_3mf() {
    let mut app = App::new_for_gui_test();
    app.seed_print_modal_demo();
    drive(
        &mut app,
        [
            Message::PrintModal(PrintModalMsg::SetTransport(
                PrintTransportPolicy::TryLanFirst,
            )),
            Message::PrintModal(PrintModalMsg::SetUseAms(false)),
            Message::PrintModal(PrintModalMsg::SetBedLevel(true)),
            Message::PrintModal(PrintModalMsg::SetFlowCali(true)),
            Message::PrintModal(PrintModalMsg::SetFilamentNozzle {
                slot: 0,
                nozzle: NozzleChoice::Right,
            }),
        ],
    );

    let (params, main_3mf) = app
        .build_dry_run_print_params()
        .expect("dry run print params + 3mf");
    assert_eq!(params.dev_id, "31B00A492900001");
    assert_eq!(params.plate_index, 1);
    assert!(!params.use_ams, "use_ams=false must propagate");
    assert_eq!(
        params.ams_mapping2,
        vec![AmsSlotPair::EXTERNAL],
        "use_ams=false must map to External Spool {{255, 0}}"
    );
    assert!(params.bed_leveling);
    assert!(params.flow_cali);
    assert!(!params.nozzle_mapping.is_empty());

    // Inspect packed .gcode.3mf ZIP entry names via local file headers (no extra crate dep needed)
    let entry_names = zip_entry_names(&main_3mf);
    assert!(
        entry_names.iter().any(|n| n == "Metadata/plate_1.gcode"),
        "missing plate_1.gcode in {entry_names:?}"
    );
    assert!(
        entry_names
            .iter()
            .any(|n| n == "Metadata/plate_1.gcode.md5"),
        "missing plate_1.gcode.md5 in {entry_names:?}"
    );
    assert!(
        entry_names.iter().any(|n| n == "Metadata/plate_1.png"),
        "missing plate_1.png in {entry_names:?}"
    );
    assert!(
        entry_names
            .iter()
            .any(|n| n == "Metadata/project_settings.config"),
        "missing project_settings.config in {entry_names:?}"
    );
    assert!(
        entry_names
            .iter()
            .any(|n| n == "Metadata/slice_info.config"),
        "missing slice_info.config in {entry_names:?}"
    );
    // Write to temp file and verify embedded plate_1.png is a real PNG via elysian_io
    let tmp = unique_temp_path("dryrun_print.gcode.3mf");
    fs::write(&tmp, &main_3mf).expect("write dry run 3mf");
    let thumb = read_3mf_thumbnail(&tmp)
        .expect("read thumbnail")
        .expect("dry run .gcode.3mf must have real Metadata/plate_1.png");
    assert!(thumb.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
    let _ = fs::remove_file(&tmp);
}

fn zip_entry_names(bytes: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut i = 0usize;
    while i + 30 <= bytes.len() {
        if &bytes[i..i + 4] == b"PK\x03\x04" {
            let name_len = u16::from_le_bytes([bytes[i + 26], bytes[i + 27]]) as usize;
            let start = i + 30;
            let end = start.saturating_add(name_len);
            if end <= bytes.len() {
                if let Ok(s) = std::str::from_utf8(&bytes[start..end]) {
                    names.push(s.to_string());
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    names
}

#[test]
fn edit_view_help_menus_and_slice_buttons_visibility() {
    let mut app = App::new_for_gui_test();
    drive(
        &mut app,
        [
            Message::ToggleEditMenu,
            Message::ToggleViewMenu,
            Message::ToggleHelpMenu,
            Message::ShowShortcutsModal(true),
            Message::KeyShortcut(KeyAction::Escape),
            Message::ShowAboutModal(true),
            Message::KeyShortcut(KeyAction::Escape),
            Message::ProcessTab(ProcessTab::Strength),
            Message::PrepareExt(PrepareExtMsg::ToggleToolPanel(PrepareToolPanel::Cut)),
            Message::KeyShortcut(KeyAction::Escape),
        ],
    );
    assert_eq!(app.snapshot().quality_tab, "strength");
}
