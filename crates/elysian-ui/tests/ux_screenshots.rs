//! Full-screen 1280×800 headless UX verification screenshot harness.
//!
//! Run with:
//! `ELYSIAN_UX_SCREENSHOT_DIR=/path/to/out cargo test -p elysian-ui --test ux_screenshots -- --nocapture`

use std::fs;
use std::path::{Path, PathBuf};

use elysian_gpu::ColorScheme;
use elysian_ui::device_ext::DeviceSubTab;
use elysian_ui::prefs::{AppearanceTheme, PrefsMsg};
use elysian_ui::prepare_ext::{PrepareExtMsg, PrepareToolPanel};
use elysian_ui::preview_pane::PreviewMsg;
use elysian_ui::theme;
use elysian_ui::{write_png, App, CalibrationKind, CalibrationMsg, Message, ProcessTab, Workspace};

const UX_W: u32 = 1280;
const UX_H: u32 = 800;

fn out_dir() -> PathBuf {
    std::env::var_os("ELYSIAN_UX_SCREENSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("elysian-ui-ux-{}", std::process::id()))
        })
}

fn drive(app: &mut App, messages: impl IntoIterator<Item = Message>) {
    for msg in messages {
        let _ = app.update(msg);
    }
}

fn render_screen(dir: &Path, name: &str, app: &App) -> bool {
    let Some(rgba) = app.screenshot_rgba_sized(UX_W, UX_H) else {
        eprintln!("skipping {name}: no Vulkan/wgpu adapter");
        return false;
    };
    assert_eq!(rgba.len(), (UX_W * UX_H * 4) as usize, "{name} RGBA size");
    let first = &rgba[0..4];
    let varied = rgba.as_chunks::<4>().0.iter().any(|px| px != first);
    assert!(varied, "{name} rendered as a single solid color");
    let path = dir.join(format!("{name}.png"));
    write_png(&path, &rgba, UX_W, UX_H).expect("write ux screenshot png");
    eprintln!("UX_SCREENSHOT {} {}", name, path.display());
    true
}

fn seed_prepare_demo(app: &mut App) {
    app.seed_device_monitor();
    app.seed_h2c_profile_labels();
    drive(
        app,
        [
            Message::AddFilamentSlot,
            Message::FilamentSlotColour {
                slot: 0,
                colour: "#00AE42FF".into(),
            },
            Message::FilamentSlotColour {
                slot: 1,
                colour: "#2979FFFF".into(),
            },
            Message::Workspace(Workspace::Prepare),
            Message::ProcessTab(ProcessTab::Quality),
        ],
    );
}

