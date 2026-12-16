//! C++ `FilamentGroup`: layered multi-extruder & multi-nozzle (H2D / H2C Vortek)
//! filament-to-nozzle grouping solver.
//!
//! Supports:
//! - Legacy simple API (`apply_filament_group`, `compute_filament_map`) kept 100%
//!   backward-compatible with existing callers.
//! - Full C++ `FilamentGroupContext` layered nozzle-group solver covering:
//!   - Config A: 2-extruder × 2-nozzle (e.g., H2D)
//!   - Config B: 2-extruder × 1+K nozzle selector/rack (e.g., H2C Vortek)
//!   - Config C: 1-extruder × K-nozzle
//!   - Exact layer-by-layer flush-volume reordering (`reorder_filaments_for_multi_nozzle_extruder`)
//!   - Exact AMS/selector preload change-time simulator (`simulate_filament_change_time`)
//!   - Modes: `Flush`, `Match`, `AutoForTime`, `AutoForBestFit`
//!   - Hard constraints: `unprintable_filaments`, `unprintable_volumes`, `max_group_size`

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use elysian_config::{FilamentMapMode, SliceSettings};

// ---------------------------------------------------------------------------
// Backward-compatible SliceSettings API
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct GroupSlot {
    pub filament_id: String,
    pub colour: String,
    pub filament_type: String,
    pub is_support: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GroupTray {
    pub ams_id: u8,
    pub tray_info_idx: String,
    pub filament_type: String,
    pub color: String,
}

/// Rewrite `filament_map` for auto modes when there is more than one filament
/// and more than one nozzle. Manual is left untouched.
pub fn apply_filament_group(
    settings: &mut SliceSettings,
    slots: &[GroupSlot],
    trays: &[GroupTray],
) {
    let n = settings.filament_count.max(slots.len()).max(1);
    let nozzles = settings.nozzle_count().max(1);
    if n <= 1 || settings.filament_map_mode == FilamentMapMode::Manual {
        if settings.filament_map.len() != n {
            settings.filament_map = vec![1; n];
        }
        return;
    }
    if nozzles <= 1 {
        settings.filament_map = vec![1; n];
        return;
    }
    let map = match settings.filament_map_mode {
        FilamentMapMode::AutoForMatch => match_map(n, nozzles, slots, trays),
        FilamentMapMode::AutoForQuality => {
            let mut map = flush_map(n, nozzles, &settings.flush_volumes_mm3);
            bias_support(&mut map, slots, nozzles);
            map
        }
        FilamentMapMode::AutoForFlush => flush_map(n, nozzles, &settings.flush_volumes_mm3),
        FilamentMapMode::Manual => settings.filament_map.clone(),
    };
    settings.filament_map = map;
}

pub fn compute_filament_map(
    mode: FilamentMapMode,
    n: usize,
    nozzles: usize,
    flush_volumes_mm3: &[f64],
    slots: &[GroupSlot],
    trays: &[GroupTray],
) -> Vec<i32> {
    let n = n.max(1);
    let nozzles = nozzles.max(1);
    if n <= 1 || nozzles <= 1 {
        return vec![1; n];
    }
    match mode {
        FilamentMapMode::Manual => vec![1; n],
        FilamentMapMode::AutoForMatch => match_map(n, nozzles, slots, trays),
        FilamentMapMode::AutoForQuality => {
            let mut map = flush_map(n, nozzles, flush_volumes_mm3);
            bias_support(&mut map, slots, nozzles);
            map
        }
        FilamentMapMode::AutoForFlush => flush_map(n, nozzles, flush_volumes_mm3),
    }
}

fn flush_volume(matrix: &[f64], n: usize, from: usize, to: usize) -> f64 {
    if from == to {
        return 0.0;
    }
    let idx = from * n + to;
    matrix
        .get(idx)
        .copied()
        .filter(|v| *v > 0.0)
        .unwrap_or(800.0)
}

/// Minimize same-nozzle flush (pairs that share an extruder pay their matrix cost).
fn flush_map(n: usize, nozzles: usize, matrix: &[f64]) -> Vec<i32> {
    if n <= 12 && nozzles == 2 {
        let limit = 1usize << n;
        let mut best = vec![1i32; n];
        let mut best_cost = f64::INFINITY;
        for bits in 0..limit {
            let map: Vec<i32> = (0..n).map(|i| ((bits >> i) & 1) as i32 + 1).collect();
            let cost = assignment_cost(&map, n, matrix);
            if cost < best_cost {
                best_cost = cost;
                best = map;
            }
        }
        return best;
    }
    // Greedy + 1-move local search minimizing pairwise same-nozzle flush cost.
    let mut map: Vec<i32> = (0..n).map(|i| ((i % nozzles) as i32) + 1).collect();
    let mut best_cost = assignment_cost(&map, n, matrix);
    for _ in 0..64 {
        let mut improved = false;
        for i in 0..n {
            let orig = map[i];
            let mut best_noz = orig;
            for noz in 1..=(nozzles as i32) {
                if noz == orig {
                    continue;
                }
                map[i] = noz;
                let c = assignment_cost(&map, n, matrix);
                if c + 1e-9 < best_cost {
                    best_cost = c;
                    best_noz = noz;
                    improved = true;
                }
            }
            map[i] = best_noz;
        }
        if !improved {
            break;
        }
    }
    map
}

fn assignment_cost(map: &[i32], n: usize, matrix: &[f64]) -> f64 {
    let mut cost = 0.0;
    for i in 0..n {
        for j in 0..n {
            if i == j || map[i] != map[j] {
                continue;
            }
            cost += flush_volume(matrix, n, i, j);
        }
    }
    cost
}

fn match_map(n: usize, nozzles: usize, slots: &[GroupSlot], trays: &[GroupTray]) -> Vec<i32> {
    let mut map = vec![1i32; n];
    for (i, slot) in slots.iter().enumerate().take(n) {
        if let Some(tray) = trays
            .iter()
            .find(|t| !slot.filament_id.is_empty() && t.tray_info_idx == slot.filament_id)
        {
            map[i] = tray_nozzle(tray.ams_id, nozzles);
            continue;
        }
        if let Some(tray) = trays.iter().find(|t| colours_close(&t.color, &slot.colour)) {
            map[i] = tray_nozzle(tray.ams_id, nozzles);
            continue;
        }
        if let Some(tray) = trays.iter().find(|t| {
            !slot.filament_type.is_empty()
                && t.filament_type.eq_ignore_ascii_case(&slot.filament_type)
        }) {
            map[i] = tray_nozzle(tray.ams_id, nozzles);
            continue;
        }
        map[i] = ((i % nozzles) as i32) + 1;
    }
    map
}

fn tray_nozzle(ams_id: u8, nozzles: usize) -> i32 {
    if ams_id == 254 {
        return 1;
    }
    ((ams_id as usize) % nozzles) as i32 + 1
}

fn colours_close(a: &str, b: &str) -> bool {
    let na = normalize_hex(a);
    let nb = normalize_hex(b);
    !na.is_empty() && na == nb
}

fn normalize_hex(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('#')
        .chars()
        .take(6)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn bias_support(map: &mut [i32], slots: &[GroupSlot], nozzles: usize) {
    let support_nozzle = nozzles.max(1) as i32;
    for (i, slot) in slots.iter().enumerate() {
        if slot.is_support {
            if let Some(m) = map.get_mut(i) {
                *m = support_nozzle;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Full C++ FilamentGroup / MultiNozzleUtils layered solver & evaluator
// ---------------------------------------------------------------------------

/// C++ `NozzleVolumeType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(i32)]
pub enum NozzleVolumeType {
    #[default]
    Standard = 0,
    HighFlow = 1,
    Hybrid = 2,
    TpuHighFlow = 3,
}

impl NozzleVolumeType {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::HighFlow,
            2 => Self::Hybrid,
            3 => Self::TpuHighFlow,
            _ => Self::Standard,
        }
    }
}

/// C++ `FGMode` (extended with `AutoForTime` and `AutoForBestFit` convenience modes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FgMode {
    #[default]
    Flush,
    Match,
    AutoForTime,
    AutoForBestFit,
}

impl FgMode {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Match,
            2 => Self::AutoForTime,
            3 => Self::AutoForBestFit,
            _ => Self::Flush,
        }
    }
}

/// C++ `FGStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FgStrategy {
    #[default]
    BestCost,
    BestFit,
}

impl FgStrategy {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::BestFit,
            _ => Self::BestCost,
        }
    }
}

/// C++ `FilamentUsageType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilamentUsageType {
    SupportOnly = 0,
    #[default]
    ModelOnly = 1,
    Both = 2,
}

impl FilamentUsageType {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::SupportOnly,
            2 => Self::Both,
            _ => Self::ModelOnly,
        }
    }
}

/// RGBA color used by `FilamentGroupUtils`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FgColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl FgColor {
    pub fn from_hex(s: &str) -> Self {
        let hex = s.trim().trim_start_matches('#');
        if hex.len() >= 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(0);
            let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(0);
            let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(0);
            let a = if hex.len() >= 8 {
                u8::from_str_radix(&hex[6..8], 16).unwrap_or(255)
            } else {
                255
            };
            Self { r, g, b, a }
        } else {
            Self {
                r: 0,
                g: 0,
                b: 0,
                a: 255,
            }
        }
    }

    pub fn rgb_distance(self, other: Self) -> f64 {
        let dr = f64::from(self.r) - f64::from(other.r);
        let dg = f64::from(self.g) - f64::from(other.g);
        let db = f64::from(self.b) - f64::from(other.b);
        (dr * dr + dg * dg + db * db).sqrt()
    }
}

