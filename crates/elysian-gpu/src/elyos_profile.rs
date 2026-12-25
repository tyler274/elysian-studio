//! ElyOS integration profile for compute, display, and toolchain compatibility.
//!
//! This module is pure safe Rust (`#![forbid(unsafe_code)]`) with zero global
//! environment mutation and zero C/C++ dependencies. It models and validates:
//!
//! - Vulkan ICD discovery and ranking (including symlinked NixOS/ElyOS ICDs).
//! - Compute backend selection and explicit fallback tracing across
//!   `elysian-cuda-vk`, native Vulkan, Mesa Lavapipe, and deterministic CPU.
//! - Wayland-first display session selection with X11 and headless fallbacks.
//! - `ElyLD` linker and `ElyMalloc` (`elymalloc` crate) build compatibility.

#![warn(missing_docs)]

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cuda_job::SliceRequest;
use crate::SliceBackend;

/// Default NixOS / ElyOS Vulkan ICD directory.
pub const DEFAULT_NIXOS_ICD_DIR: &str = "/run/opengl-driver/share/vulkan/icd.d";

/// Default Wayland desktop application ID published for taskbar icons.
pub const DEFAULT_DESKTOP_APP_ID: &str = "elysian-studio";

/// Minimum supported `elymalloc` crate version string for diagnostics.
pub const MIN_ELYMALLOC_VERSION_STR: &str = "3.7.0";

/// Minimum supported `elymalloc` crate version after the package rename from
/// `elymalloc-core` to `elymalloc`.
pub const MIN_ELYMALLOC_VERSION: (u64, u64, u64) = (3, 7, 0);

/// Classification of a discovered Vulkan ICD manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VulkanIcdKind {
    /// NVIDIA proprietary/open Vulkan driver (`nvidia_icd.json`).
    Nvidia,
    /// AMD RADV Vulkan driver (`radeon_icd*.json`).
    Radeon,
    /// Any other non-software hardware Vulkan driver manifest.
    OtherHardware,
    /// Mesa Lavapipe software Vulkan rasterizer (`lvp_icd*.json`).
    Lavapipe,
}

impl VulkanIcdKind {
    /// Short lowercase identifier suitable for logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Radeon => "radeon",
            Self::OtherHardware => "hardware-other",
            Self::Lavapipe => "lavapipe",
        }
    }

    /// True when this ICD represents a software rasterizer.
    pub const fn is_software(self) -> bool {
        matches!(self, Self::Lavapipe)
    }

    /// Classify an ICD manifest from its file name.
    pub fn classify_filename(file_name: &str) -> Option<Self> {
        let lower = file_name.to_ascii_lowercase();
        if !lower.ends_with(".json") {
            return None;
        }
        if lower == "nvidia_icd.json" || lower.starts_with("nvidia_icd") {
            Some(Self::Nvidia)
        } else if lower.starts_with("radeon_icd") {
            Some(Self::Radeon)
        } else if lower.starts_with("lvp_icd") || lower.contains("llvmpipe") {
            Some(Self::Lavapipe)
        } else {
            Some(Self::OtherHardware)
        }
    }
}

impl fmt::Display for VulkanIcdKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated Vulkan ICD manifest discovered on disk (following symlinks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VulkanIcdCandidate {
    /// Path to the ICD manifest entry (may be a symlink on NixOS / ElyOS).
    pub path: PathBuf,
    /// Classified driver family.
    pub kind: VulkanIcdKind,
    /// True when `path` itself is a symbolic link resolving to a regular file.
    pub is_symlink: bool,
}

/// Discover readable Vulkan ICD manifests under `icd_dir`, following symlinks
/// and ignoring dangling links or non-JSON entries. Results are sorted in
/// preference order (`Nvidia`, `Radeon`, `OtherHardware`, `Lavapipe`, then path).
pub fn discover_vulkan_icds(icd_dir: &Path) -> Vec<VulkanIcdCandidate> {
    let Ok(entries) = fs::read_dir(icd_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(kind) = VulkanIcdKind::classify_filename(name) else {
            continue;
        };
        let is_symlink = fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        // Follow symlinks: NixOS and ElyOS expose ICD JSONs as store symlinks.
        let Ok(target_meta) = fs::metadata(&path) else {
            continue;
        };
        if !target_meta.is_file() {
            continue;
        }
        found.push(VulkanIcdCandidate {
            path,
            kind,
            is_symlink,
        });
    }
    rank_vulkan_icds(&mut found);
    found
}

/// Sort ICD candidates deterministically from highest to lowest preference.
pub fn rank_vulkan_icds(candidates: &mut [VulkanIcdCandidate]) {
    candidates.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.path.cmp(&b.path)));
}