#[test]
fn render_all_ux_screens_1280x800() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let dir = out_dir();
    fs::create_dir_all(&dir).expect("create screenshot output dir");

    // 1. Home (Bambu Studio left-rail + hero actions + Recent Projects grid with thumbnails)
    let recent_path = dir.join("_seed_cube.3mf");
    App::write_recent_preview_3mf(&recent_path).expect("write seed 3mf");
    let mut app = App::new_for_gui_test();
    app.seed_home_recents(recent_path.clone());
    drive(&mut app, [Message::Workspace(Workspace::Home)]);
    if !render_screen(&dir, "01_home", &app) {
        let _ = fs::remove_file(&recent_path);
        return;
    }

    // 2. Prepare — Left-docked compact sidebar (Printer + Bed Type + 2-col Filaments + Process visible!)
    let mut app = App::new_for_gui_test();
    seed_prepare_demo(&mut app);
    render_screen(&dir, "02_prepare_global", &app);

    // 2b. Prepare — Studio Light theme verification
    drive(
        &mut app,
        [Message::Prefs(PrefsMsg::Appearance(
            AppearanceTheme::StudioLight,
        ))],
    );
    render_screen(&dir, "02b_prepare_light", &app);
    drive(
        &mut app,
        [Message::Prefs(PrefsMsg::Appearance(
            AppearanceTheme::StudioDark,
        ))],
    );

    // 2c. Prepare — Edit Filament Modal open
    drive(
        &mut app,
        [Message::PrepareExt(PrepareExtMsg::OpenFilamentModal(0))],
    );
    render_screen(&dir, "02c_prepare_filament_modal", &app);
    drive(
        &mut app,
        [Message::PrepareExt(PrepareExtMsg::CloseFilamentModal)],
    );

    // 3. Prepare — Objects mode (per-object overrides + Cut 3D plane open)
    drive(
        &mut app,
        [
            Message::ProcessObjects(true),
            Message::PrepareExt(PrepareExtMsg::ToggleToolPanel(PrepareToolPanel::Cut)),
        ],
    );
    render_screen(&dir, "03_prepare_objects", &app);

    // 4. Preview — Left-docked sidebar, 3D volumetric tubes, 3D nozzle, G-code line viewer
    let mut app = App::new_for_gui_test();
    app.slice_cpu_blocking();
    drive(
        &mut app,
        [
            Message::Workspace(Workspace::Preview),
            Message::Preview(PreviewMsg::SetColorScheme(ColorScheme::LineType)),
            Message::Preview(PreviewMsg::SetVolumetricTubes(true)),
        ],
    );
    render_screen(&dir, "04_preview_toolpaths", &app);

    // 5. Preview — Speed continuous heatmap + gradient legend
    drive(
        &mut app,
        [Message::Preview(PreviewMsg::SetColorScheme(
            ColorScheme::Speed,
        ))],
    );
    render_screen(&dir, "05_preview_speed", &app);

    // 6. Send Print Job Modal (H2C Dual-Nozzle + AMS mapping + Transport policy)
    let mut app = App::new_for_gui_test();
    app.seed_print_modal_demo();
    render_screen(&dir, "06_print_modal", &app);

    // 7. Device — H2C Status (header printer switcher + real name + dual-nozzle + iconic AMS + HMS Wiki)
    let mut app = App::new_for_gui_test();
    app.seed_h2c_device_demo(DeviceSubTab::Status);
    render_screen(&dir, "07_device_h2c_status", &app);

    // 8. Device — Files (:6000 eMMC/USB browser, models & timelapses)
    app.seed_h2c_device_demo(DeviceSubTab::Files);
    render_screen(&dir, "08_device_files", &app);

    // 9. Device — Calibration & AI Options
    app.seed_h2c_device_demo(DeviceSubTab::Options);
    render_screen(&dir, "09_device_options", &app);

    // 10. Device — Firmware OTA & Cloud History
    app.seed_h2c_device_demo(DeviceSubTab::FirmwareHistory);
    render_screen(&dir, "10_device_ota_history", &app);

    // 11. Project tab (Metadata, BOM, Multi-plate cache overview)
    let mut app = App::new_for_gui_test();
    app.seed_project_demo();
    render_screen(&dir, "11_project", &app);

    // 12. Calibration tab (Flow Dynamics PA + On-device calibration actions)
    let mut app = App::new_for_gui_test();
    app.seed_calibration_demo();
    render_screen(&dir, "12_calibration", &app);

    // 12b. Calibration — Real Temp Tower geometry generated on bed in Prepare
    drive(
        &mut app,
        [
            Message::CalibrationTool(CalibrationMsg::SelectKind(CalibrationKind::TempTower)),
            Message::CalibrationTool(CalibrationMsg::GeneratePlate),
        ],
    );
    render_screen(&dir, "12b_calibration_temp_tower", &app);

    // 13. Filament Manager v2 (Local Spoolman + Cloud Filament v2)
    let mut app = App::new_for_gui_test();
    app.seed_h2c_device_demo(DeviceSubTab::Status);
    drive(&mut app, [Message::Workspace(Workspace::Filament)]);
    render_screen(&dir, "13_filament_manager", &app);

    // 14. Preferences modal
    let mut app = App::new_for_gui_test();
    app.seed_prefs_demo();
    render_screen(&dir, "14_preferences", &app);

    let _ = fs::remove_file(&recent_path);
}