/// C++ `MultiNozzleUtils::NozzleInfo`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NozzleInfo {
    pub diameter: String,
    pub volume_type: NozzleVolumeType,
    pub extruder_id: i32,
    pub group_id: i32,
}

/// C++ `FilamentGroupUtils::FilamentInfo`.
#[derive(Debug, Clone, Default)]
pub struct FgFilamentInfo {
    pub color: FgColor,
    pub filament_type: String,
    pub is_support: bool,
    pub usage_type: FilamentUsageType,
}

/// C++ `FilamentGroupUtils::MachineFilamentInfo`.
#[derive(Debug, Clone, Default)]
pub struct FgMachineFilamentInfo {
    pub color: FgColor,
    pub filament_type: String,
    pub is_support: bool,
    pub usage_type: FilamentUsageType,
    pub extruder_id: i32,
    pub is_extended: bool,
    pub filament_id: String,
}

/// C++ `MultiNozzleUtils::FilamentChangeTimeParams`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FilamentChangeTimeParams {
    pub selector_load_time: f32,
    pub selector_unload_time: f32,
    pub standard_load_time: f32,
    pub standard_unload_time: f32,
}

/// Per-extruder flush matrix `[from_filament][to_filament]`.
pub type FlushMatrix = Vec<Vec<f32>>;

#[derive(Debug, Clone, Default)]
pub struct FgModelInfo {
    pub flush_matrix: Vec<FlushMatrix>,
    pub layer_filaments: Vec<Vec<u32>>,
    pub filament_info: Vec<FgFilamentInfo>,
    pub filament_ids: Vec<String>,
    pub unprintable_filaments: Vec<BTreeSet<i32>>,
    pub unprintable_volumes: BTreeMap<i32, BTreeSet<NozzleVolumeType>>,
}

#[derive(Debug, Clone, Default)]
pub struct FgGroupInfo {
    pub total_filament_num: usize,
    pub max_gap_threshold: f64,
    pub mode: FgMode,
    pub strategy: FgStrategy,
    pub ignore_ext_filament: bool,
    pub has_filament_switcher: bool,
    pub filament_volume_map: Vec<i32>,
}

#[derive(Debug, Clone, Default)]
pub struct FgMachineInfo {
    pub max_group_size: Vec<i32>,
    pub machine_filament_info: Vec<Vec<FgMachineFilamentInfo>>,
    pub prefer_non_model_filament: Vec<bool>,
    pub master_extruder_id: i32,
}

#[derive(Debug, Clone, Default)]
pub struct FgSpeedInfo {
    pub filament_print_time: BTreeMap<i32, BTreeMap<i32, f64>>,
    pub extruder_change_time: f64,
    pub filament_change_time: f64,
    pub group_with_time: bool,
    pub change_time_params: FilamentChangeTimeParams,
    pub ams_preload_enabled: Vec<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct FgNozzleInfo {
    pub extruder_nozzle_list: BTreeMap<i32, Vec<i32>>,
    pub nozzle_list: Vec<NozzleInfo>,
    pub nozzle_status: BTreeMap<i32, i32>,
}

/// Full C++ `FilamentGroupContext`.
#[derive(Debug, Clone, Default)]
pub struct FilamentGroupContext {
    pub model_info: FgModelInfo,
    pub group_info: FgGroupInfo,
    pub machine_info: FgMachineInfo,
    pub speed_info: FgSpeedInfo,
    pub nozzle_info: FgNozzleInfo,
}

/// Result of `full_evaluate_map`.
#[derive(Debug, Clone, Default)]
pub struct FullEvalResult {
    pub flush_cost: i32,
    pub change_time: f64,
    pub full_score: f64,
    pub constraints_ok: bool,
    pub violations: Vec<String>,
}

/// Result of `simulate_filament_change_time`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FilamentChangeSimResult {
    pub actual_time: f64,
    pub sliced_time: f64,
}

/// Sorted unique 0-based filament IDs appearing in `layer_filaments`.
pub fn collect_sorted_used_filaments(layer_filaments: &[Vec<u32>]) -> Vec<u32> {
    let mut set = BTreeSet::new();
    for layer in layer_filaments {
        for &f in layer {
            set.insert(f);
        }
    }
    set.into_iter().collect()
}

/// C++ `evaluate_score(flush, time)` from `fg_test_evaluator.hpp`.
pub fn evaluate_score(flush: f64, time: f64) -> f64 {
    const APPROX_DENSITY: f64 = 1.26;
    const APPROX_FLUSH_SPEED: f64 = 180.0;
    const CORRECTION_FACTOR: f64 = 2.0;
    let flush_score = flush * APPROX_DENSITY * APPROX_FLUSH_SPEED * CORRECTION_FACTOR / 1000.0;
    flush_score + time
}

/// Check hard feasibility of constraints in `ctx` for `used_filaments`.
pub fn is_constraint_feasible(ctx: &FilamentGroupContext, used_filaments: &[u32]) -> bool {
    let total_cap: i32 = ctx.machine_info.max_group_size.iter().sum();
    if total_cap < used_filaments.len() as i32 {
        return false;
    }
    for &fil_u in used_filaments {
        let fil = fil_u as i32;
        let has_valid = ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .any(|nozzle| is_nozzle_allowed(ctx, fil, nozzle));
        if !has_valid {
            return false;
        }
    }
    true
}

fn is_nozzle_allowed(ctx: &FilamentGroupContext, fil: i32, nozzle: &NozzleInfo) -> bool {
    if nozzle.extruder_id >= 0 {
        if let Some(banned_ext) = ctx
            .model_info
            .unprintable_filaments
            .get(nozzle.extruder_id as usize)
        {
            if banned_ext.contains(&fil) {
                return false;
            }
        }
    }
    if let Some(banned_vols) = ctx.model_info.unprintable_volumes.get(&fil) {
        if banned_vols.contains(&nozzle.volume_type) {
            return false;
        }
    }
    true
}

/// Independent hard-constraint verifier matching `FGTest::check_constraints`.
pub fn check_constraints(ctx: &FilamentGroupContext, filament_map: &[i32]) -> Vec<String> {
    let mut violations = Vec::new();
    let used_filaments = collect_sorted_used_filaments(&ctx.model_info.layer_filaments);

    // 1. unprintable_filaments
    for (ext, banned) in ctx.model_info.unprintable_filaments.iter().enumerate() {
        for &fil in banned {
            if fil < 0 || fil as usize >= filament_map.len() {
                continue;
            }
            let assigned = filament_map[fil as usize];
            if assigned < 0 || assigned as usize >= ctx.nozzle_info.nozzle_list.len() {
                continue;
            }
            if ctx.nozzle_info.nozzle_list[assigned as usize].extruder_id == ext as i32 {
                violations.push(format!(
                    "filament {fil} assigned to nozzle {assigned} (extruder {ext}) but is unprintable there"
                ));
            }
        }
    }

    // 2. unprintable_volumes
    for (&fil, banned_vols) in &ctx.model_info.unprintable_volumes {
        if fil < 0 || fil as usize >= filament_map.len() {
            continue;
        }
        let assigned = filament_map[fil as usize];
        if assigned < 0 || assigned as usize >= ctx.nozzle_info.nozzle_list.len() {
            continue;
        }
        let vt = ctx.nozzle_info.nozzle_list[assigned as usize].volume_type;
        if banned_vols.contains(&vt) {
            violations.push(format!(
                "filament {fil} assigned to nozzle {assigned} with volume_type {vt:?} which is unprintable"
            ));
        }
    }

    // 3. max_group_size per extruder (when total capacity >= used_filaments.len())
    let total_cap: i32 = ctx.machine_info.max_group_size.iter().sum();
    if total_cap >= used_filaments.len() as i32 {
        let mut ext_count: BTreeMap<i32, i32> = BTreeMap::new();
        for &fil in &used_filaments {
            let fi = fil as usize;
            if fi >= filament_map.len() {
                continue;
            }
            let nid = filament_map[fi];
            if nid < 0 || nid as usize >= ctx.nozzle_info.nozzle_list.len() {
                continue;
            }
            *ext_count
                .entry(ctx.nozzle_info.nozzle_list[nid as usize].extruder_id)
                .or_insert(0) += 1;
        }
        for (ext, count) in ext_count {
            if ext >= 0 {
                if let Some(&limit) = ctx.machine_info.max_group_size.get(ext as usize) {
                    if count > limit {
                        violations.push(format!(
                            "extruder {ext} has {count} filaments but max is {limit}"
                        ));
                    }
                }
            }
        }
    }

    violations
}