/// Select the preferred ICD from `candidates`, optionally restricting to
/// hardware ICDs when `require_hardware` is true.
pub fn select_vulkan_icd(
    candidates: &[VulkanIcdCandidate],
    require_hardware: bool,
) -> Option<&VulkanIcdCandidate> {
    candidates
        .iter()
        .filter(|c| !require_hardware || !c.kind.is_software())
        .min_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.path.cmp(&b.path)))
}

/// Resolve the ICD search directory from `ELYSIAN_VULKAN_ICD_DIR` when non-empty,
/// otherwise falling back to [`DEFAULT_NIXOS_ICD_DIR`].
pub fn resolve_icd_dir(override_dir: Option<&str>) -> PathBuf {
    match override_dir.map(str::trim) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(DEFAULT_NIXOS_ICD_DIR),
    }
}

/// Effective compute backend selected for ElyOS execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ComputeBackendKind {
    /// Vulkan-backed CUDA compatibility layer (`elysian-cuda-vk`).
    ElyVkCuda,
    /// Native `wgpu` Vulkan compute on a hardware ICD.
    NativeVulkan,
    /// Software `wgpu` Vulkan compute via Mesa Lavapipe.
    LavapipeVulkan,
    /// Deterministic integer CPU reference slicer (`elysian-slicer`).
    CpuReference,
}

impl ComputeBackendKind {
    /// Short lowercase identifier suitable for logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ElyVkCuda => "elysian-cuda-vk",
            Self::NativeVulkan => "vulkan-hardware",
            Self::LavapipeVulkan => "vulkan-lavapipe",
            Self::CpuReference => "cpu-reference",
        }
    }

    /// True when execution uses CPU or software rasterization rather than a GPU.
    pub const fn is_software_fallback(self) -> bool {
        matches!(self, Self::LavapipeVulkan | Self::CpuReference)
    }

    /// Map this ElyOS compute backend to the corresponding [`SliceBackend`].
    pub fn to_slice_backend(self, request: SliceRequest) -> SliceBackend {
        match self {
            Self::ElyVkCuda => match request.cuda_kernel() {
                Some(kernel) => SliceBackend::Cuda(kernel),
                None => SliceBackend::VulkanCompute,
            },
            Self::NativeVulkan | Self::LavapipeVulkan => SliceBackend::VulkanCompute,
            Self::CpuReference => SliceBackend::Cpu,
        }
    }
}

impl fmt::Display for ComputeBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Host compute capabilities observed prior to selecting a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElyosComputeProbe {
    /// True when `elysian-cuda-vk` runtime library/driver bridge is available.
    pub cuda_vk_available: bool,
    /// True when a native hardware Vulkan ICD was discovered and is usable.
    pub hardware_vulkan_available: bool,
    /// True when Mesa Lavapipe software Vulkan ICD is available.
    pub lavapipe_available: bool,
    /// Optional chosen Vulkan ICD path.
    pub selected_icd: Option<VulkanIcdCandidate>,
    /// When true, `SliceRequest::Vulkan` rejects software Lavapipe fail-closed.
    pub require_hardware_vulkan: bool,
}

impl ElyosComputeProbe {
    /// Build a probe from discovered ICD candidates and `elysian-cuda-vk` state.
    pub fn from_icds(
        icds: &[VulkanIcdCandidate],
        cuda_vk_available: bool,
        require_hardware_vulkan: bool,
    ) -> Self {
        let hardware_vulkan_available = icds.iter().any(|c| !c.kind.is_software());
        let lavapipe_available = icds.iter().any(|c| c.kind.is_software());
        let selected_icd = select_vulkan_icd(icds, require_hardware_vulkan).cloned();
        Self {
            cuda_vk_available,
            hardware_vulkan_available,
            lavapipe_available,
            selected_icd,
            require_hardware_vulkan,
        }
    }
}

