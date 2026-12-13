//! Comprehensive deterministic headless `App::update` E2E test suite covering
//! all 7 interactive Device / Files / Camera / Print Modal / Multi-Plate / Filament v2 domains.
//!
//! Zero host `$HOME` mutations, zero printer hardware traffic, zero network calls.

use std::sync::Arc;

use elysian_device::{AmsState, AmsTray, Frame, MachineState};
use elysian_model::PrimitiveKind;
use elysian_protocol::cloud_print::{AmsSlotPair, PrintTransportPolicy};
use elysian_protocol::tunnel6000::FileEntry;
use elysian_protocol::{
    read_3mf_entry, CameraFrameStats, CameraTransport, CloudDevice, FilamentSpool, SessionSnapshot,
    TransportMode,
};
use elysian_ui::device_ext::{
    CameraTransportPref, DeviceExtMsg, DeviceSubTab, SkipObjectsLoadedPayload, SoftMatchItem,
    TransportBadge,
};
use elysian_ui::files_pane::{FileCategory, FileTransport, FilesPaneMsg};
use elysian_ui::prefs::AppearanceTheme;
use elysian_ui::prepare_ext::PrepareExtMsg;
use elysian_ui::print_modal::{NozzleChoice, NozzleOffsetCali, PaCaliMode, PrintModalMsg};
use elysian_ui::{theme, App, ExportPlatesScope, Message, Workspace};

fn drive(app: &mut App, messages: impl IntoIterator<Item = Message>) {
    for msg in messages {
        let _ = app.update(msg);
    }
}

/// 1. Device subtabs (`Status` / `Files` / `Options` / `FirmwareHistory`)
///    + live telemetry transitions & `apply_device` printer-switch state cleanup.
#[test]
fn device_subtabs_live_telemetry_and_printer_switch_cleanup() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();

    // Seed two cloud printers and select the first one.
    let dev_h2c = CloudDevice {
        dev_id: "31B00A492900001".into(),
        name: "H2C Workshop".into(),
        online: true,
        dev_name: "Bambu Lab H2C".into(),
        access_code: "code1111".into(),
        dev_ver: "01.03.00.00".into(),
    };
    let dev_p1s = CloudDevice {
        dev_id: "01P00A000000002".into(),
        name: "P1S Shelf".into(),
        online: true,
        dev_name: "Bambu Lab P1S".into(),
        access_code: "code2222".into(),
        dev_ver: "01.07.00.00".into(),
    };
    let label_h2c = dev_h2c.label();
    let label_p1s = dev_p1s.label();
    app.seed_cloud_devices_for_test(vec![dev_h2c, dev_p1s]);

    drive(
        &mut app,
        [
            Message::Workspace(Workspace::Device),
            Message::PickDevice(label_h2c),
        ],
    );
    assert_eq!(app.serial(), "31B00A492900001");

    // Cycle all 4 Device subtabs and confirm state + view construction never panic.
    for tab in [
        DeviceSubTab::Status,
        DeviceSubTab::Files,
        DeviceSubTab::Options,
        DeviceSubTab::FirmwareHistory,
        DeviceSubTab::Status,
    ] {
        drive(
            &mut app,
            [Message::DeviceExt(DeviceExtMsg::SelectSubTab(tab))],
        );
        assert_eq!(app.device_ext().subtab, tab);
        let _view = app.view();
    }

    // Feed a live SessionSnapshot with H2C dual-nozzle telemetry + AMS trays.
    let mut machine = MachineState {
        serial: "31B00A492900001".into(),
        gcode_state: "RUNNING".into(),
        mc_percent: 42,
        nozzle_temp_c: 220.5,
        nozzle_target_c: 220.0,
        bed_temp_c: 65.0,
        bed_target_c: 65.0,
        chamber_temp_c: 38.0,
        chamber_target_c: 40.0,
        fun: 1u64 << 60, // Vortex nozzle rack supported
        cfg: 1u64 << 42, // mem:/26 liveview preview supported
        ..MachineState::default()
    };
    machine.nozzle_rack.supported = true;
    let mut ams = AmsState::default();
    ams.trays.push(AmsTray {
        ams_id: 0,
        id: 0,
        filament_type: "PLA".into(),
        color: "00AE42FF".into(),
        ..AmsTray::default()
    });
    let snap = SessionSnapshot {
        serial: "31B00A492900001".into(),
        machine,
        ams,
        transport: TransportMode::LanPreferred,
        lan_connected: true,
        cloud_connected: true,
        lan_ip: Some("192.168.1.165".into()),
        app_cert_installed_lan: true,
        app_cert_installed_cloud: true,
    };
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::SessionSnapshot(Box::new(
            snap,
        )))],
    );
    assert_eq!(app.machine().gcode_state, "RUNNING");
    assert_eq!(app.machine().mc_percent, 42);
    assert!(app.device_ext().lan_connected);
    assert_eq!(app.device_ext().transport_badge, TransportBadge::LanPinned);

    // Populate Files pane and Skip-Objects on printer 1 so we verify switch cleanup.
    drive(
        &mut app,
        [
            Message::DeviceExt(DeviceExtMsg::Files(FilesPaneMsg::FilesLoaded(Ok((
                FileCategory::Models,
                "all".into(),
                vec![FileEntry {
                    name: "h2c_bracket.gcode.3mf".into(),
                    path: "/udisk/h2c_bracket.gcode.3mf".into(),
                    size: 123_456,
                    time: 1_700_000_000,
                    date: "2026-12-01".into(),
                    storage: "udisk".into(),
                }],
                FileTransport::LanTunnel6000,
            ))))),
            Message::DeviceExt(DeviceExtMsg::SkipObjectsLoaded(Ok(
                SkipObjectsLoadedPayload {
                    plate_idx: 1,
                    label_object_enabled: true,
                    objects: vec![(1, "Part A".into()), (2, "Part B".into())],
                    pick_width: 0,
                    pick_height: 0,
                    pick_rgba: None,
                    source_note: "test".into(),
                },
            ))),
        ],
    );
    assert_eq!(app.device_ext().files.models.len(), 1);
    assert_eq!(app.device_ext().skip_objects.len(), 2);

    // Switch to printer 2 -> `apply_device` MUST scrub stale host, telemetry, files, skip-objects!
    drive(&mut app, [Message::PickDevice(label_p1s)]);
    assert_eq!(app.serial(), "01P00A000000002");
    assert!(app.host().is_empty(), "stale LAN host must clear on switch");
    assert!(
        app.machine().gcode_state.is_empty(),
        "stale telemetry gcode_state must clear on switch"
    );
    assert_eq!(app.machine().mc_percent, 0);
    assert!(!app.camera_live(), "camera must stop on printer switch");
    assert!(
        app.device_ext().files.models.is_empty(),
        "stale files list must clear on printer switch"
    );
    assert!(
        app.device_ext().skip_objects.is_empty(),
        "stale skip-objects must clear on printer switch"
    );
}