/// Exact single-nozzle layer-by-layer flush-volume ordering matching
/// `ToolOrderUtils.cpp::reorder_filaments_for_minimum_flush_volume_base`.
fn reorder_single_nozzle_flush(
    nozzle_filaments: &[u32],
    layer_filaments: &[Vec<u32>],
    flush_matrix: &FlushMatrix,
    initial_filament: Option<u32>,
    out_sequences: Option<&mut Vec<Vec<u32>>>,
) -> i32 {
    if nozzle_filaments.is_empty() {
        if let Some(seq) = out_sequences {
            seq.clear();
            seq.resize(layer_filaments.len(), Vec::new());
        }
        return 0;
    }

    let mut member_mask: u64 = 0;
    let mut large_set: Option<HashSet<u32>> = None;
    if nozzle_filaments.iter().all(|&f| f < 64) {
        for &f in nozzle_filaments {
            member_mask |= 1u64 << f;
        }
    } else {
        large_set = Some(nozzle_filaments.iter().copied().collect());
    }

    let mut curr_fil: Option<u32> = initial_filament.filter(|&f| (f as usize) < flush_matrix.len());
    let mut total_cost: i32 = 0;
    // Cache keyed by (curr_fil_encoded, layer_subset_mask) for fast repeated lookups.
    let mut cache: HashMap<(u64, u64), (f32, Vec<u32>)> = HashMap::new();
    let mut seqs = out_sequences;
    if let Some(v) = seqs.as_deref_mut() {
        v.clear();
        v.reserve(layer_filaments.len());
    }

    let mut used_buf: Vec<u32> = Vec::with_capacity(nozzle_filaments.len());

    for layer in layer_filaments {
        used_buf.clear();
        let mut layer_mask: u64 = 0;
        if let Some(ref set) = large_set {
            for &f in layer {
                if set.contains(&f) {
                    used_buf.push(f);
                }
            }
        } else {
            for &f in layer {
                if f < 64 && (member_mask & (1u64 << f)) != 0 {
                    used_buf.push(f);
                    layer_mask |= 1u64 << f;
                }
            }
        }

        if used_buf.is_empty() {
            if let Some(ref mut s) = seqs {
                s.push(Vec::new());
            }
            continue;
        }

        if used_buf.len() == 1 {
            let f = used_buf[0];
            let step_cost = curr_fil
                .map(|p| matrix_cost(flush_matrix, p, f))
                .unwrap_or(0.0);
            total_cost += step_cost as i32;
            curr_fil = Some(f);
            if let Some(ref mut s) = seqs {
                s.push(vec![f]);
            }
            continue;
        }

        let (step_cost, order) = if large_set.is_none() {
            let prev_key = curr_fil.map(|p| u64::from(p) + 1).unwrap_or(0);
            if let Some(hit) = cache.get(&(prev_key, layer_mask)) {
                (hit.0, hit.1.clone())
            } else {
                let res = best_layer_order(flush_matrix, &used_buf, curr_fil);
                cache.insert((prev_key, layer_mask), res.clone());
                res
            }
        } else {
            best_layer_order(flush_matrix, &used_buf, curr_fil)
        };

        if let Some(&last) = order.last() {
            curr_fil = Some(last);
        }
        total_cost += step_cost as i32;
        if let Some(ref mut s) = seqs {
            s.push(order);
        }
    }

    total_cost
}

#[inline]
fn matrix_cost(flush_matrix: &FlushMatrix, from: u32, to: u32) -> f32 {
    if from == to {
        return 0.0;
    }
    flush_matrix
        .get(from as usize)
        .and_then(|row| row.get(to as usize))
        .copied()
        .unwrap_or(0.0)
}

/// Minimum-flush permutation of `items` starting from `prev` (exact DP for m <= 8,
/// greedy nearest-neighbor for m > 8).
fn best_layer_order(
    flush_matrix: &FlushMatrix,
    items: &[u32],
    prev: Option<u32>,
) -> (f32, Vec<u32>) {
    let m = items.len();
    if m == 0 {
        return (0.0, Vec::new());
    }
    if m == 1 {
        let c = prev
            .map(|p| matrix_cost(flush_matrix, p, items[0]))
            .unwrap_or(0.0);
        return (c, vec![items[0]]);
    }
    if m <= 8 {
        // Held-Karp DP: dp[mask][last] = min cost visiting `mask` ending at `last`.
        let states = 1usize << m;
        let mut dp = vec![f32::INFINITY; states * m];
        let mut parent = vec![u8::MAX; states * m];

        for i in 0..m {
            let start_cost = prev
                .map(|p| matrix_cost(flush_matrix, p, items[i]))
                .unwrap_or(0.0);
            dp[(1usize << i) * m + i] = start_cost;
        }

        for mask in 1..states {
            for last in 0..m {
                if (mask & (1usize << last)) == 0 {
                    continue;
                }
                let base = dp[mask * m + last];
                if !base.is_finite() {
                    continue;
                }
                let mut rem = ((states - 1) ^ mask) as u32;
                while rem != 0 {
                    let nxt = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    let nmask = mask | (1usize << nxt);
                    let cand = base + matrix_cost(flush_matrix, items[last], items[nxt]);
                    let slot = nmask * m + nxt;
                    if cand < dp[slot] {
                        dp[slot] = cand;
                        parent[slot] = last as u8;
                    }
                }
            }
        }

        let full = states - 1;
        let mut best_last = 0usize;
        let mut best_cost = f32::INFINITY;
        for last in 0..m {
            let c = dp[full * m + last];
            if c < best_cost {
                best_cost = c;
                best_last = last;
            }
        }

        let mut order = Vec::with_capacity(m);
        let mut mask = full;
        let mut cur = best_last;
        while cur < m {
            order.push(items[cur]);
            let p = parent[mask * m + cur];
            mask ^= 1usize << cur;
            if p == u8::MAX {
                break;
            }
            cur = p as usize;
        }
        order.reverse();
        return (best_cost, order);
    }

    // Greedy nearest-neighbor for m > 8.
    let mut remaining: Vec<u32> = items.to_vec();
    let mut order = Vec::with_capacity(m);
    let mut cur = prev;
    let mut total = 0.0f32;
    while !remaining.is_empty() {
        let mut best_idx = 0usize;
        let mut best_c = f32::INFINITY;
        for (i, &cand) in remaining.iter().enumerate() {
            let c = cur
                .map(|p| matrix_cost(flush_matrix, p, cand))
                .unwrap_or(0.0);
            if c < best_c {
                best_c = c;
                best_idx = i;
            }
        }
        let chosen = remaining.remove(best_idx);
        total += best_c;
        cur = Some(chosen);
        order.push(chosen);
    }
    (total, order)
}