/// One step skipped or downgraded while resolving a compute plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeFallbackStep {
    /// Backend candidate that was considered and skipped.
    pub skipped: ComputeBackendKind,
    /// Reason the candidate could not be selected.
    pub reason: String,
}

/// Resolved compute execution plan with explicit downgrade provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputePlan {
    /// Caller's requested mode.
    pub requested: SliceRequest,
    /// Backend selected to execute the slice.
    pub selected: ComputeBackendKind,
    /// Selected Vulkan ICD, if a Vulkan or `elysian-cuda-vk` backend was chosen.
    pub selected_icd: Option<VulkanIcdCandidate>,
    /// Ordered list of skipped candidates before `selected`.
    pub fallback_trace: Vec<ComputeFallbackStep>,
}

/// Fail-closed error when a strict compute request cannot be satisfied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ComputePlanError {
    /// Caller asked for CUDA, but `elysian-cuda-vk` is unavailable.
    #[error("requested CUDA backend ({0}) is unavailable because elysian-cuda-vk is not ready")]
    CudaUnavailable(String),
    /// Caller asked for Vulkan, and no Vulkan ICD (hardware or software) exists.
    #[error("requested Vulkan backend is unavailable (no readable Vulkan ICD found)")]
    VulkanUnavailable,
    /// Caller required hardware Vulkan, and only software Lavapipe is available.
    #[error("hardware Vulkan ICD required, but only software Lavapipe is available")]
    HardwareVulkanRequired,
}

/// Resolve the ElyOS compute execution plan for `request` against `probe`.
///
/// Explicit requests (`Cpu`, `Vulkan`, `Cuda`) fail closed rather than silently
/// downgrading. `SliceRequest::Default` walks `elysian-cuda-vk` ->
/// `vulkan-hardware` -> `vulkan-lavapipe` -> `cpu-reference` and records every
/// skipped step in [`ComputePlan::fallback_trace`].
pub fn resolve_compute_plan(
    request: SliceRequest,
    probe: &ElyosComputeProbe,
) -> Result<ComputePlan, ComputePlanError> {
    let mut trace = Vec::new();
    let hw_icd = probe
        .selected_icd
        .as_ref()
        .filter(|c| !c.kind.is_software())
        .cloned();
    let sw_icd = probe
        .selected_icd
        .as_ref()
        .filter(|c| c.kind.is_software())
        .cloned();

    match request {
        SliceRequest::Cpu => Ok(ComputePlan {
            requested: request,
            selected: ComputeBackendKind::CpuReference,
            selected_icd: None,
            fallback_trace: trace,
        }),
        SliceRequest::Cuda(kernel) => {
            if probe.cuda_vk_available {
                Ok(ComputePlan {
                    requested: request,
                    selected: ComputeBackendKind::ElyVkCuda,
                    selected_icd: probe.selected_icd.clone(),
                    fallback_trace: trace,
                })
            } else {
                Err(ComputePlanError::CudaUnavailable(
                    kernel.as_str().to_string(),
                ))
            }
        }
        SliceRequest::Vulkan => {
            if probe.hardware_vulkan_available {
                Ok(ComputePlan {
                    requested: request,
                    selected: ComputeBackendKind::NativeVulkan,
                    selected_icd: hw_icd,
                    fallback_trace: trace,
                })
            } else if probe.lavapipe_available {
                if probe.require_hardware_vulkan {
                    Err(ComputePlanError::HardwareVulkanRequired)
                } else {
                    trace.push(ComputeFallbackStep {
                        skipped: ComputeBackendKind::NativeVulkan,
                        reason: "no hardware Vulkan ICD available; using Lavapipe".to_string(),
                    });
                    Ok(ComputePlan {
                        requested: request,
                        selected: ComputeBackendKind::LavapipeVulkan,
                        selected_icd: sw_icd,
                        fallback_trace: trace,
                    })
                }
            } else {
                Err(ComputePlanError::VulkanUnavailable)
            }
        }
        SliceRequest::Default => {
            if probe.cuda_vk_available {
                return Ok(ComputePlan {
                    requested: request,
                    selected: ComputeBackendKind::ElyVkCuda,
                    selected_icd: probe.selected_icd.clone(),
                    fallback_trace: trace,
                });
            }
            trace.push(ComputeFallbackStep {
                skipped: ComputeBackendKind::ElyVkCuda,
                reason: "elysian-cuda-vk bridge unavailable".to_string(),
            });
            if probe.hardware_vulkan_available {
                return Ok(ComputePlan {
                    requested: request,
                    selected: ComputeBackendKind::NativeVulkan,
                    selected_icd: hw_icd,
                    fallback_trace: trace,
                });
            }
            trace.push(ComputeFallbackStep {
                skipped: ComputeBackendKind::NativeVulkan,
                reason: "no hardware Vulkan ICD available".to_string(),
            });
            if probe.lavapipe_available && !probe.require_hardware_vulkan {
                return Ok(ComputePlan {
                    requested: request,
                    selected: ComputeBackendKind::LavapipeVulkan,
                    selected_icd: sw_icd,
                    fallback_trace: trace,
                });
            }
            trace.push(ComputeFallbackStep {
                skipped: ComputeBackendKind::LavapipeVulkan,
                reason: if probe.require_hardware_vulkan {
                    "software Lavapipe disallowed by require_hardware_vulkan".to_string()
                } else {
                    "no Lavapipe Vulkan ICD available".to_string()
                },
            });
            Ok(ComputePlan {
                requested: request,
                selected: ComputeBackendKind::CpuReference,
                selected_icd: None,
                fallback_trace: trace,
            })
        }
    }
}