/// 2. Skip-Objects interactive canvas toggle, 64-object cap, and all-skipped abort guard.
#[test]
fn skip_objects_canvas_toggle_64_cap_and_all_skipped_abort_guard() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    drive(&mut app, [Message::Workspace(Workspace::Device)]);

    // Build a 30x10 pick_1.png RGBA canvas with 3 vertical bands encoding IDs 1, 2, 3
    // (`R | (G << 8) | (B << 16)` per BambuStudio SkipPartCanvas).
    let (w, h) = (30u32, 10u32);
    let mut pick_rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let id = if x < 10 {
                1u8
            } else if x < 20 {
                2u8
            } else {
                3u8
            };
            let idx = ((y * w + x) * 4) as usize;
            pick_rgba[idx..idx + 4].copy_from_slice(&[id, 0, 0, 255]);
        }
    }

    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::SkipObjectsLoaded(Ok(
            SkipObjectsLoadedPayload {
                plate_idx: 1,
                label_object_enabled: true,
                objects: vec![
                    (1, "Cube A".into()),
                    (2, "Cube B".into()),
                    (3, "Cube C".into()),
                ],
                pick_width: w,
                pick_height: h,
                pick_rgba: Some(Arc::new(pick_rgba)),
                source_note: "mem:/16 pick_1.png".into(),
            },
        )))],
    );
    assert_eq!(app.device_ext().skip_objects.len(), 3);
    assert!(app.device_ext().selected_skip_ids.is_empty());

    // Click band 1 (u = 0.15, v = 0.5) -> selects object #1; clicking again deselects it.
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::SkipCanvasClick(0.15, 0.5))],
    );
    assert!(app.device_ext().selected_skip_ids.contains(&1));
    assert!(!app.device_ext().skip_would_abort_print());

    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::SkipCanvasClick(0.15, 0.5))],
    );
    assert!(!app.device_ext().selected_skip_ids.contains(&1));

    // Select all 3 objects -> `skip_would_abort_print()` must trigger the all-skipped abort guard!
    drive(
        &mut app,
        [
            Message::DeviceExt(DeviceExtMsg::SkipCanvasClick(0.15, 0.5)), // #1
            Message::DeviceExt(DeviceExtMsg::SkipCanvasClick(0.50, 0.5)), // #2
            Message::DeviceExt(DeviceExtMsg::ToggleSkipObject(3)),        // #3
        ],
    );
    assert_eq!(app.device_ext().selected_skip_ids.len(), 3);
    assert!(
        app.device_ext().skip_would_abort_print(),
        "skipping every active object must flag all-skipped abort guard"
    );

    // Open confirmation dialog and cancel cleanly.
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::RequestSkipObjects)],
    );
    assert!(app.device_ext().confirm_skip_open);
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::CancelSkipObjects)],
    );
    assert!(!app.device_ext().confirm_skip_open);

    // 64-object firmware cap: 65 objects MUST block RequestSkipObjects!
    let too_many: Vec<(u32, String)> = (1..=65).map(|i| (i, format!("Obj {i}"))).collect();
    drive(
        &mut app,
        [
            Message::DeviceExt(DeviceExtMsg::SkipObjectsLoaded(Ok(
                SkipObjectsLoadedPayload {
                    plate_idx: 1,
                    label_object_enabled: true,
                    objects: too_many,
                    pick_width: 0,
                    pick_height: 0,
                    pick_rgba: None,
                    source_note: "65-object plate".into(),
                },
            ))),
            Message::DeviceExt(DeviceExtMsg::ToggleSkipObject(1)),
            Message::DeviceExt(DeviceExtMsg::RequestSkipObjects),
        ],
    );
    assert!(
        !app.device_ext().confirm_skip_open,
        "plates with >64 objects must NOT open skip confirmation"
    );
    assert!(
        app.device_ext().last_feedback.contains("64"),
        "expected 64-object limit feedback, got: {}",
        app.device_ext().last_feedback
    );

    // `label_object_enabled = false` must also block RequestSkipObjects.
    drive(
        &mut app,
        [
            Message::DeviceExt(DeviceExtMsg::SkipObjectsLoaded(Ok(
                SkipObjectsLoadedPayload {
                    plate_idx: 1,
                    label_object_enabled: false,
                    objects: vec![(1, "Solo".into()), (2, "Pair".into())],
                    pick_width: 0,
                    pick_height: 0,
                    pick_rgba: None,
                    source_note: "no label".into(),
                },
            ))),
            Message::DeviceExt(DeviceExtMsg::ToggleSkipObject(1)),
            Message::DeviceExt(DeviceExtMsg::RequestSkipObjects),
        ],
    );
    assert!(!app.device_ext().confirm_skip_open);
    assert!(app
        .device_ext()
        .last_feedback
        .contains("label_object_enabled"));
}