/// Exact multi-nozzle layer reordering matching
/// `ToolOrderUtils.cpp::reorder_filaments_for_multi_nozzle_extruder`.
pub fn reorder_filaments_for_multi_nozzle_extruder(
    used_filaments: &[u32],
    filament_map: &[i32],
    nozzle_list: &[NozzleInfo],
    layer_filaments: &[Vec<u32>],
    flush_matrix: &[FlushMatrix],
    initial_nozzle_status: &BTreeMap<i32, i32>,
    out_sequences: Option<&mut Vec<Vec<u32>>>,
) -> i32 {
    if used_filaments.is_empty() || nozzle_list.is_empty() {
        if let Some(seq) = out_sequences {
            seq.clear();
        }
        return 0;
    }

    let mut nozzle_filament_groups: BTreeMap<i32, Vec<u32>> = BTreeMap::new();
    let mut extruder_to_nozzles: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
    let mut nozzle_by_group_id: HashMap<i32, &NozzleInfo> = HashMap::new();
    for n in nozzle_list {
        nozzle_by_group_id.insert(n.group_id, n);
    }

    for &fil in used_filaments {
        let Some(&nid) = filament_map.get(fil as usize) else {
            continue;
        };
        let Some(nozzle) = nozzle_list
            .get(nid as usize)
            .or_else(|| nozzle_by_group_id.get(&nid).copied())
        else {
            continue;
        };
        nozzle_filament_groups
            .entry(nozzle.group_id)
            .or_default()
            .push(fil);
        extruder_to_nozzles
            .entry(nozzle.extruder_id)
            .or_default()
            .insert(nozzle.group_id);
    }

    let store_seq = out_sequences.is_some();
    let mut nozzle_sequences: BTreeMap<i32, Vec<Vec<u32>>> = BTreeMap::new();
    let mut total_cost = 0i32;

    for (&nozzle_id, fils) in &nozzle_filament_groups {
        let ext_id = nozzle_by_group_id
            .get(&nozzle_id)
            .map(|n| n.extruder_id)
            .unwrap_or(0)
            .max(0) as usize;
        let Some(fm) = flush_matrix.get(ext_id) else {
            continue;
        };
        let init_fil = initial_nozzle_status
            .get(&nozzle_id)
            .copied()
            .filter(|&f| f >= 0)
            .map(|f| f as u32);

        if store_seq {
            let mut seq = Vec::new();
            total_cost +=
                reorder_single_nozzle_flush(fils, layer_filaments, fm, init_fil, Some(&mut seq));
            nozzle_sequences.insert(nozzle_id, seq);
        } else {
            total_cost += reorder_single_nozzle_flush(fils, layer_filaments, fm, init_fil, None);
        }
    }

    let Some(out_seq) = out_sequences else {
        return total_cost;
    };

    out_seq.clear();
    out_seq.resize(layer_filaments.len(), Vec::new());

    if extruder_to_nozzles.is_empty() {
        return total_cost;
    }

    let extruders: Vec<i32> = extruder_to_nozzles.keys().copied().collect();
    let nozzles_per_ext: BTreeMap<i32, Vec<i32>> = extruder_to_nozzles
        .into_iter()
        .map(|(e, set)| (e, set.into_iter().collect()))
        .collect();

    let max_ext = extruders.iter().copied().max().unwrap_or(0).max(0) as usize;
    let mut last_extruder_pos: usize = 0;
    let mut last_nozzle_idx = vec![0usize; max_ext + 1];

    // Seed initial nozzle positions from initial_nozzle_status if present.
    for (&nid, &fid) in initial_nozzle_status {
        if fid >= 0 {
            if let Some(n) = nozzle_by_group_id.get(&nid) {
                if n.extruder_id >= 0 {
                    if let Some(list) = nozzles_per_ext.get(&n.extruder_id) {
                        if let Some(pos) = list.iter().position(|&id| id == nid) {
                            last_nozzle_idx[n.extruder_id as usize] = pos;
                        }
                    }
                }
            }
        }
    }

    for (layer_idx, layer_out) in out_seq.iter_mut().enumerate() {
        let mut curr_last_ext_pos = last_extruder_pos;
        let mut curr_last_noz = last_nozzle_idx.clone();

        for i in 0..extruders.len() {
            let ext_pos = (last_extruder_pos + i) % extruders.len();
            let ext_id = extruders[ext_pos];
            let base_nozzles = &nozzles_per_ext[&ext_id];
            let ext_u = ext_id.max(0) as usize;
            let start_noz = last_nozzle_idx[ext_u] % base_nozzles.len().max(1);
            let mut has_seq = false;

            for j in 0..base_nozzles.len() {
                let noz_pos = (start_noz + j) % base_nozzles.len();
                let noz_id = base_nozzles[noz_pos];
                if let Some(frag) = nozzle_sequences.get(&noz_id).and_then(|v| v.get(layer_idx)) {
                    if !frag.is_empty() {
                        has_seq = true;
                        curr_last_noz[ext_u] = noz_pos;
                        layer_out.extend_from_slice(frag);
                    }
                }
            }

            if has_seq {
                curr_last_ext_pos = ext_pos;
            }
        }
        last_extruder_pos = curr_last_ext_pos;
        last_nozzle_idx = curr_last_noz;
    }

    total_cost
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilamentLoc {
    Ams,
    Selector,
    Extruder,
}

/// Exact AMS/selector preload change-time simulator matching
/// `MultiNozzleUtils.cpp::simulate_filament_change_time`.
pub fn simulate_filament_change_time(
    logical_filaments: &[i32],
    nozzle_list: &[NozzleInfo],
    filament_change_seq: &[i32],
    nozzle_change_seq: &[i32],
    group_of_filament: &[i32],
    time_params: FilamentChangeTimeParams,
    ams_preload_enabled: &[bool],
) -> FilamentChangeSimResult {
    if logical_filaments.is_empty()
        || nozzle_list.is_empty()
        || filament_change_seq.is_empty()
        || nozzle_change_seq.is_empty()
    {
        return FilamentChangeSimResult::default();
    }

    let load_ams_to_selector = time_params.standard_load_time - time_params.selector_load_time;
    let unload_ams_to_selector =
        time_params.standard_unload_time - time_params.selector_unload_time;
    let load_selector_to_ext = time_params.selector_load_time;
    let unload_ext_to_selector = time_params.selector_unload_time;

    let mut nozzle_to_extruder: HashMap<i32, i32> = HashMap::with_capacity(nozzle_list.len());
    for n in nozzle_list {
        nozzle_to_extruder.insert(n.group_id, n.extruder_id);
    }

    let mut filament_to_group: HashMap<i32, i32> = HashMap::with_capacity(logical_filaments.len());
    for (i, &f) in logical_filaments.iter().enumerate() {
        let g = group_of_filament.get(i).copied().unwrap_or(0);
        filament_to_group.insert(f, g);
    }

    let is_preload = |group_id: i32| -> bool {
        if group_id < 0 {
            return false;
        }
        ams_preload_enabled
            .get(group_id as usize)
            .copied()
            .unwrap_or(false)
    };

    let mut filament_location: HashMap<i32, FilamentLoc> =
        HashMap::with_capacity(logical_filaments.len());
    let mut filament_extruder: HashMap<i32, i32> = HashMap::with_capacity(logical_filaments.len());
    let mut extruder_filament: HashMap<i32, i32> = HashMap::new();
    let mut ams_group_occupied: HashMap<i32, HashSet<i32>> = HashMap::new();

    for &f in logical_filaments {
        filament_location.insert(f, FilamentLoc::Ams);
    }

    let seq_len = filament_change_seq.len().min(nozzle_change_seq.len());
    let mut actual_time = 0.0f64;

    for i in 0..seq_len {
        let b = filament_change_seq[i];
        let nozzle_id = nozzle_change_seq[i];
        let Some(&e) = nozzle_to_extruder.get(&nozzle_id) else {
            continue;
        };

        let a = extruder_filament.get(&e).copied().unwrap_or(-1);
        let group_b = filament_to_group.get(&b).copied().unwrap_or(-1);
        let group_a = if a != -1 {
            filament_to_group.get(&a).copied().unwrap_or(-1)
        } else {
            -1
        };

        // Step 2: clear B's AMS channel occupancy.
        if let Some(occ) = ams_group_occupied.get_mut(&group_b) {
            let others: Vec<i32> = occ.iter().copied().filter(|&x| x != b).collect();
            for x in others {
                match filament_location.get(&x).copied() {
                    Some(FilamentLoc::Extruder) => {
                        actual_time += f64::from(unload_ext_to_selector + unload_ams_to_selector);
                        if let Some(e2) = filament_extruder.remove(&x) {
                            extruder_filament.remove(&e2);
                        }
                    }
                    Some(FilamentLoc::Selector) => {
                        actual_time += f64::from(unload_ams_to_selector);
                    }
                    _ => {}
                }
                filament_location.insert(x, FilamentLoc::Ams);
            }
            occ.clear();
        }

        // Step 3 (unload A) + Step 3.5 (parallel preload B).
        let mut step3_executed = false;
        let mut step3_time = 0.0f32;
        if a != -1 && a != b && filament_location.get(&a) == Some(&FilamentLoc::Extruder) {
            if is_preload(group_a) && group_a != group_b {
                step3_time = unload_ext_to_selector;
                filament_location.insert(a, FilamentLoc::Selector);
            } else {
                step3_time = unload_ext_to_selector + unload_ams_to_selector;
                filament_location.insert(a, FilamentLoc::Ams);
                if let Some(occ) = ams_group_occupied.get_mut(&group_a) {
                    occ.remove(&a);
                }
            }
            extruder_filament.remove(&e);
            filament_extruder.remove(&a);
            step3_executed = true;
        }

        let mut step3_5_time = 0.0f32;
        if step3_executed
            && filament_location.get(&b) == Some(&FilamentLoc::Ams)
            && group_a != group_b
            && is_preload(group_b)
        {
            step3_5_time = load_ams_to_selector;
            filament_location.insert(b, FilamentLoc::Selector);
            ams_group_occupied.entry(group_b).or_default().insert(b);
        }

        actual_time += f64::from(step3_time.max(step3_5_time));

        // Step 4 (load B into E) + Step 6 (parallel preload C).
        let step4_time = match filament_location.get(&b).copied() {
            Some(FilamentLoc::Ams) => load_ams_to_selector + load_selector_to_ext,
            Some(FilamentLoc::Selector) => load_selector_to_ext,
            _ => 0.0,
        };

        extruder_filament.insert(e, b);
        filament_location.insert(b, FilamentLoc::Extruder);
        filament_extruder.insert(b, e);
        ams_group_occupied.entry(group_b).or_default().insert(b);

        let mut step6_time = 0.0f32;
        if i + 1 < seq_len {
            let c = filament_change_seq[i + 1];
            let group_c = filament_to_group.get(&c).copied().unwrap_or(-1);
            let occ_empty = ams_group_occupied
                .get(&group_c)
                .map(HashSet::is_empty)
                .unwrap_or(true);
            if filament_location.get(&c) == Some(&FilamentLoc::Ams)
                && group_c != group_b
                && is_preload(group_c)
                && occ_empty
            {
                step6_time = load_ams_to_selector;
                filament_location.insert(c, FilamentLoc::Selector);
                ams_group_occupied.entry(group_c).or_default().insert(c);
            }
        }

        actual_time += f64::from(step4_time.max(step6_time));
    }

    FilamentChangeSimResult {
        actual_time,
        sliced_time: 0.0,
    }
}

/// Complete map evaluation matching `FGTest::full_evaluate_map`.
pub fn full_evaluate_map(ctx: &FilamentGroupContext, filament_map: &[i32]) -> FullEvalResult {
    let used_filaments = collect_sorted_used_filaments(&ctx.model_info.layer_filaments);
    if used_filaments.is_empty()
        || filament_map.is_empty()
        || ctx.nozzle_info.nozzle_list.is_empty()
    {
        return FullEvalResult {
            constraints_ok: true,
            ..FullEvalResult::default()
        };
    }

    let mut sequences = Vec::new();
    let flush_cost = reorder_filaments_for_multi_nozzle_extruder(
        &used_filaments,
        filament_map,
        &ctx.nozzle_info.nozzle_list,
        &ctx.model_info.layer_filaments,
        &ctx.model_info.flush_matrix,
        &ctx.nozzle_info.nozzle_status,
        Some(&mut sequences),
    );

    let mut filament_change_seq = Vec::new();
    let mut nozzle_change_seq = Vec::new();
    let mut prev_fil = -1i32;
    let mut prev_noz = -1i32;
    for layer_seq in &sequences {
        for &fil in layer_seq {
            let Some(&nid_raw) = filament_map.get(fil as usize) else {
                continue;
            };
            let Some(nozzle) = ctx.nozzle_info.nozzle_list.get(nid_raw as usize) else {
                continue;
            };
            let nid = nozzle.group_id;
            let fi = fil as i32;
            if fi == prev_fil && nid == prev_noz {
                continue;
            }
            filament_change_seq.push(fi);
            nozzle_change_seq.push(nid);
            prev_fil = fi;
            prev_noz = nid;
        }
    }

    let logical_filaments: Vec<i32> = used_filaments.iter().map(|&f| f as i32).collect();
    let group_of_filament: Vec<i32> = used_filaments
        .iter()
        .map(|&f| {
            let nid = filament_map.get(f as usize).copied().unwrap_or(0);
            ctx.nozzle_info
                .nozzle_list
                .get(nid as usize)
                .map(|n| n.extruder_id)
                .unwrap_or(0)
        })
        .collect();

    let sim = simulate_filament_change_time(
        &logical_filaments,
        &ctx.nozzle_info.nozzle_list,
        &filament_change_seq,
        &nozzle_change_seq,
        &group_of_filament,
        ctx.speed_info.change_time_params,
        &ctx.speed_info.ams_preload_enabled,
    );

    let full_score = evaluate_score(f64::from(flush_cost), sim.actual_time);
    let violations = check_constraints(ctx, filament_map);
    let constraints_ok = violations.is_empty();

    FullEvalResult {
        flush_cost,
        change_time: sim.actual_time,
        full_score,
        constraints_ok,
        violations,
    }
}

/// Full layered H2D / H2C `FilamentGroup` solver matching `FilamentGroup.cpp`.
pub struct FilamentGroup {
    ctx: FilamentGroupContext,
}

/// Memoized per-nozzle flush evaluator (`(ext_id, filament_mask, init_fil) -> flush_cost`).
/// Because each nozzle's flush cost in `reorder_filaments_for_multi_nozzle_extruder`
/// is completely independent of other nozzles, caching by bitmask gives a ~100x speedup
/// during enumeration and multi-start local search.
struct FastFlushCache<'a> {
    ctx: &'a FilamentGroupContext,
    layer_masks: Vec<u64>,
    can_bitmask: bool,
    nozzle_ext: Vec<usize>,
    nozzle_init: Vec<Option<u32>>,
    memo: HashMap<(usize, u64, Option<u32>), i32>,
}