/// Display session backend selected for ElyOS UI presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayBackendKind {
    /// Native Wayland compositor (`WAYLAND_DISPLAY` + `XDG_RUNTIME_DIR`).
    WaylandNative,
    /// X11 / XWayland fallback (`DISPLAY`).
    X11Fallback,
    /// Headless offscreen rendering (used in CI and Lavapipe parity suites).
    HeadlessOffscreen,
}

impl DisplayBackendKind {
    /// Short lowercase identifier suitable for logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WaylandNative => "wayland-native",
            Self::X11Fallback => "x11-fallback",
            Self::HeadlessOffscreen => "headless-offscreen",
        }
    }

    /// True when the backend supports presenting an interactive window.
    pub const fn is_interactive(self) -> bool {
        !matches!(self, Self::HeadlessOffscreen)
    }
}

impl fmt::Display for DisplayBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Snapshot of display-related environment variables (immutable, no mutation).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayEnvProbe {
    /// Value of `WAYLAND_DISPLAY`.
    pub wayland_display: Option<String>,
    /// Value of `XDG_RUNTIME_DIR`.
    pub xdg_runtime_dir: Option<String>,
    /// Value of `DISPLAY`.
    pub x11_display: Option<String>,
    /// Value of `XDG_DATA_HOME` for desktop icon / app-id publishing.
    pub xdg_data_home: Option<String>,
    /// Desktop app ID used by Wayland compositors (`elysian-studio`).
    pub desktop_app_id: String,
    /// When true, reject headless offscreen fallback fail-closed.
    pub require_interactive: bool,
}

impl DisplayEnvProbe {
    /// Capture current process environment variables without modifying them.
    pub fn from_env(require_interactive: bool) -> Self {
        Self {
            wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
            xdg_runtime_dir: std::env::var("XDG_RUNTIME_DIR").ok(),
            x11_display: std::env::var("DISPLAY").ok(),
            xdg_data_home: std::env::var("XDG_DATA_HOME").ok(),
            desktop_app_id: DEFAULT_DESKTOP_APP_ID.to_string(),
            require_interactive,
        }
    }
}

/// Resolved display presentation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayPlan {
    /// Chosen display backend.
    pub backend: DisplayBackendKind,
    /// True when `XDG_DATA_HOME` is an absolute path for desktop icon publishing.
    pub desktop_icon_target_ready: bool,
    /// Desktop app ID expected on `xdg_toplevel.app_id`.
    pub desktop_app_id: String,
    /// Ordered notes describing skipped display candidates.
    pub fallback_notes: Vec<String>,
}