/// 3. Vortex hotend rack swap/lock confirmation modal flow.
#[test]
fn vortex_hotend_rack_swap_and_lock_confirmation_modal_flow() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    app.seed_h2c_device_demo(DeviceSubTab::Status);
    assert!(!app.rack_pending_active());

    // Step 1: Move rack (swap/unlock) opens safety confirmation modal; Cancel dismisses it.
    drive(&mut app, [Message::RackMove(1)]);
    assert!(
        app.rack_pending_active(),
        "RackMove must open confirmation modal before actuating hardware"
    );
    drop(app.view());
    drive(&mut app, [Message::RackWarnCancel]);
    assert!(
        !app.rack_pending_active(),
        "RackWarnCancel must dismiss pending rack action"
    );

    // Step 2: RackReadAll requires confirmation; Confirm consumes pending state.
    drive(&mut app, [Message::RackReadAll]);
    assert!(app.rack_pending_active());
    drive(&mut app, [Message::RackWarnConfirm]);
    assert!(
        !app.rack_pending_active(),
        "RackWarnConfirm must clear pending modal state"
    );

    // Step 3: Lock rack (`RackMove(2)`) + Confirm, and `RackConfirmAll` complete cleanly.
    drive(
        &mut app,
        [
            Message::RackMove(2),
            Message::RackWarnConfirm,
            Message::RackConfirmAll,
        ],
    );
    assert!(!app.rack_pending_active());
}

