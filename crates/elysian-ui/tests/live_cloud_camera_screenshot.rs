//! Live read-only Bambu Cloud camera verification + real Device tab screenshot capture.
//!
//! Marked `#[ignore]` so `cargo test` never hits the network or printer hardware.
//! Run explicitly with:
//!   LIVE_SCREENSHOT_OUT=/path/to/out.png cargo test -p elysian-ui --release \
//!     --test live_cloud_camera_screenshot -- --ignored --nocapture

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use elysian_protocol::{
    camera_serial_from_bind, default_config_dir, load_cloud_session,
    stream_ttcode_frames_with_opts, CameraFrameStats, CloudApi, TutkPathMode,
};
use elysian_ui::device_ext::{CameraTransportPref, DeviceExtMsg, DeviceSubTab};
use elysian_ui::{write_png, App, Message, Workspace, WINDOW_SIZE};

#[test]
#[ignore = "hits real Bambu Cloud + read-only H2C camera stream"]
fn live_pure_cloud_device_tab_screenshot() {
    let dir = default_config_dir();
    let session = load_cloud_session(&dir).expect("cloud session required for live test");
    assert!(session.has_bearer(), "cloud bearer token required");

    let mut api = CloudApi::new(
        &session.region,
        &session.access_token,
        &session.refresh_token,
    )
    .with_user_id(&session.user_id);
    let devices = api
        .with_retry(|a| a.list_devices())
        .expect("list cloud devices");
    let serial = if !session.serial.is_empty() {
        session.serial.clone()
    } else {
        camera_serial_from_bind("", &devices)
    };
    assert!(!serial.is_empty(), "bound cloud printer serial required");

    let run_path = |label: &str, mode: TutkPathMode, target_frames: usize| {
        let mut api_clone = CloudApi::new(
            &session.region,
            &session.access_token,
            &session.refresh_token,
        )
        .with_user_id(&session.user_id);
        let cancel = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let mut first_at: Option<Instant> = None;
        let mut last_frame = None;
        let mut last_stats = CameraFrameStats::default();
        let mut count = 0usize;

        stream_ttcode_frames_with_opts(
            &mut api_clone,
            &serial,
            "",
            None,
            None,
            mode,
            &cancel,
            None,
            |frame, stats| {
                if first_at.is_none() {
                    first_at = Some(Instant::now());
                }
                count += 1;
                last_frame = Some(frame);
                last_stats = stats;
                count < target_frames
            },
        )
        .unwrap_or_else(|e| panic!("{label} stream failed: {e}"));

        let first_s = first_at
            .map(|t| t.duration_since(started).as_secs_f64())
            .unwrap_or(0.0);
        let stream_s = first_at.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        let fps = if count > 1 && stream_s > 0.01 {
            (count - 1) as f64 / stream_s
        } else {
            0.0
        };
        let frame = last_frame.expect("at least one decoded frame");
        println!(
            "[{label}] frames={count} res={}x{} transport={:?} first_frame={first_s:.2}s fps={fps:.1} fec_rec={} fec_lost={} dropped={}",
            frame.width,
            frame.height,
            last_stats.transport,
            last_stats.fec_recovered,
            last_stats.fec_lost,
            last_stats.frames_dropped,
        );
        assert!(
            count >= target_frames,
            "{label}: expected >= {target_frames} frames, got {count}"
        );
        assert!(
            frame.width >= 1280 && frame.height >= 720,
            "{label}: unexpected resolution {}x{}",
            frame.width,
            frame.height
        );
        (frame, last_stats, count as u64, fps as f32)
    };

    // 1) Verify forced pure-cloud TUTK P2P (no LAN :32761 broadcast) for 60 continuous frames.
    let (p2p_frame, p2p_stats, p2p_count, p2p_fps) =
        run_path("PureCloud-P2P", TutkPathMode::CloudOnly, 60);

    // 2) Verify forced pure-cloud TUTK Relay (:3478 relay only) for 60 continuous frames.
    let (_relay_frame, relay_stats, _relay_count, _relay_fps) =
        run_path("PureCloud-Relay", TutkPathMode::RelayOnly, 60);
    assert_eq!(
        relay_stats.transport,
        Some(elysian_protocol::CameraTransport::TutkRelay),
        "RelayOnly must traverse :3478 cloud relay"
    );

    // 3) Render real Device tab screenshot with live-captured 1680x1080 pure-cloud H2C frame.
    let mut app = App::new_for_gui_test();
    app.seed_h2c_device_demo(DeviceSubTab::Status);
    let _ = app.update(Message::Workspace(Workspace::Device));
    let _ = app.update(Message::DeviceExt(DeviceExtMsg::CameraTransport(
        CameraTransportPref::CloudTutk,
    )));
    app.inject_live_camera_frame(p2p_frame, p2p_stats, p2p_fps, p2p_count);

    let rgba = app
        .screenshot_rgba()
        .expect("wgpu adapter required to capture live Device tab screenshot");
    let out = std::env::var("LIVE_SCREENSHOT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("device_cloud_camera_live.png"));
    write_png(
        &out,
        &rgba,
        WINDOW_SIZE.width as u32,
        WINDOW_SIZE.height as u32,
    )
    .expect("write Device tab screenshot PNG");
    println!(
        "Screenshot: {} ({}x{})",
        out.display(),
        WINDOW_SIZE.width as u32,
        WINDOW_SIZE.height as u32
    );
}