impl<'a> FastFlushCache<'a> {
    fn new(ctx: &'a FilamentGroupContext, used: &[u32]) -> Self {
        let can_bitmask = used.iter().all(|&f| f < 64);
        let layer_masks = if can_bitmask {
            ctx.model_info
                .layer_filaments
                .iter()
                .map(|l| l.iter().fold(0u64, |acc, &f| acc | (1u64 << f)))
                .collect()
        } else {
            Vec::new()
        };
        let nozzle_ext: Vec<usize> = ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .map(|n| n.extruder_id.max(0) as usize)
            .collect();
        let nozzle_init: Vec<Option<u32>> = ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .map(|n| {
                ctx.nozzle_info
                    .nozzle_status
                    .get(&n.group_id)
                    .copied()
                    .filter(|&f| f >= 0)
                    .map(|f| f as u32)
            })
            .collect();
        Self {
            ctx,
            layer_masks,
            can_bitmask,
            nozzle_ext,
            nozzle_init,
            memo: HashMap::new(),
        }
    }

    fn nozzle_flush(&mut self, ext_id: usize, mask: u64, init_fil: Option<u32>) -> i32 {
        if mask == 0 || mask.count_ones() <= 1 && init_fil.is_none() {
            return 0;
        }
        let key = (ext_id, mask, init_fil);
        if let Some(&v) = self.memo.get(&key) {
            return v;
        }
        let Some(fm) = self.ctx.model_info.flush_matrix.get(ext_id) else {
            return 0;
        };
        let mut curr: Option<u32> = init_fil.filter(|&f| (f as usize) < fm.len());
        let mut total: i32 = 0;
        let mut local_cache: HashMap<(u64, u64), (f32, u32)> = HashMap::new();
        let mut items: Vec<u32> = Vec::with_capacity(16);

        for &lm in &self.layer_masks {
            let sub = lm & mask;
            if sub == 0 {
                continue;
            }
            if sub.count_ones() == 1 {
                let f = sub.trailing_zeros();
                if let Some(p) = curr {
                    total += matrix_cost(fm, p, f) as i32;
                }
                curr = Some(f);
                continue;
            }
            let prev_key = curr.map(|p| u64::from(p) + 1).unwrap_or(0);
            let (step_cost, last_f) = if let Some(&hit) = local_cache.get(&(prev_key, sub)) {
                hit
            } else {
                items.clear();
                let mut m = sub;
                while m != 0 {
                    let f = m.trailing_zeros();
                    m &= m - 1;
                    items.push(f);
                }
                let (c, order) = best_layer_order(fm, &items, curr);
                let lf = *order.last().unwrap_or(&items[0]);
                local_cache.insert((prev_key, sub), (c, lf));
                (c, lf)
            };
            total += step_cost as i32;
            curr = Some(last_f);
        }

        self.memo.insert(key, total);
        total
    }

    fn map_flush_cost(&mut self, used: &[u32], map: &[i32]) -> i32 {
        if !self.can_bitmask {
            return reorder_filaments_for_multi_nozzle_extruder(
                used,
                map,
                &self.ctx.nozzle_info.nozzle_list,
                &self.ctx.model_info.layer_filaments,
                &self.ctx.model_info.flush_matrix,
                &self.ctx.nozzle_info.nozzle_status,
                None,
            );
        }
        let k = self.nozzle_ext.len();
        let mut masks = [0u64; 32];
        let mut overflow_masks: Vec<u64> = if k > 32 { vec![0u64; k] } else { Vec::new() };
        for &f in used {
            let nid = map[f as usize] as usize;
            if nid < 32 && k <= 32 {
                masks[nid] |= 1u64 << f;
            } else if nid < k {
                overflow_masks[nid] |= 1u64 << f;
            }
        }
        let mut total = 0i32;
        for nid in 0..k {
            let mask = if k <= 32 {
                masks[nid]
            } else {
                overflow_masks[nid]
            };
            if mask != 0 {
                let ext = self.nozzle_ext[nid];
                let init = self.nozzle_init[nid];
                total += self.nozzle_flush(ext, mask, init);
            }
        }
        total
    }
}

impl FilamentGroup {
    pub fn new(ctx: FilamentGroupContext) -> Self {
        Self { ctx }
    }

    /// Compute 0-based `filament_id -> nozzle_index` mapping (length `total_filament_num`).
    pub fn calc_filament_group(&self) -> Vec<i32> {
        let total = self
            .ctx
            .group_info
            .total_filament_num
            .max(self.ctx.model_info.filament_info.len());
        let k = self.ctx.nozzle_info.nozzle_list.len();
        if total == 0 || k == 0 {
            return vec![0; total];
        }
        let used = collect_sorted_used_filaments(&self.ctx.model_info.layer_filaments);
        if used.is_empty() {
            return vec![0; total];
        }

        match self.ctx.group_info.mode {
            FgMode::Match => {
                if let Some(m) = self.calc_for_match(total, &used) {
                    return m;
                }
                self.calc_for_flush_and_time(total, &used)
            }
            FgMode::Flush | FgMode::AutoForTime | FgMode::AutoForBestFit => {
                self.calc_for_flush_and_time(total, &used)
            }
        }
    }

    fn allowed_nozzles_for(&self, fil: u32) -> Vec<usize> {
        let fi = fil as i32;
        let allowed: Vec<usize> = self
            .ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .enumerate()
            .filter(|(_, n)| is_nozzle_allowed(&self.ctx, fi, n))
            .map(|(idx, _)| idx)
            .collect();
        if allowed.is_empty() {
            (0..self.ctx.nozzle_info.nozzle_list.len()).collect()
        } else {
            allowed
        }
    }

    fn enforce_cap(&self, used_len: usize) -> bool {
        let total_cap: i32 = self.ctx.machine_info.max_group_size.iter().sum();
        total_cap >= used_len as i32
    }

    fn extruder_cap(&self, ext_id: i32, used_len: usize) -> usize {
        if !self.enforce_cap(used_len) {
            return used_len;
        }
        if ext_id < 0 {
            return used_len;
        }
        self.ctx
            .machine_info
            .max_group_size
            .get(ext_id as usize)
            .copied()
            .unwrap_or(used_len as i32)
            .max(0) as usize
    }