/// 4. `:6000` Files pane browsing, `udisk` vs `emmc` filtering, print/delete guards,
///    and `mem:/26` `cfg` bit 42 + liveview-playing guard.
#[test]
fn files_pane_browsing_storage_filtering_guards_and_mem26_bit42() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    drive(
        &mut app,
        [
            Message::Workspace(Workspace::Device),
            Message::DeviceExt(DeviceExtMsg::SelectSubTab(DeviceSubTab::Files)),
        ],
    );

    let entries = vec![
        FileEntry {
            name: "benchy_usb.gcode.3mf".into(),
            path: "/udisk/benchy_usb.gcode.3mf".into(),
            size: 420_000,
            time: 1_700_000_100,
            date: "2026-12-01".into(),
            storage: "udisk".into(),
        },
        FileEntry {
            name: "calibration_emmc.gcode.3mf".into(),
            path: "/emmc/calibration_emmc.gcode.3mf".into(),
            size: 180_000,
            time: 1_700_000_200,
            date: "2026-12-02".into(),
            storage: "emmc".into(),
        },
        FileEntry {
            name: "bracket_usb.gcode.3mf".into(),
            path: "/udisk/bracket_usb.gcode.3mf".into(),
            size: 950_000,
            time: 1_700_000_300,
            date: "2026-12-03".into(),
            storage: "udisk".into(),
        },
    ];

    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::FilesLoaded(Ok((
                FileCategory::Models,
                "all".into(),
                entries,
                FileTransport::LanTunnel6000,
            ))),
        ))],
    );
    // Default storage filter starts on `emmc` (1 matching file); switching to `all` shows all 3.
    assert_eq!(app.device_ext().files.filtered_entries().len(), 1);
    assert_eq!(
        app.device_ext().files.available_storages(),
        vec!["all", "emmc", "udisk", "sdcard"]
    );
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::SelectStorage("all".into()),
        ))],
    );
    assert_eq!(app.device_ext().files.filtered_entries().len(), 3);

    // Filter `udisk` vs `emmc`
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::SelectStorage("udisk".into()),
        ))],
    );
    assert_eq!(app.device_ext().files.filtered_entries().len(), 2);
    assert!(app
        .device_ext()
        .files
        .filtered_entries()
        .iter()
        .all(|(_, e)| e.storage == "udisk"));

    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::SelectStorage("emmc".into()),
        ))],
    );
    assert_eq!(app.device_ext().files.filtered_entries().len(), 1);
    assert_eq!(
        app.device_ext().files.filtered_entries()[0].1.name,
        "calibration_emmc.gcode.3mf"
    );

    // Search filter within `all`
    drive(
        &mut app,
        [
            Message::DeviceExt(DeviceExtMsg::Files(FilesPaneMsg::SelectStorage(
                "all".into(),
            ))),
            Message::DeviceExt(DeviceExtMsg::Files(FilesPaneMsg::SearchChanged(
                "benchy".into(),
            ))),
        ],
    );
    assert_eq!(app.device_ext().files.filtered_entries().len(), 1);

    // Print & Delete confirmation guards
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::RequestPrint("/udisk/benchy_usb.gcode.3mf".into()),
        ))],
    );
    assert_eq!(
        app.device_ext().files.pending_print.as_deref(),
        Some("/udisk/benchy_usb.gcode.3mf")
    );
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::CancelPrint,
        ))],
    );
    assert!(app.device_ext().files.pending_print.is_none());

    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::RequestDelete("/udisk/benchy_usb.gcode.3mf".into()),
        ))],
    );
    assert_eq!(
        app.device_ext().files.pending_delete.as_deref(),
        Some("/udisk/benchy_usb.gcode.3mf")
    );
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::CancelDelete,
        ))],
    );
    assert!(app.device_ext().files.pending_delete.is_none());

    // `mem:/26` bed preview guards through App::update:
    // (a) Active liveview MUST block mem:/26 even when cfg bit 42 is set.
    app.set_live_files_context_for_test(
        "192.168.1.165",
        "12345678",
        "31B00A492900001",
        true,
        1u64 << 42,
    );
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::FetchBedPreview,
        ))],
    );
    assert!(!app.device_ext().files.busy);
    assert!(
        app.device_ext().files.status.contains("live camera"),
        "expected liveview guard on mem:/26, got: {}",
        app.device_ext().files.status
    );

    // (b) Liveview stopped, `cfg` non-zero but bit 42 CLEAR -> MUST block with bit 42 notice.
    app.set_live_files_context_for_test(
        "192.168.1.165",
        "12345678",
        "31B00A492900001",
        false,
        1u64,
    );
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::Files(
            FilesPaneMsg::FetchBedPreview,
        ))],
    );
    assert!(!app.device_ext().files.busy);
    assert!(
        app.device_ext().files.status.contains("bit 42"),
        "expected cfg bit 42 guard on mem:/26, got: {}",
        app.device_ext().files.status
    );
}