/// Fail-closed error returned when display requirements cannot be satisfied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DisplayPlanError {
    /// `WAYLAND_DISPLAY` contains invalid syntax (e.g. `..` path traversal).
    #[error("invalid WAYLAND_DISPLAY value: {0:?}")]
    InvalidWaylandDisplay(String),
    /// Interactive window requested, but neither Wayland nor X11 is configured.
    #[error("interactive display required, but neither Wayland nor X11 is available")]
    NoInteractiveDisplay,
}

fn validate_wayland_socket(raw: &str) -> Result<bool, DisplayPlanError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    if trimmed.contains('\0') || trimmed.split('/').any(|seg| seg == "..") {
        return Err(DisplayPlanError::InvalidWaylandDisplay(raw.to_string()));
    }
    Ok(true)
}

fn is_non_empty_abs_dir(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| Path::new(s).is_absolute())
}

/// Resolve the ElyOS display backend from `probe` without mutating process env.
pub fn resolve_display_plan(probe: &DisplayEnvProbe) -> Result<DisplayPlan, DisplayPlanError> {
    let mut notes = Vec::new();
    let desktop_icon_target_ready = is_non_empty_abs_dir(probe.xdg_data_home.as_deref());
    let app_id = if probe.desktop_app_id.trim().is_empty() {
        DEFAULT_DESKTOP_APP_ID.to_string()
    } else {
        probe.desktop_app_id.trim().to_string()
    };

    if let Some(raw_wl) = probe.wayland_display.as_deref() {
        if validate_wayland_socket(raw_wl)? {
            let trimmed_wl = raw_wl.trim();
            let socket_is_abs = Path::new(trimmed_wl).is_absolute();
            if socket_is_abs || is_non_empty_abs_dir(probe.xdg_runtime_dir.as_deref()) {
                return Ok(DisplayPlan {
                    backend: DisplayBackendKind::WaylandNative,
                    desktop_icon_target_ready,
                    desktop_app_id: app_id,
                    fallback_notes: notes,
                });
            }
            notes.push(
                "WAYLAND_DISPLAY is relative but XDG_RUNTIME_DIR is unset or relative".into(),
            );
        } else {
            notes.push("WAYLAND_DISPLAY is empty".into());
        }
    } else {
        notes.push("WAYLAND_DISPLAY is unset".into());
    }

    if let Some(x11) = probe
        .x11_display
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        notes.push(format!("falling back to X11 DISPLAY={x11}"));
        return Ok(DisplayPlan {
            backend: DisplayBackendKind::X11Fallback,
            desktop_icon_target_ready,
            desktop_app_id: app_id,
            fallback_notes: notes,
        });
    }
    notes.push("DISPLAY is unset".into());

    if probe.require_interactive {
        return Err(DisplayPlanError::NoInteractiveDisplay);
    }

    Ok(DisplayPlan {
        backend: DisplayBackendKind::HeadlessOffscreen,
        desktop_icon_target_ready,
        desktop_app_id: app_id,
        fallback_notes: notes,
    })
}

/// Effective linker chosen by the `scripts/wild-bin/ld` compatibility contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkerKind {
    /// ElyLD / Wild linker.
    ElyLd,
    /// System LLVM `ld.lld`.
    SystemLld,
    /// System GNU `ld.bfd`.
    SystemBfd,
    /// Generic system `ld`.
    SystemLd,
}

impl LinkerKind {
    /// Short lowercase identifier suitable for logs and reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ElyLd => "elyld",
            Self::SystemLld => "ld.lld",
            Self::SystemBfd => "ld.bfd",
            Self::SystemLd => "ld",
        }
    }
}