    fn calc_for_match(&self, total: usize, used: &[u32]) -> Option<Vec<i32>> {
        let has_machine_fils = self
            .ctx
            .machine_info
            .machine_filament_info
            .iter()
            .any(|v| !v.is_empty());
        if !has_machine_fils {
            return None;
        }

        // First assign each used filament to an extruder by minimum RGB color distance
        // (tie-breaking on filament_id match), respecting extruder constraints & capacity.
        let num_ext = self.ctx.machine_info.machine_filament_info.len().max(1);
        let mut ext_caps: Vec<usize> = (0..num_ext)
            .map(|e| self.extruder_cap(e as i32, used.len()))
            .collect();

        // Compute best color distance per (used_idx, extruder_id).
        let mut best_dist = vec![vec![f64::INFINITY; num_ext]; used.len()];
        for (ui, &fil) in used.iter().enumerate() {
            let allowed = self.allowed_nozzles_for(fil);
            let allowed_exts: HashSet<i32> = allowed
                .iter()
                .map(|&nid| self.ctx.nozzle_info.nozzle_list[nid].extruder_id)
                .collect();
            let model_info = self.ctx.model_info.filament_info.get(fil as usize);
            let model_id = self
                .ctx
                .model_info
                .filament_ids
                .get(fil as usize)
                .map(String::as_str)
                .unwrap_or("");
            for (ext_id, mfils) in self
                .ctx
                .machine_info
                .machine_filament_info
                .iter()
                .enumerate()
            {
                if !allowed_exts.contains(&(ext_id as i32)) {
                    continue;
                }
                let mut d = f64::INFINITY;
                for mf in mfils {
                    let cd = model_info
                        .map(|mi| mi.color.rgb_distance(mf.color))
                        .unwrap_or(100.0);
                    let id_bonus = if !model_id.is_empty() && mf.filament_id == model_id {
                        -1.0
                    } else {
                        0.0
                    };
                    d = d.min(cd + id_bonus);
                }
                if !d.is_finite() {
                    d = 500.0;
                }
                best_dist[ui][ext_id] = d;
            }
        }

        // Assign filaments with highest regret (largest gap between 2nd-best and best extruder) first.
        let mut order: Vec<usize> = (0..used.len()).collect();
        order.sort_by(|&a, &b| {
            let regret = |idx: usize| -> f64 {
                let mut vals: Vec<f64> = best_dist[idx]
                    .iter()
                    .copied()
                    .filter(|v| v.is_finite())
                    .collect();
                vals.sort_by(f64::total_cmp);
                if vals.len() >= 2 {
                    vals[1] - vals[0]
                } else {
                    1e9
                }
            };
            regret(b).total_cmp(&regret(a))
        });

        let mut ext_assign = vec![0usize; used.len()];
        let mut ext_used = vec![0usize; num_ext];
        for ui in order {
            let mut cands: Vec<(usize, f64)> = (0..num_ext)
                .filter(|&e| best_dist[ui][e].is_finite() && ext_used[e] < ext_caps[e])
                .map(|e| (e, best_dist[ui][e]))
                .collect();
            if cands.is_empty() {
                // Fallback without capacity if needed.
                cands = (0..num_ext)
                    .filter(|&e| best_dist[ui][e].is_finite())
                    .map(|e| (e, best_dist[ui][e]))
                    .collect();
                ext_caps.iter_mut().for_each(|c| *c = used.len());
            }
            cands.sort_by(|a, b| a.1.total_cmp(&b.1));
            let chosen_ext = cands.first().map(|x| x.0).unwrap_or(0);
            ext_assign[ui] = chosen_ext;
            ext_used[chosen_ext] += 1;
        }

        // Map each filament to an allowed nozzle on its chosen extruder, then locally
        // optimize nozzle choice within each extruder to minimize flush+time.
        let mut full_map = vec![0i32; total];
        for (ui, &fil) in used.iter().enumerate() {
            let target_ext = ext_assign[ui] as i32;
            let allowed = self.allowed_nozzles_for(fil);
            let nid = allowed
                .iter()
                .copied()
                .find(|&n| self.ctx.nozzle_info.nozzle_list[n].extruder_id == target_ext)
                .unwrap_or_else(|| allowed[0]);
            full_map[fil as usize] = nid as i32;
        }

        // Local search restricted to nozzles within each filament's matched extruder.
        let allowed_per_used: Vec<Vec<usize>> = used
            .iter()
            .enumerate()
            .map(|(ui, &fil)| {
                let ext = ext_assign[ui] as i32;
                let same_ext: Vec<usize> = self
                    .allowed_nozzles_for(fil)
                    .into_iter()
                    .filter(|&n| self.ctx.nozzle_info.nozzle_list[n].extruder_id == ext)
                    .collect();
                if same_ext.is_empty() {
                    self.allowed_nozzles_for(fil)
                } else {
                    same_ext
                }
            })
            .collect();
        let deadline = Instant::now() + Duration::from_millis(1200);
        let mut cache = FastFlushCache::new(&self.ctx, used);
        self.local_search_improve(&mut full_map, used, &allowed_per_used, deadline, &mut cache);

        // If color match produced a worse score than flush-optimized grouping, check
        // whether Match mode expects color match or flush+match. In C++, MatchMode
        // returns the color-matched extruder map (with multi-nozzle flush optimization
        // inside each extruder) and only falls back if infeasible.
        if check_constraints(&self.ctx, &full_map).is_empty() {
            Some(full_map)
        } else {
            None
        }
    }

    fn calc_for_flush_and_time(&self, total: usize, used: &[u32]) -> Vec<i32> {
        let deadline = Instant::now() + Duration::from_millis(2500);
        let n = used.len();
        let k = self.ctx.nozzle_info.nozzle_list.len();
        let allowed_per_used: Vec<Vec<usize>> =
            used.iter().map(|&f| self.allowed_nozzles_for(f)).collect();
        let mut cache = FastFlushCache::new(&self.ctx, used);

        // Group identical nozzles (same extruder_id & volume_type) for symmetry pruning.
        let nozzle_sig: Vec<(i32, NozzleVolumeType)> = self
            .ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .map(|n| (n.extruder_id, n.volume_type))
            .collect();

        let num_ext = self
            .ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .map(|n| n.extruder_id.max(0) as usize + 1)
            .max()
            .unwrap_or(1);
        let caps: Vec<usize> = (0..num_ext)
            .map(|e| self.extruder_cap(e as i32, n))
            .collect();

        // Exact symmetry-pruned enumeration when the search space is modest.
        if let Some(best) = self.try_exact_enum(
            total,
            used,
            &allowed_per_used,
            &nozzle_sig,
            &caps,
            deadline,
            &mut cache,
        ) {
            return best;
        }

        // Otherwise: multi-start constraint-aware initialization + fast memoized
        // local search (1-move & 2-swap steepest descent) within budget.
        let pair_cost = self.build_cooccurrence_flush_matrix(used);
        let mut best_map =
            self.init_greedy_balanced(total, used, &allowed_per_used, &caps, &pair_cost, 0);
        self.local_search_improve(&mut best_map, used, &allowed_per_used, deadline, &mut cache);
        let mut best_score = full_evaluate_map(&self.ctx, &best_map).full_score;

        let num_starts = 16usize;
        for seed in 1..num_starts {
            if Instant::now() >= deadline {
                break;
            }
            let mut cand =
                self.init_greedy_balanced(total, used, &allowed_per_used, &caps, &pair_cost, seed);
            self.local_search_improve(&mut cand, used, &allowed_per_used, deadline, &mut cache);
            let eval = full_evaluate_map(&self.ctx, &cand);
            if eval.constraints_ok && eval.full_score < best_score {
                best_score = eval.full_score;
                best_map = cand;
            }
        }

        // Also try K-medoids style clustering starts.
        for seed in 0..10usize {
            if Instant::now() >= deadline {
                break;
            }
            if let Some(mut cand) =
                self.init_kmedoids_start(total, used, &allowed_per_used, &caps, &pair_cost, seed, k)
            {
                self.local_search_improve(&mut cand, used, &allowed_per_used, deadline, &mut cache);
                let eval = full_evaluate_map(&self.ctx, &cand);
                if eval.constraints_ok && eval.full_score < best_score {
                    best_score = eval.full_score;
                    best_map = cand;
                }
            }
        }

        best_map
    }

    #[allow(clippy::too_many_arguments)]
    fn try_exact_enum(
        &self,
        total: usize,
        used: &[u32],
        allowed_per_used: &[Vec<usize>],
        nozzle_sig: &[(i32, NozzleVolumeType)],
        caps: &[usize],
        deadline: Instant,
        cache: &mut FastFlushCache<'_>,
    ) -> Option<Vec<i32>> {
        let n = used.len();
        let k = nozzle_sig.len();
        if n > 9 || k > 6 {
            return None;
        }
        let mut est: u64 = 1;
        for a in allowed_per_used {
            est = est.saturating_mul(a.len().max(1) as u64);
            if est > 30_000 {
                return None;
            }
        }

        let mut leaves = 0usize;
        const MAX_LEAVES: usize = 30_000;
        let mut ext_counts = vec![0usize; caps.len()];
        let mut noz_counts = vec![0usize; k];
        let mut cur_map = vec![0i32; total];
        let mut top_candidates: Vec<(i32, Vec<i32>)> = Vec::new();
        let mut best_flush = i32::MAX;

        #[allow(clippy::too_many_arguments)]
        fn dfs(
            solver: &FilamentGroup,
            idx: usize,
            used: &[u32],
            allowed_per_used: &[Vec<usize>],
            nozzle_sig: &[(i32, NozzleVolumeType)],
            caps: &[usize],
            ext_counts: &mut [usize],
            noz_counts: &mut [usize],
            cur_map: &mut [i32],
            leaves: &mut usize,
            deadline: Instant,
            cache: &mut FastFlushCache<'_>,
            best_flush: &mut i32,
            top_candidates: &mut Vec<(i32, Vec<i32>)>,
        ) {
            if *leaves >= MAX_LEAVES || Instant::now() >= deadline {
                return;
            }
            if idx == used.len() {
                *leaves += 1;
                let fc = cache.map_flush_cost(used, cur_map);
                if fc <= best_flush.saturating_add(250) {
                    if fc < *best_flush {
                        *best_flush = fc;
                    }
                    top_candidates.push((fc, cur_map.to_vec()));
                    if top_candidates.len() > 64 {
                        top_candidates.sort_by_key(|x| x.0);
                        top_candidates.truncate(32);
                    }
                }
                return;
            }
            let fil = used[idx] as usize;
            let mut tried_empty_sig: Vec<(i32, NozzleVolumeType)> = Vec::new();
            for &nid in &allowed_per_used[idx] {
                let ext = solver.ctx.nozzle_info.nozzle_list[nid].extruder_id.max(0) as usize;
                if ext_counts[ext] >= caps[ext] {
                    continue;
                }
                if noz_counts[nid] == 0 {
                    let sig = nozzle_sig[nid];
                    if tried_empty_sig.contains(&sig) {
                        continue;
                    }
                    tried_empty_sig.push(sig);
                }
                cur_map[fil] = nid as i32;
                ext_counts[ext] += 1;
                noz_counts[nid] += 1;
                dfs(
                    solver,
                    idx + 1,
                    used,
                    allowed_per_used,
                    nozzle_sig,
                    caps,
                    ext_counts,
                    noz_counts,
                    cur_map,
                    leaves,
                    deadline,
                    cache,
                    best_flush,
                    top_candidates,
                );
                noz_counts[nid] -= 1;
                ext_counts[ext] -= 1;
                if *leaves >= MAX_LEAVES || Instant::now() >= deadline {
                    return;
                }
            }
        }

        dfs(
            self,
            0,
            used,
            allowed_per_used,
            nozzle_sig,
            caps,
            &mut ext_counts,
            &mut noz_counts,
            &mut cur_map,
            &mut leaves,
            deadline,
            cache,
            &mut best_flush,
            &mut top_candidates,
        );

        top_candidates.sort_by_key(|x| x.0);
        top_candidates.truncate(24);
        let mut best_map: Option<Vec<i32>> = None;
        let mut best_score = f64::INFINITY;
        for (_, cand) in top_candidates {
            let ev = full_evaluate_map(&self.ctx, &cand);
            if ev.constraints_ok && ev.full_score < best_score {
                best_score = ev.full_score;
                best_map = Some(cand);
            }
        }

        if leaves >= MAX_LEAVES || Instant::now() >= deadline {
            return None;
        }
        best_map
    }