/// 5. Camera transport switcher (`Auto`/`LAN RTSPS`/`Cloud TUTK P2P`/`Cloud TUTK Relay`)
///    + Stop/Reconnect teardown.
#[test]
fn camera_transport_switcher_and_stop_reconnect_teardown() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    app.seed_h2c_device_demo(DeviceSubTab::Status);

    for pref in [
        CameraTransportPref::Auto,
        CameraTransportPref::RtspsLan,
        CameraTransportPref::CloudTutk,
        CameraTransportPref::CloudRelay,
    ] {
        drive(
            &mut app,
            [Message::DeviceExt(DeviceExtMsg::CameraTransport(pref))],
        );
        assert_eq!(app.device_ext().camera_pref, pref);
    }

    // Inject a synthetic live frame, then Stop -> full teardown.
    let frame = Frame {
        width: 16,
        height: 16,
        rgba: vec![0x44u8; 16 * 16 * 4],
    };
    let stats = CameraFrameStats {
        transport: Some(CameraTransport::TutkRelay),
        ..CameraFrameStats::default()
    };
    app.inject_live_camera_frame(frame, stats, 15.0, 1);
    assert_eq!(
        app.device_ext().camera_transport_label,
        "Cloud TUTK (Relay)"
    );

    drive(&mut app, [Message::CameraStop]);
    assert!(!app.camera_live(), "CameraStop must mark camera inactive");
    assert_eq!(app.device_ext().camera_transport_label, "Stopped");
    assert_eq!(app.status(), "camera stopped");

    // Reconnect resets metrics and runs play_camera cleanly without panicking.
    drive(&mut app, [Message::CameraReconnect]);
    assert!(!app.camera_note().is_empty() || !app.status().is_empty());
}

