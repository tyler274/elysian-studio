//! Pure-safe ElyOS integration harness covering Vulkan / `elysian-cuda-vk` /
//! Wayland fallback semantics and `ElyLD` / `ElyMalloc` build compatibility.

#![forbid(unsafe_code)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use elysian_config::SliceSettings;
use elysian_geom::TriangleMesh;
use elysian_gpu::elyos_profile::{
    discover_vulkan_icds, evaluate_elyos_profile, evaluate_toolchain_compat, resolve_compute_plan,
    resolve_display_plan, resolve_icd_dir, select_vulkan_icd, ComputeBackendKind, ComputePlanError,
    DisplayBackendKind, DisplayEnvProbe, DisplayPlanError, ElyosComputeProbe,
    ElyosIntegrationProfile, LinkerKind, ToolchainCompatError, ToolchainCompatInput,
    VulkanIcdCandidate, VulkanIcdKind, DEFAULT_DESKTOP_APP_ID, DEFAULT_NIXOS_ICD_DIR,
};
use elysian_gpu::{CudaKernel, SliceBackend, SliceRequest};
use elysian_slicer::slice_mesh;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "elysian-elyos-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn clean_toolchain() -> ToolchainCompatInput {
    ToolchainCompatInput {
        target_arch: "x86_64".into(),
        elysian_linker_env: None,
        use_system_ld: false,
        elyld_available: true,
        system_lld_available: true,
        system_bfd_available: true,
        system_ld_available: true,
        elyld_avx2_cst32_fixed: true,
        allocator_package_name: "elymalloc".into(),
        allocator_version: "3.7.2".into(),
        global_allocator_crates: vec!["elysian-alloc".into()],
    }
}

fn hw_icd(kind: VulkanIcdKind, path: &str) -> VulkanIcdCandidate {
    VulkanIcdCandidate {
        path: PathBuf::from(path),
        kind,
        is_symlink: true,
    }
}

#[test]
fn full_hardware_elyos_profile_prefers_cuda_vk_and_wayland() {
    let icds = vec![
        hw_icd(
            VulkanIcdKind::Lavapipe,
            "/run/opengl-driver/share/vulkan/icd.d/lvp_icd.x86_64.json",
        ),
        hw_icd(
            VulkanIcdKind::Radeon,
            "/run/opengl-driver/share/vulkan/icd.d/radeon_icd.x86_64.json",
        ),
        hw_icd(
            VulkanIcdKind::Nvidia,
            "/run/opengl-driver/share/vulkan/icd.d/nvidia_icd.json",
        ),
    ];
    let profile = ElyosIntegrationProfile {
        compute_request: SliceRequest::Default,
        compute_probe: ElyosComputeProbe::from_icds(&icds, true, false),
        display_probe: DisplayEnvProbe {
            wayland_display: Some("wayland-1".into()),
            xdg_runtime_dir: Some("/run/user/1000".into()),
            x11_display: Some(":0".into()),
            xdg_data_home: Some("/home/user/.local/share".into()),
            desktop_app_id: DEFAULT_DESKTOP_APP_ID.into(),
            require_interactive: true,
        },
        toolchain_input: clean_toolchain(),
    };

    let report = evaluate_elyos_profile(&profile).expect("profile should succeed");
    assert_eq!(report.compute.selected, ComputeBackendKind::ElyVkCuda);
    assert_eq!(
        report.compute.selected_icd.as_ref().map(|c| c.kind),
        Some(VulkanIcdKind::Nvidia)
    );
    assert!(report.compute.fallback_trace.is_empty());
    assert_eq!(report.display.backend, DisplayBackendKind::WaylandNative);
    assert!(report.display.desktop_icon_target_ready);
    assert_eq!(report.toolchain.linker, LinkerKind::ElyLd);
    assert!(report.is_full_hardware_ready());
    assert!(report.to_string().contains("compute=elysian-cuda-vk"));
}