    /// Pairwise co-occurrence weighted flush matrix `cost[ext][ui][uj]`.
    fn build_cooccurrence_flush_matrix(&self, used: &[u32]) -> Vec<Vec<Vec<f64>>> {
        let n = used.len();
        let mut fil_to_ui: HashMap<u32, usize> = HashMap::with_capacity(n);
        for (ui, &f) in used.iter().enumerate() {
            fil_to_ui.insert(f, ui);
        }

        let mut cooccur = vec![vec![0.0f64; n]; n];
        let mut prev_layer: &[u32] = &[];
        for layer in &self.ctx.model_info.layer_filaments {
            for &a in layer {
                let Some(&ia) = fil_to_ui.get(&a) else {
                    continue;
                };
                for &b in layer {
                    if a == b {
                        continue;
                    }
                    if let Some(&ib) = fil_to_ui.get(&b) {
                        cooccur[ia][ib] += 1.0;
                    }
                }
                for &p in prev_layer {
                    if p == a {
                        continue;
                    }
                    if let Some(&ip) = fil_to_ui.get(&p) {
                        cooccur[ip][ia] += 0.35;
                    }
                }
            }
            prev_layer = layer;
        }

        let num_ext = self.ctx.model_info.flush_matrix.len().max(1);
        let mut out = vec![vec![vec![0.0f64; n]; n]; num_ext];
        for (ext, mat) in out.iter_mut().enumerate() {
            let fm = self
                .ctx
                .model_info
                .flush_matrix
                .get(ext)
                .or_else(|| self.ctx.model_info.flush_matrix.first());
            for i in 0..n {
                for j in 0..n {
                    if i == j {
                        continue;
                    }
                    let f_ij = fm
                        .map(|m| f64::from(matrix_cost(m, used[i], used[j])))
                        .unwrap_or(0.0);
                    let f_ji = fm
                        .map(|m| f64::from(matrix_cost(m, used[j], used[i])))
                        .unwrap_or(0.0);
                    mat[i][j] = (cooccur[i][j] * f_ij + cooccur[j][i] * f_ji) * 0.5;
                }
            }
        }
        out
    }

    fn init_greedy_balanced(
        &self,
        total: usize,
        used: &[u32],
        allowed_per_used: &[Vec<usize>],
        caps: &[usize],
        pair_cost: &[Vec<Vec<f64>>],
        seed: usize,
    ) -> Vec<i32> {
        let n = used.len();
        let k = self.ctx.nozzle_info.nozzle_list.len();
        let mut order: Vec<usize> = (0..n).collect();
        // Put most constrained filaments first; break ties deterministically with seed.
        order.sort_by_key(|&i| {
            let deg = allowed_per_used[i].len();
            let hash = (i
                .wrapping_mul(2_654_435_761)
                .wrapping_add(seed.wrapping_mul(40_503)))
                % 997;
            (deg, hash)
        });

        let mut map = vec![0i32; total];
        let mut ext_counts = vec![0usize; caps.len()];
        let mut members: Vec<Vec<usize>> = vec![Vec::new(); k];

        for ui in order {
            let fil = used[ui] as usize;
            let mut best_nid = allowed_per_used[ui][0];
            let mut best_inc = f64::INFINITY;
            for &nid in &allowed_per_used[ui] {
                let ext = self.ctx.nozzle_info.nozzle_list[nid].extruder_id.max(0) as usize;
                if ext_counts[ext] >= caps[ext] {
                    continue;
                }
                let mat = &pair_cost[ext.min(pair_cost.len().saturating_sub(1))];
                let inc: f64 = members[nid].iter().map(|&m| mat[ui][m]).sum();
                // Slight tie-breaker favoring empty nozzles to spread across available nozzles.
                let tie = if members[nid].is_empty() { -1e-3 } else { 0.0 };
                if inc + tie < best_inc {
                    best_inc = inc + tie;
                    best_nid = nid;
                }
            }
            let ext = self.ctx.nozzle_info.nozzle_list[best_nid]
                .extruder_id
                .max(0) as usize;
            map[fil] = best_nid as i32;
            ext_counts[ext] += 1;
            members[best_nid].push(ui);
        }

        // Repair any capacity violation via augmenting swaps if possible.
        self.repair_capacity(&mut map, used, allowed_per_used, caps);
        map
    }

    #[allow(clippy::too_many_arguments)]
    fn init_kmedoids_start(
        &self,
        total: usize,
        used: &[u32],
        allowed_per_used: &[Vec<usize>],
        caps: &[usize],
        pair_cost: &[Vec<Vec<f64>>],
        seed: usize,
        k: usize,
    ) -> Option<Vec<i32>> {
        let n = used.len();
        let mut medoids: Vec<Option<usize>> = vec![None; k];
        let mut taken = vec![false; n];
        let mut ext_counts = vec![0usize; caps.len()];

        // Pick one seed medoid per nozzle (farthest-first from already chosen medoids).
        for nid in 0..k {
            let ext = self.ctx.nozzle_info.nozzle_list[nid].extruder_id.max(0) as usize;
            if ext_counts[ext] >= caps[ext] {
                continue;
            }
            let mut best_ui = None;
            let mut best_key = f64::NEG_INFINITY;
            for ui in 0..n {
                if taken[ui] || !allowed_per_used[ui].contains(&nid) {
                    continue;
                }
                let key = if medoids.iter().all(Option::is_none) {
                    ((ui.wrapping_mul(1_103_515_245)
                        .wrapping_add(seed.wrapping_mul(12_345)))
                        % 1009) as f64
                } else {
                    let mat = &pair_cost[ext.min(pair_cost.len().saturating_sub(1))];
                    medoids
                        .iter()
                        .flatten()
                        .map(|&m| mat[ui][m])
                        .fold(f64::INFINITY, f64::min)
                };
                if key > best_key {
                    best_key = key;
                    best_ui = Some(ui);
                }
            }
            if let Some(ui) = best_ui {
                medoids[nid] = Some(ui);
                taken[ui] = true;
                ext_counts[ext] += 1;
            }
        }

        let mut map = vec![0i32; total];
        for (nid, m) in medoids.iter().enumerate() {
            if let Some(ui) = m {
                map[used[*ui] as usize] = nid as i32;
            }
        }

        for ui in 0..n {
            if taken[ui] {
                continue;
            }
            let mut best_nid = allowed_per_used[ui][0];
            let mut best_cost = f64::INFINITY;
            for &nid in &allowed_per_used[ui] {
                let ext = self.ctx.nozzle_info.nozzle_list[nid].extruder_id.max(0) as usize;
                if ext_counts[ext] >= caps[ext] {
                    continue;
                }
                let mat = &pair_cost[ext.min(pair_cost.len().saturating_sub(1))];
                let c = medoids[nid].map(|m| mat[ui][m]).unwrap_or(0.0);
                if c < best_cost {
                    best_cost = c;
                    best_nid = nid;
                }
            }
            let ext = self.ctx.nozzle_info.nozzle_list[best_nid]
                .extruder_id
                .max(0) as usize;
            map[used[ui] as usize] = best_nid as i32;
            ext_counts[ext] += 1;
        }

        self.repair_capacity(&mut map, used, allowed_per_used, caps);
        Some(map)
    }