/// 6. Print Modal `AutoMapNozzles`, H2C `Right=0/Left=1/R1..R6=16..21`, `cfg` `0x1`/`0x4`,
///    `NozzleOffsetCali`, `PaCaliMode`, and 2-plate `.gcode.3mf` export ZIP verification!
#[test]
fn print_modal_h2c_nozzle_mapping_cfg_and_two_plate_gcode_3mf_export() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    app.seed_print_modal_demo();

    // Add a 2nd filament slot so we exercise 2-slot H2C nozzle mapping.
    drive(
        &mut app,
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
        ],
    );

    // Slice Plate 1 (single 20mm cube).
    drive(&mut app, [Message::Plate(0)]);
    app.slice_cpu_blocking();

    // Add Plate 2, switch to Plate 2, add two primitives so Plate 2 has a distinct ETA from Plate 1!
    drive(
        &mut app,
        [
            Message::PrepareExt(PrepareExtMsg::AddPlate),
            Message::Plate(1),
            Message::PrepareExt(PrepareExtMsg::AddPrimitive(PrimitiveKind::Cylinder)),
            Message::PrepareExt(PrepareExtMsg::AddPrimitive(PrimitiveKind::Sphere)),
        ],
    );
    app.slice_cpu_blocking();

    // Open Print Modal on Plate 2 and drive every H2C / cfg / calibration option through App::update.
    drive(
        &mut app,
        [
            Message::Send, // opens print modal
            Message::PrintModal(PrintModalMsg::SetTransport(
                PrintTransportPolicy::TryLanFirst,
            )),
            Message::PrintModal(PrintModalMsg::SetUseAms(true)),
            Message::PrintModal(PrintModalMsg::SetExtChangeAssist(true)), // cfg 0x1
            Message::PrintModal(PrintModalMsg::SetTimelapseUseInternal(true)), // cfg 0x4
            Message::PrintModal(PrintModalMsg::SetNozzleOffsetCali(NozzleOffsetCali::Off)),
            Message::PrintModal(PrintModalMsg::SetPaCaliMode(PaCaliMode::Manual)),
            Message::PrintModal(PrintModalMsg::AutoMapNozzlesResult(Ok(vec![0, 16]))), // Right=0, R1=16
        ],
    );
    assert_eq!(app.print_modal().rows[0].nozzle, NozzleChoice::Right);
    assert_eq!(app.print_modal().rows[1].nozzle, NozzleChoice::Rack(0));

    let (params, single_plate_zip) = app
        .build_dry_run_print_params()
        .expect("dry-run print params on Plate 2");
    assert_eq!(params.plate_index, 2);
    assert_eq!(params.nozzle_mapping, vec![0, 16]);
    assert!(params.ext_change_assist, "cfg 0x1 flag must propagate");
    assert!(params.timelapse_use_internal, "cfg 0x4 flag must propagate");
    assert_eq!(params.auto_offset_cali, 0);
    assert_eq!(params.extrude_cali_manual_mode, Some(1));

    // Also test Left=1 and Rack R6=21 (`16 + 5`) + Auto omitting `-1`.
    drive(
        &mut app,
        [
            Message::PrintModal(PrintModalMsg::SetFilamentNozzle {
                slot: 0,
                nozzle: NozzleChoice::Left,
            }),
            Message::PrintModal(PrintModalMsg::SetFilamentNozzle {
                slot: 1,
                nozzle: NozzleChoice::Rack(5),
            }),
        ],
    );
    let (params_lr, _) = app.build_dry_run_print_params().expect("L+R6 params");
    assert_eq!(params_lr.nozzle_mapping, vec![1, 21]);

    // Verify `build_dry_run_print_params` / `dispatch_confirmed_print` packs ONLY active target plate (Plate 2)!
    assert!(
        read_3mf_entry(&single_plate_zip, "Metadata/plate_2.gcode")
            .unwrap()
            .is_some(),
        "single-plate print job must contain active plate_2.gcode"
    );
    assert!(
        read_3mf_entry(&single_plate_zip, "Metadata/plate_1.gcode")
            .unwrap()
            .is_none(),
        "single-plate print job must NOT bundle unrelated cached plate_1.gcode"
    );

    // Verify explicit UI export scope toggles (`Export Current Plate` vs `Export All Sliced Plates`).
    drive(
        &mut app,
        [Message::PrintModal(PrintModalMsg::ExportAllPlates3mf)],
    );
    assert_eq!(app.export_scope(), ExportPlatesScope::AllSlicedPlates);
    drive(&mut app, [Message::ExportGcode3mf]);
    assert_eq!(app.export_scope(), ExportPlatesScope::CurrentPlate);
    drive(&mut app, [Message::ExportAllPlatesGcode3mf]);
    assert_eq!(app.export_scope(), ExportPlatesScope::AllSlicedPlates);

    // Pack full 2-plate `.gcode.3mf` and verify EVERY required ZIP entry & H2C XML field!
    let all_plates_zip = app
        .build_exported_3mf_bytes(ExportPlatesScope::AllSlicedPlates)
        .expect("pack 2-plate .gcode.3mf");

    for entry in [
        "Metadata/plate_1.gcode",
        "Metadata/plate_1.gcode.md5",
        "Metadata/plate_1.png",
        "Metadata/plate_1_small.png",
        "Metadata/plate_2.gcode",
        "Metadata/plate_2.gcode.md5",
        "Metadata/plate_2.png",
        "Metadata/plate_2_small.png",
        "Metadata/filament_sequence.json",
        "Metadata/slice_info.config",
        "Metadata/project_settings.config",
        "Metadata/model_settings.config",
    ] {
        let data = read_3mf_entry(&all_plates_zip, entry)
            .expect("valid zip")
            .unwrap_or_else(|| panic!("missing {entry} in 2-plate .gcode.3mf"));
        assert!(!data.is_empty(), "{entry} must not be empty");
        if entry.ends_with(".png") {
            assert!(
                data.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]),
                "{entry} must be a valid PNG"
            );
        }
    }

    let fil_seq_bytes = read_3mf_entry(&all_plates_zip, "Metadata/filament_sequence.json")
        .unwrap()
        .unwrap();
    let fil_seq: serde_json::Value = serde_json::from_slice(&fil_seq_bytes).unwrap();
    assert!(fil_seq.get("plate_1").is_some());
    assert!(fil_seq.get("plate_2").is_some());

    let slice_info = String::from_utf8(
        read_3mf_entry(&all_plates_zip, "Metadata/slice_info.config")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(
        slice_info.contains("key=\"extruder_type\" value=\"dual\""),
        "missing H2C extruder_type in slice_info.config:\n{slice_info}"
    );
    assert!(
        slice_info.contains("key=\"nozzle_volume_type\" value=\"Standard,Standard\""),
        "missing H2C nozzle_volume_type in slice_info.config"
    );
    assert!(
        slice_info.contains("key=\"filament_maps\""),
        "missing H2C filament_maps in slice_info.config"
    );
    assert!(
        slice_info.contains("<nozzle index=\"0\""),
        "missing <nozzle index=\"0\"> in slice_info.config"
    );
    assert!(
        slice_info.contains("<nozzle index=\"1\""),
        "missing <nozzle index=\"1\"> in slice_info.config"
    );
    assert!(
        slice_info.contains("<layer_filament_lists>"),
        "missing <layer_filament_lists> in slice_info.config"
    );

    // True per-plate ETA check: Plate 1 and Plate 2 must have independent non-zero predictions.
    let sliced = app
        .build_sliced_3mf_for_scope(ExportPlatesScope::AllSlicedPlates)
        .expect("2-plate Sliced3mfInput");
    assert_eq!(sliced.plates.len(), 2);
    assert!(sliced.plates[0].prediction_secs > 0);
    assert!(sliced.plates[1].prediction_secs > 0);
    assert_ne!(
        sliced.plates[0].prediction_secs, sliced.plates[1].prediction_secs,
        "Plate 1 ({}) and Plate 2 ({}) must keep independent per-plate ETAs instead of sharing active plate ETA",
        sliced.plates[0].prediction_secs, sliced.plates[1].prediction_secs
    );

    // Verify `use_ams=false` maps to External Spool {255, 0}
    drive(
        &mut app,
        [Message::PrintModal(PrintModalMsg::SetUseAms(false))],
    );
    let (ext_params, _) = app.build_dry_run_print_params().expect("external spool");
    assert_eq!(
        ext_params.ams_mapping2,
        vec![AmsSlotPair::EXTERNAL, AmsSlotPair::EXTERNAL]
    );
}