#[test]
fn discover_vulkan_icds_follows_symlinks_and_skips_broken_links() {
    let root = unique_temp_dir("icds");
    let target_dir = root.join("store");
    let icd_dir = root.join("icd.d");
    fs::create_dir_all(&target_dir).expect("target dir");
    fs::create_dir_all(&icd_dir).expect("icd dir");

    let lvp_real = target_dir.join("lvp_icd.x86_64.json");
    let rad_real = target_dir.join("radeon_icd.x86_64.json");
    fs::write(&lvp_real, "{}").expect("write lvp");
    fs::write(&rad_real, "{}").expect("write radeon");

    symlink(&lvp_real, icd_dir.join("lvp_icd.x86_64.json")).expect("symlink lvp");
    symlink(&rad_real, icd_dir.join("radeon_icd.x86_64.json")).expect("symlink radeon");
    symlink(
        target_dir.join("missing.json"),
        icd_dir.join("nvidia_icd.json"),
    )
    .expect("dangling symlink");
    fs::write(icd_dir.join("README.txt"), "ignore").expect("write non-json");

    let found = discover_vulkan_icds(&icd_dir);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].kind, VulkanIcdKind::Radeon);
    assert!(found[0].is_symlink);
    assert_eq!(found[1].kind, VulkanIcdKind::Lavapipe);
    assert!(found[1].is_symlink);

    assert_eq!(
        select_vulkan_icd(&found, true).map(|c| c.kind),
        Some(VulkanIcdKind::Radeon)
    );
    assert_eq!(resolve_icd_dir(None), Path::new(DEFAULT_NIXOS_ICD_DIR));
    assert_eq!(
        resolve_icd_dir(Some("  /custom/icd.d  ")),
        Path::new("/custom/icd.d")
    );

    fs::remove_dir_all(&root).ok();
}

#[test]
fn compute_fallback_chain_traces_every_downgrade() {
    let lvp_only = vec![hw_icd(
        VulkanIcdKind::Lavapipe,
        "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json",
    )];
    let probe = ElyosComputeProbe::from_icds(&lvp_only, false, false);
    let plan = resolve_compute_plan(SliceRequest::Default, &probe).expect("default fallback");
    assert_eq!(plan.selected, ComputeBackendKind::LavapipeVulkan);
    assert_eq!(plan.fallback_trace.len(), 2);
    assert_eq!(
        plan.fallback_trace[0].skipped,
        ComputeBackendKind::ElyVkCuda
    );
    assert_eq!(
        plan.fallback_trace[1].skipped,
        ComputeBackendKind::NativeVulkan
    );
    assert_eq!(
        plan.selected.to_slice_backend(SliceRequest::Default),
        SliceBackend::VulkanCompute
    );

    let cpu_probe = ElyosComputeProbe::from_icds(&[], false, false);
    let cpu_plan = resolve_compute_plan(SliceRequest::Default, &cpu_probe).expect("cpu fallback");
    assert_eq!(cpu_plan.selected, ComputeBackendKind::CpuReference);
    assert_eq!(cpu_plan.fallback_trace.len(), 3);
    assert_eq!(
        cpu_plan.selected.to_slice_backend(SliceRequest::Default),
        SliceBackend::Cpu
    );

    // Confirm CPU fallback produces deterministic cube slice layers.
    let cube = TriangleMesh::cube(20.0);
    let result = slice_mesh(&cube, &SliceSettings::default()).expect("cpu cube slice");
    assert!(!result.layers.is_empty());
}

#[test]
fn strict_compute_requests_fail_closed() {
    let lvp_only = vec![hw_icd(
        VulkanIcdKind::Lavapipe,
        "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json",
    )];
    let no_cuda = ElyosComputeProbe::from_icds(&lvp_only, false, true);
    assert_eq!(
        resolve_compute_plan(SliceRequest::Cuda(CudaKernel::Simt), &no_cuda),
        Err(ComputePlanError::CudaUnavailable("cuda-simt".into()))
    );
    assert_eq!(
        resolve_compute_plan(SliceRequest::Vulkan, &no_cuda),
        Err(ComputePlanError::HardwareVulkanRequired)
    );

    let empty = ElyosComputeProbe::from_icds(&[], false, false);
    assert_eq!(
        resolve_compute_plan(SliceRequest::Vulkan, &empty),
        Err(ComputePlanError::VulkanUnavailable)
    );
}