impl fmt::Display for LinkerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Input parameters for evaluating `ElyLD` and `ElyMalloc` compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainCompatInput {
    /// Target architecture (e.g. `"x86_64"`, `"aarch64"`).
    pub target_arch: String,
    /// Optional `ELYSIAN_LINKER` override.
    pub elysian_linker_env: Option<String>,
    /// True when `ELYSIAN_USE_SYSTEM_LD=1` is set.
    pub use_system_ld: bool,
    /// True when `elyld` or `wild` is available.
    pub elyld_available: bool,
    /// True when system `ld.lld` is available.
    pub system_lld_available: bool,
    /// True when system `ld.bfd` is available.
    pub system_bfd_available: bool,
    /// True when system `ld` is available.
    pub system_ld_available: bool,
    /// True when ElyLD has the `.rodata.cst32` x86_64 AVX2 alignment fix (#31).
    pub elyld_avx2_cst32_fixed: bool,
    /// Cargo package name referenced by `mimalloc-core` in workspace `Cargo.toml`.
    pub allocator_package_name: String,
    /// Resolved `elymalloc` crate version string (e.g. `"3.7.2"`).
    pub allocator_version: String,
    /// Crate names declaring `#[global_allocator]` in the workspace.
    pub global_allocator_crates: Vec<String>,
}

/// Compatibility error for `ElyLD` / `ElyMalloc` build configuration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolchainCompatError {
    /// Explicit `ELYSIAN_LINKER` requested a linker that is not installed.
    #[error("ELYSIAN_LINKER={0} requested, but that linker is not available")]
    RequestedLinkerMissing(String),
    /// No usable linker was found at all.
    #[error("no linker available (tried elyld, ld.lld, ld.bfd, ld)")]
    NoLinkerAvailable,
    /// Stale `elymalloc-core` package name detected instead of `elymalloc`.
    #[error("workspace references legacy package name `{0}`; expected `elymalloc`")]
    LegacyAllocatorPackageName(String),
    /// Malformed or unsupported `elymalloc` version string.
    #[error("incompatible elymalloc version `{0}`; expected >= {MIN_ELYMALLOC_VERSION_STR}")]
    IncompatibleAllocatorVersion(String),
    /// Workspace must have exactly one `#[global_allocator]` crate (`elysian-alloc`).
    #[error("expected single global allocator owner [\"elysian-alloc\"], found {0:?}")]
    InvalidGlobalAllocatorOwners(Vec<String>),
}

/// Verified `ElyLD` + `ElyMalloc` build compatibility summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainCompatReport {
    /// Selected linker.
    pub linker: LinkerKind,
    /// Resolved `elymalloc` version `(major, minor, patch)`.
    pub allocator_version: (u64, u64, u64),
    /// True when x86_64 AVX2 `.rodata.cst32` alignment risk (#31) applies.
    pub avx2_alignment_risk: bool,
    /// Advisory warnings that do not block builds but should stay visible.
    pub warnings: Vec<String>,
}

fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let base = raw.trim().split(['-', '+']).next()?;
    let mut parts = base.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn select_system_linker(input: &ToolchainCompatInput) -> Option<LinkerKind> {
    if input.system_lld_available {
        Some(LinkerKind::SystemLld)
    } else if input.system_bfd_available {
        Some(LinkerKind::SystemBfd)
    } else if input.system_ld_available {
        Some(LinkerKind::SystemLd)
    } else {
        None
    }
}