/// 7. Filament Manager v2 CRUD + Cloud sync + STUDIO-18340 identity freeze + Soft-Match arbitration UI!
#[test]
fn filament_manager_v2_crud_cloud_sync_studio_18340_freeze_and_soft_match() {
    let _theme = theme::lock_theme_for_test(AppearanceTheme::StudioDark);
    let mut app = App::new_for_gui_test();
    app.seed_h2c_device_demo(DeviceSubTab::Status);
    drive(&mut app, [Message::Workspace(Workspace::Filament)]);

    // 1. Local CRUD: create + save a new spool
    drive(
        &mut app,
        [
            Message::InventoryNew,
            Message::SpoolBrand("Bambu Lab".into()),
            Message::SpoolMaterial("PLA".into()),
            Message::SpoolSeries("PLA Basic".into()),
            Message::SpoolColor("#00AE42".into()),
            Message::SpoolFilamentId("GFA00".into()),
            Message::SpoolLocation("Shelf".into()),
            Message::SpoolNote("E2E test spool".into()),
            Message::InventorySave,
        ],
    );
    assert_eq!(app.inventory().spools.len(), 1);
    assert_eq!(app.inventory().spools[0].location, "Shelf");

    // 2. Weight consumption + scale measurement
    drive(
        &mut app,
        [Message::SpoolUseGrams("125".into()), Message::ApplySpoolUse],
    );
    assert!((app.inventory().spools[0].used_weight - 125.0).abs() < 1e-6);

    drive(
        &mut app,
        [
            Message::SpoolMeasureGross("800".into()),
            Message::ApplySpoolMeasure,
        ],
    );
    assert!((app.inventory().spools[0].used_weight - 200.0).abs() < 1e-6);

    // 3. Cloud sync: ingest a gradient spool (`colors` + `color_type = 0`) mounted in AMS A1
    let gradient_spool = FilamentSpool {
        spool_id: "CLOUD-GRAD-42".into(),
        filament_id: "GFB99".into(),
        brand: "Bambu Lab".into(),
        material_type: "PLA".into(),
        series: "PLA Silk Dual Color".into(),
        color_name: "Neon Blue-Green".into(),
        color_code: "#0066FF".into(),
        colors: vec!["#0066FF".into(), "#00AA88".into()],
        color_type: 0, // swagger gradient
        initial_weight: 1000.0,
        net_weight: 950.0,
        remain_percent: 95,
        in_printer: true,
        ams_id: 0,
        slot_id: 0,
        cloud_synced: true,
        ..FilamentSpool::default()
    };
    drive(
        &mut app,
        [Message::InventoryPulled(Ok(vec![gradient_spool.clone()]))],
    );
    assert_eq!(app.inventory().spools.len(), 2);
    let synced_idx = app
        .inventory()
        .spools
        .iter()
        .position(|s| s.cloud_id == "CLOUD-GRAD-42")
        .expect("cloud gradient spool inserted");
    assert_eq!(app.inventory().spools[synced_idx].location, "A1");
    let orig_fil_id = app.inventory().spools[synced_idx].filament_id.clone();
    let flat_before = app.inventory().flatten(&app.inventory().spools[synced_idx]);
    assert_eq!(flat_before.colors, vec!["#0066FF", "#00AA88"]);
    assert_eq!(flat_before.color_type, 0);

    // 4. STUDIO-18340 display-identity freeze on subsequent AMS weight sync:
    //    Weight updates to 650g while attempted overwrites of color_code/colors/color_type/filament_id stay frozen!
    let mut weight_sync = gradient_spool;
    weight_sync.net_weight = 650.0;
    weight_sync.remain_percent = 65;
    weight_sync.color_code = "#FF0000".into();
    weight_sync.colors = vec!["#FF0000".into()];
    weight_sync.color_type = 2;
    weight_sync.filament_id = "OVERWRITTEN".into();
    drive(&mut app, [Message::InventoryPulled(Ok(vec![weight_sync]))]);
    assert_eq!(
        app.inventory().spools[synced_idx].filament_id,
        orig_fil_id,
        "STUDIO-18340 must keep filament_id frozen on sync"
    );
    let flat_after = app.inventory().flatten(&app.inventory().spools[synced_idx]);
    assert!((flat_after.net_weight - 650.0).abs() < 1e-6);
    assert_eq!(flat_after.color_code, "#0066FF");
    assert_eq!(flat_after.colors, vec!["#0066FF", "#00AA88"]);
    assert_eq!(flat_after.color_type, 0);

    // 5. Soft-Match arbitration UI flow (load pending item, render view, bind/resolve it).
    let pending_match = SoftMatchItem {
        spool: FilamentSpool {
            spool_id: "9001".into(),
            brand: "Bambu Lab".into(),
            material_type: "PLA".into(),
            series: "PLA Matte".into(),
            color_code: "#FFFFFF".into(),
            ..FilamentSpool::default()
        },
        target_spool_id: 9002,
        label: "AMS A2 PLA Matte -> Existing #9002".into(),
    };
    drive(
        &mut app,
        [Message::DeviceExt(DeviceExtMsg::FilamentV2SoftMatchLoaded(
            Ok(vec![pending_match]),
        ))],
    );
    assert_eq!(app.device_ext().soft_matches.len(), 1);
    drop(app.view());

    drive(
        &mut app,
        [Message::DeviceExt(
            DeviceExtMsg::FilamentV2SoftMatchAction {
                action: "bind",
                spool_id: 9001,
                target_spool_id: 9002,
            },
        )],
    );
    assert!(
        app.device_ext().soft_matches.is_empty(),
        "resolving soft-match must clear pending arbitration item"
    );

    // 6. Local spool deletion
    drive(
        &mut app,
        [Message::InventorySelect(0), Message::InventoryDelete],
    );
    assert_eq!(app.inventory().spools.len(), 1);
}