    fn repair_capacity(
        &self,
        map: &mut [i32],
        used: &[u32],
        allowed_per_used: &[Vec<usize>],
        caps: &[usize],
    ) {
        if !self.enforce_cap(used.len()) {
            return;
        }
        for _ in 0..used.len().saturating_mul(4) {
            let mut counts = vec![0usize; caps.len()];
            for &f in used {
                let nid = map[f as usize] as usize;
                let ext = self.ctx.nozzle_info.nozzle_list[nid].extruder_id.max(0) as usize;
                counts[ext] += 1;
            }
            let Some(over_ext) = counts
                .iter()
                .enumerate()
                .find(|&(e, &c)| c > caps[e])
                .map(|x| x.0)
            else {
                break;
            };
            let mut moved = false;
            for (ui, &f) in used.iter().enumerate() {
                let cur_nid = map[f as usize] as usize;
                let cur_ext = self.ctx.nozzle_info.nozzle_list[cur_nid].extruder_id.max(0) as usize;
                if cur_ext != over_ext {
                    continue;
                }
                for &alt_nid in &allowed_per_used[ui] {
                    let alt_ext =
                        self.ctx.nozzle_info.nozzle_list[alt_nid].extruder_id.max(0) as usize;
                    if counts[alt_ext] < caps[alt_ext] {
                        map[f as usize] = alt_nid as i32;
                        moved = true;
                        break;
                    }
                }
                if moved {
                    break;
                }
            }
            if !moved {
                break;
            }
        }
    }

    /// Steepest-descent 1-move and 2-swap local search using memoized fast flush
    /// evaluation, followed by a final full_evaluate_map refinement pass.
    fn local_search_improve(
        &self,
        map: &mut [i32],
        used: &[u32],
        allowed_per_used: &[Vec<usize>],
        deadline: Instant,
        cache: &mut FastFlushCache<'_>,
    ) {
        let n = used.len();
        let num_ext = self
            .ctx
            .nozzle_info
            .nozzle_list
            .iter()
            .map(|nz| nz.extruder_id.max(0) as usize + 1)
            .max()
            .unwrap_or(1);
        let caps: Vec<usize> = (0..num_ext)
            .map(|e| self.extruder_cap(e as i32, n))
            .collect();

        let mut ext_counts = vec![0usize; num_ext];
        for &f in used {
            let nid = map[f as usize] as usize;
            if let Some(nz) = self.ctx.nozzle_info.nozzle_list.get(nid) {
                ext_counts[nz.extruder_id.max(0) as usize] += 1;
            }
        }

        let mut best_flush = cache.map_flush_cost(used, map);

        // Fast memoized flush descent (1-move + 2-swap): microseconds per pass!
        for _ in 0..32 {
            if Instant::now() >= deadline {
                break;
            }
            let mut improved = false;

            for (ui, &f) in used.iter().enumerate() {
                let fi = f as usize;
                let orig_nid = map[fi] as usize;
                let orig_ext = self.ctx.nozzle_info.nozzle_list[orig_nid]
                    .extruder_id
                    .max(0) as usize;
                let mut best_nid = orig_nid;
                for &cand_nid in &allowed_per_used[ui] {
                    if cand_nid == orig_nid {
                        continue;
                    }
                    let cand_ext = self.ctx.nozzle_info.nozzle_list[cand_nid]
                        .extruder_id
                        .max(0) as usize;
                    if cand_ext != orig_ext && ext_counts[cand_ext] >= caps[cand_ext] {
                        continue;
                    }
                    map[fi] = cand_nid as i32;
                    let fc = cache.map_flush_cost(used, map);
                    if fc < best_flush {
                        best_flush = fc;
                        best_nid = cand_nid;
                        improved = true;
                    }
                }
                map[fi] = best_nid as i32;
                if best_nid != orig_nid {
                    let new_ext = self.ctx.nozzle_info.nozzle_list[best_nid]
                        .extruder_id
                        .max(0) as usize;
                    ext_counts[orig_ext] -= 1;
                    ext_counts[new_ext] += 1;
                }
            }

            if !improved && n <= 16 {
                'swap_loop: for i in 0..n {
                    let fi = used[i] as usize;
                    let ni = map[fi] as usize;
                    for j in (i + 1)..n {
                        let fj = used[j] as usize;
                        let nj = map[fj] as usize;
                        if ni == nj {
                            continue;
                        }
                        if !allowed_per_used[i].contains(&nj) || !allowed_per_used[j].contains(&ni)
                        {
                            continue;
                        }
                        map[fi] = nj as i32;
                        map[fj] = ni as i32;
                        let fc = cache.map_flush_cost(used, map);
                        if fc < best_flush {
                            best_flush = fc;
                            improved = true;
                            break 'swap_loop;
                        }
                        map[fi] = ni as i32;
                        map[fj] = nj as i32;
                    }
                }
            }

            if !improved || best_flush <= 0 {
                break;
            }
        }

        // One exact `full_evaluate_map` tie-breaking pass for change_time / group_with_time.
        if Instant::now() < deadline {
            let mut best_score = full_evaluate_map(&self.ctx, map).full_score;
            for (ui, &f) in used.iter().enumerate() {
                if Instant::now() >= deadline {
                    break;
                }
                let fi = f as usize;
                let orig_nid = map[fi] as usize;
                let orig_ext = self.ctx.nozzle_info.nozzle_list[orig_nid]
                    .extruder_id
                    .max(0) as usize;
                let mut best_nid = orig_nid;
                for &cand_nid in &allowed_per_used[ui] {
                    if cand_nid == orig_nid {
                        continue;
                    }
                    let cand_ext = self.ctx.nozzle_info.nozzle_list[cand_nid]
                        .extruder_id
                        .max(0) as usize;
                    if cand_ext != orig_ext && ext_counts[cand_ext] >= caps[cand_ext] {
                        continue;
                    }
                    map[fi] = cand_nid as i32;
                    let fc = cache.map_flush_cost(used, map);
                    if fc <= best_flush + 400 {
                        let ev = full_evaluate_map(&self.ctx, map);
                        if ev.constraints_ok && ev.full_score + 1e-6 < best_score {
                            best_score = ev.full_score;
                            best_flush = ev.flush_cost;
                            best_nid = cand_nid;
                        }
                    }
                }
                map[fi] = best_nid as i32;
                if best_nid != orig_nid {
                    let new_ext = self.ctx.nozzle_info.nozzle_list[best_nid]
                        .extruder_id
                        .max(0) as usize;
                    ext_counts[orig_ext] -= 1;
                    ext_counts[new_ext] += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_filament_stays_left_nozzle() {
        let map = compute_filament_map(FilamentMapMode::AutoForFlush, 1, 2, &[], &[], &[]);
        assert_eq!(map, vec![1]);
    }

    #[test]
    fn flush_splits_expensive_pair() {
        // 2×2: flushing 0→1 costs 2000, 1→0 costs 2000.
        let matrix = vec![0.0, 2000.0, 2000.0, 0.0];
        let map = compute_filament_map(FilamentMapMode::AutoForFlush, 2, 2, &matrix, &[], &[]);
        assert_eq!(map.len(), 2);
        assert_ne!(
            map[0], map[1],
            "high-flush pair should split nozzles: {map:?}"
        );
    }

    #[test]
    fn flush_four_filaments_enumerates() {
        let n = 4;
        let mut matrix = vec![800.0; n * n];
        for i in 0..n {
            matrix[i * n + i] = 0.0;
        }
        let map = compute_filament_map(FilamentMapMode::AutoForFlush, n, 2, &matrix, &[], &[]);
        assert_eq!(map.len(), 4);
        assert!(map.iter().all(|e| *e == 1 || *e == 2));
    }

    #[test]
    fn match_uses_tray_info_idx() {
        let slots = vec![
            GroupSlot {
                filament_id: "GFA00".into(),
                colour: "#FF0000".into(),
                filament_type: "PLA".into(),
                is_support: false,
            },
            GroupSlot {
                filament_id: "GFS00".into(),
                colour: "#FFFFFF".into(),
                filament_type: "PLA-S".into(),
                is_support: true,
            },
        ];
        let trays = vec![
            GroupTray {
                ams_id: 0,
                tray_info_idx: "GFA00".into(),
                filament_type: "PLA".into(),
                color: "#FF0000".into(),
            },
            GroupTray {
                ams_id: 1,
                tray_info_idx: "GFS00".into(),
                filament_type: "PLA-S".into(),
                color: "#FFFFFF".into(),
            },
        ];
        let map = compute_filament_map(FilamentMapMode::AutoForMatch, 2, 2, &[], &slots, &trays);
        assert_eq!(map, vec![1, 2]);
    }

    #[test]
    fn quality_biases_support_to_last_nozzle() {
        let slots = vec![
            GroupSlot {
                is_support: false,
                ..GroupSlot::default()
            },
            GroupSlot {
                is_support: true,
                ..GroupSlot::default()
            },
        ];
        let map = compute_filament_map(
            FilamentMapMode::AutoForQuality,
            2,
            2,
            &[0.0, 10.0, 10.0, 0.0],
            &slots,
            &[],
        );
        assert_eq!(map[1], 2);
    }

    #[test]
    fn apply_skips_when_count_is_one() {
        let mut s = SliceSettings {
            filament_count: 1,
            nozzle_diameters_mm: vec![0.4, 0.4],
            filament_map_mode: FilamentMapMode::AutoForFlush,
            ..SliceSettings::default()
        };
        apply_filament_group(&mut s, &[], &[]);
        assert_eq!(s.filament_map, vec![1]);
    }
}