/// Validate `ElyLD` linker selection and `ElyMalloc` package ownership contracts.
pub fn evaluate_toolchain_compat(
    input: &ToolchainCompatInput,
) -> Result<ToolchainCompatReport, ToolchainCompatError> {
    if input.allocator_package_name != "elymalloc" {
        return Err(ToolchainCompatError::LegacyAllocatorPackageName(
            input.allocator_package_name.clone(),
        ));
    }
    let Some(version) = parse_semver_triple(&input.allocator_version) else {
        return Err(ToolchainCompatError::IncompatibleAllocatorVersion(
            input.allocator_version.clone(),
        ));
    };
    if version < MIN_ELYMALLOC_VERSION {
        return Err(ToolchainCompatError::IncompatibleAllocatorVersion(
            input.allocator_version.clone(),
        ));
    }
    if input.global_allocator_crates.len() != 1
        || input.global_allocator_crates[0] != "elysian-alloc"
    {
        return Err(ToolchainCompatError::InvalidGlobalAllocatorOwners(
            input.global_allocator_crates.clone(),
        ));
    }

    let linker = if let Some(override_name) = input
        .elysian_linker_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match override_name {
            "elyld" | "wild" => {
                if input.elyld_available {
                    LinkerKind::ElyLd
                } else {
                    return Err(ToolchainCompatError::RequestedLinkerMissing(
                        override_name.to_string(),
                    ));
                }
            }
            "lld" | "ld.lld" => {
                if input.system_lld_available {
                    LinkerKind::SystemLld
                } else {
                    return Err(ToolchainCompatError::RequestedLinkerMissing(
                        override_name.to_string(),
                    ));
                }
            }
            "bfd" | "ld.bfd" => {
                if input.system_bfd_available {
                    LinkerKind::SystemBfd
                } else {
                    return Err(ToolchainCompatError::RequestedLinkerMissing(
                        override_name.to_string(),
                    ));
                }
            }
            "ld" | "system" => {
                select_system_linker(input).ok_or(ToolchainCompatError::NoLinkerAvailable)?
            }
            other => {
                return Err(ToolchainCompatError::RequestedLinkerMissing(
                    other.to_string(),
                ));
            }
        }
    } else if !input.use_system_ld && input.elyld_available {
        LinkerKind::ElyLd
    } else {
        select_system_linker(input).ok_or(ToolchainCompatError::NoLinkerAvailable)?
    };

    let avx2_alignment_risk = linker == LinkerKind::ElyLd
        && input.target_arch == "x86_64"
        && !input.elyld_avx2_cst32_fixed;
    let mut warnings = Vec::new();
    if avx2_alignment_risk {
        warnings.push(
            "ElyLD x86_64 selected without .rodata.cst32 AVX2 alignment fix (#31); set ELYSIAN_USE_SYSTEM_LD=1 for AVX2 paths".to_string(),
        );
    }

    Ok(ToolchainCompatReport {
        linker,
        allocator_version: version,
        avx2_alignment_risk,
        warnings,
    })
}

/// Complete ElyOS integration evaluation combining compute, display, and toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElyosIntegrationProfile {
    /// Requested slicing backend.
    pub compute_request: SliceRequest,
    /// Observed compute/Vulkan capabilities.
    pub compute_probe: ElyosComputeProbe,
    /// Observed display/Wayland environment.
    pub display_probe: DisplayEnvProbe,
    /// Observed `ElyLD` / `ElyMalloc` build configuration.
    pub toolchain_input: ToolchainCompatInput,
}

/// Combined outcome returned by [`evaluate_elyos_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElyosIntegrationReport {
    /// Resolved compute execution plan.
    pub compute: ComputePlan,
    /// Resolved display presentation plan.
    pub display: DisplayPlan,
    /// Verified linker and allocator compatibility report.
    pub toolchain: ToolchainCompatReport,
}

impl ElyosIntegrationReport {
    /// True when the profile runs with hardware GPU acceleration and no toolchain risk.
    pub fn is_full_hardware_ready(&self) -> bool {
        !self.compute.selected.is_software_fallback() && !self.toolchain.avx2_alignment_risk
    }
}

impl fmt::Display for ElyosIntegrationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "compute={} display={} linker={} elymalloc={}.{}.{} avx2_risk={}",
            self.compute.selected,
            self.display.backend,
            self.toolchain.linker,
            self.toolchain.allocator_version.0,
            self.toolchain.allocator_version.1,
            self.toolchain.allocator_version.2,
            self.toolchain.avx2_alignment_risk,
        )
    }
}

/// Unified error across compute, display, and toolchain evaluation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ElyosProfileError {
    /// Compute backend resolution failed.
    #[error(transparent)]
    Compute(#[from] ComputePlanError),
    /// Display backend resolution failed.
    #[error(transparent)]
    Display(#[from] DisplayPlanError),
    /// Linker or allocator compatibility check failed.
    #[error(transparent)]
    Toolchain(#[from] ToolchainCompatError),
}

/// Evaluate all three ElyOS integration surfaces fail-closed.
pub fn evaluate_elyos_profile(
    profile: &ElyosIntegrationProfile,
) -> Result<ElyosIntegrationReport, ElyosProfileError> {
    let compute = resolve_compute_plan(profile.compute_request, &profile.compute_probe)?;
    let display = resolve_display_plan(&profile.display_probe)?;
    let toolchain = evaluate_toolchain_compat(&profile.toolchain_input)?;
    Ok(ElyosIntegrationReport {
        compute,
        display,
        toolchain,
    })
}