#[test]
fn display_fallback_and_validation_are_fail_closed() {
    let x11_probe = DisplayEnvProbe {
        wayland_display: Some("   ".into()),
        xdg_runtime_dir: Some("/run/user/1000".into()),
        x11_display: Some(":1".into()),
        xdg_data_home: None,
        desktop_app_id: "".into(),
        require_interactive: true,
    };
    let x11_plan = resolve_display_plan(&x11_probe).expect("x11 fallback");
    assert_eq!(x11_plan.backend, DisplayBackendKind::X11Fallback);
    assert_eq!(x11_plan.desktop_app_id, DEFAULT_DESKTOP_APP_ID);
    assert!(!x11_plan.desktop_icon_target_ready);

    let headless = resolve_display_plan(&DisplayEnvProbe::default()).expect("headless");
    assert_eq!(headless.backend, DisplayBackendKind::HeadlessOffscreen);

    let strict_headless = DisplayEnvProbe {
        require_interactive: true,
        ..DisplayEnvProbe::default()
    };
    assert_eq!(
        resolve_display_plan(&strict_headless),
        Err(DisplayPlanError::NoInteractiveDisplay)
    );

    let bad_wl = DisplayEnvProbe {
        wayland_display: Some("../escape".into()),
        xdg_runtime_dir: Some("/run/user/1000".into()),
        ..DisplayEnvProbe::default()
    };
    assert_eq!(
        resolve_display_plan(&bad_wl),
        Err(DisplayPlanError::InvalidWaylandDisplay("../escape".into()))
    );
}

#[test]
fn toolchain_compat_enforces_elymalloc_and_elyld_contracts() {
    let mut legacy = clean_toolchain();
    legacy.allocator_package_name = "elymalloc-core".into();
    assert_eq!(
        evaluate_toolchain_compat(&legacy),
        Err(ToolchainCompatError::LegacyAllocatorPackageName(
            "elymalloc-core".into()
        ))
    );

    let mut old_ver = clean_toolchain();
    old_ver.allocator_version = "3.5.2".into();
    assert_eq!(
        evaluate_toolchain_compat(&old_ver),
        Err(ToolchainCompatError::IncompatibleAllocatorVersion(
            "3.5.2".into()
        ))
    );

    let mut dual_alloc = clean_toolchain();
    dual_alloc.global_allocator_crates = vec!["elysian-alloc".into(), "other".into()];
    assert!(matches!(
        evaluate_toolchain_compat(&dual_alloc),
        Err(ToolchainCompatError::InvalidGlobalAllocatorOwners(_))
    ));

    let mut avx2_risk = clean_toolchain();
    avx2_risk.elyld_avx2_cst32_fixed = false;
    let risk_report = evaluate_toolchain_compat(&avx2_risk).expect("risk warning report");
    assert!(risk_report.avx2_alignment_risk);
    assert_eq!(risk_report.warnings.len(), 1);

    let mut bypassed = avx2_risk;
    bypassed.use_system_ld = true;
    let bypassed_report = evaluate_toolchain_compat(&bypassed).expect("system lld bypass");
    assert_eq!(bypassed_report.linker, LinkerKind::SystemLld);
    assert!(!bypassed_report.avx2_alignment_risk);
}

#[test]
fn live_workspace_manifests_satisfy_elyos_toolchain_contract() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");

    let root_toml =
        fs::read_to_string(workspace_root.join("Cargo.toml")).expect("read workspace Cargo.toml");
    assert!(
        root_toml.contains(r#"package = "elymalloc""#),
        "workspace Cargo.toml must map mimalloc-core to package `elymalloc`"
    );
    assert!(
        !root_toml.contains(r#"package = "elymalloc-core""#),
        "workspace Cargo.toml still references legacy `elymalloc-core`"
    );

    let alloc_lib = fs::read_to_string(workspace_root.join("crates/elysian-alloc/src/lib.rs"))
        .expect("read elysian-alloc lib.rs");
    assert!(
        alloc_lib.contains("#[global_allocator]"),
        "elysian-alloc must own #[global_allocator]"
    );

    let wild_ld = workspace_root.join("scripts/wild-bin/ld");
    assert!(
        wild_ld.is_file(),
        "scripts/wild-bin/ld linker wrapper must exist"
    );

    let report = evaluate_toolchain_compat(&clean_toolchain()).expect("live contract");
    assert_eq!(report.linker, LinkerKind::ElyLd);
}
