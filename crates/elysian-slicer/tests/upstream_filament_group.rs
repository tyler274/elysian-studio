//! Upstream Bambu Studio `tests/filament_group/` golden + property conformance suite.
//!
//! Runs hermetically against all 25 upstream JSON fixtures copied into
//! `tests/fixtures/filament_group/config_{a,b,c}/*.json` plus all 60 seeded
//! property cases matching `filament_group_regression_main.cpp`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use elysian_slicer::filament_group::{
    collect_sorted_used_filaments, full_evaluate_map, is_constraint_feasible, FgColor,
    FgFilamentInfo, FgGroupInfo, FgMachineFilamentInfo, FgMachineInfo, FgMode, FgModelInfo,
    FgNozzleInfo, FgSpeedInfo, FgStrategy, FilamentChangeTimeParams, FilamentGroup,
    FilamentGroupContext, FilamentUsageType, FlushMatrix, NozzleInfo, NozzleVolumeType,
};

// ---------------------------------------------------------------------------
// Minimal zero-dependency JSON parser (so Cargo.toml stays untouched)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    fn parse(src: &str) -> Self {
        let mut p = Parser {
            b: src.as_bytes(),
            i: 0,
        };
        let v = p.val();
        p.ws();
        assert_eq!(p.i, p.b.len(), "trailing JSON at byte {}", p.i);
        v
    }

    fn obj(&self) -> &BTreeMap<String, Json> {
        match self {
            Json::Obj(m) => m,
            other => panic!("expected JSON object, got {other:?}"),
        }
    }

    fn arr(&self) -> &[Json] {
        match self {
            Json::Arr(v) => v,
            other => panic!("expected JSON array, got {other:?}"),
        }
    }

    fn str(&self) -> &str {
        match self {
            Json::Str(s) => s,
            other => panic!("expected JSON string, got {other:?}"),
        }
    }

    fn f64(&self) -> f64 {
        match self {
            Json::Num(n) => *n,
            other => panic!("expected JSON number, got {other:?}"),
        }
    }

    fn i32(&self) -> i32 {
        self.f64() as i32
    }

    fn u32(&self) -> u32 {
        self.f64() as u32
    }

    fn bool(&self) -> bool {
        match self {
            Json::Bool(b) => *b,
            other => panic!("expected JSON bool, got {other:?}"),
        }
    }

    fn get(&self, key: &str) -> &Json {
        self.obj()
            .get(key)
            .unwrap_or_else(|| panic!("missing JSON key {key:?}"))
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> u8 {
        self.b[self.i]
    }

    fn val(&mut self) -> Json {
        self.ws();
        match self.peek() {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => Json::Str(self.parse_str()),
            b't' => {
                self.i += 4;
                Json::Bool(true)
            }
            b'f' => {
                self.i += 5;
                Json::Bool(false)
            }
            b'n' => {
                self.i += 4;
                Json::Null
            }
            _ => self.parse_num(),
        }
    }

    fn parse_obj(&mut self) -> Json {
        self.i += 1;
        let mut map = BTreeMap::new();
        self.ws();
        if self.peek() == b'}' {
            self.i += 1;
            return Json::Obj(map);
        }
        loop {
            self.ws();
            let key = self.parse_str();
            self.ws();
            assert_eq!(self.b[self.i], b':');
            self.i += 1;
            let v = self.val();
            map.insert(key, v);
            self.ws();
            match self.b[self.i] {
                b',' => self.i += 1,
                b'}' => {
                    self.i += 1;
                    break;
                }
                c => panic!("unexpected byte {} in object", c as char),
            }
        }
        Json::Obj(map)
    }

    fn parse_arr(&mut self) -> Json {
        self.i += 1;
        let mut out = Vec::new();
        self.ws();
        if self.peek() == b']' {
            self.i += 1;
            return Json::Arr(out);
        }
        loop {
            out.push(self.val());
            self.ws();
            match self.b[self.i] {
                b',' => self.i += 1,
                b']' => {
                    self.i += 1;
                    break;
                }
                c => panic!("unexpected byte {} in array", c as char),
            }
        }
        Json::Arr(out)
    }

    fn parse_str(&mut self) -> String {
        assert_eq!(self.b[self.i], b'"');
        self.i += 1;
        let mut out = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            if c == b'"' {
                return out;
            }
            if c == b'\\' {
                let esc = self.b[self.i];
                self.i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => out.push(esc as char),
                }
            } else {
                out.push(c as char);
            }
        }
        panic!("unterminated JSON string")
    }

    fn parse_num(&mut self) -> Json {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(
                self.b[self.i],
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
            )
        {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).unwrap();
        Json::Num(
            s.parse::<f64>()
                .unwrap_or_else(|e| panic!("num {s:?}: {e}")),
        )
    }
}

struct GoldenCase {
    id: String,
    base_full_score: f64,
    base_constraints_ok: bool,
    ctx: FilamentGroupContext,
}

fn load_golden_case(path: &Path) -> GoldenCase {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let root = Json::parse(&text);
    let meta = root.get("metadata");
    let id = meta.get("id").str().to_string();
    let base = root.get("base_result");
    let base_full_score = base.get("full_score").f64();
    let base_constraints_ok = base.get("constraints_ok").bool();
    let ctx_j = root.get("context");

    let mi_j = ctx_j.get("model_info");
    let flush_matrix: Vec<FlushMatrix> = mi_j
        .get("flush_matrix")
        .arr()
        .iter()
        .map(|ext_m| {
            ext_m
                .arr()
                .iter()
                .map(|row| row.arr().iter().map(|v| v.f64() as f32).collect())
                .collect()
        })
        .collect();
    let layer_filaments: Vec<Vec<u32>> = mi_j
        .get("layer_filaments")
        .arr()
        .iter()
        .map(|l| l.arr().iter().map(Json::u32).collect())
        .collect();
    let filament_info: Vec<FgFilamentInfo> = mi_j
        .get("filament_info")
        .arr()
        .iter()
        .map(|fi| FgFilamentInfo {
            color: FgColor::from_hex(fi.get("color").str()),
            filament_type: fi.get("type").str().to_string(),
            is_support: fi.get("is_support").bool(),
            usage_type: FilamentUsageType::from_i32(fi.get("usage_type").i32()),
        })
        .collect();
    let filament_ids: Vec<String> = mi_j
        .get("filament_ids")
        .arr()
        .iter()
        .map(|v| v.str().to_string())
        .collect();
    let unprintable_filaments: Vec<BTreeSet<i32>> = mi_j
        .get("unprintable_filaments")
        .arr()
        .iter()
        .map(|arr| arr.arr().iter().map(Json::i32).collect())
        .collect();
    let mut unprintable_volumes: BTreeMap<i32, BTreeSet<NozzleVolumeType>> = BTreeMap::new();
    for (k, v) in mi_j.get("unprintable_volumes").obj() {
        let fil: i32 = k.parse().unwrap();
        let set: BTreeSet<NozzleVolumeType> = v
            .arr()
            .iter()
            .map(|n| NozzleVolumeType::from_i32(n.i32()))
            .collect();
        unprintable_volumes.insert(fil, set);
    }

    let gi_j = ctx_j.get("group_info");
    let group_info = FgGroupInfo {
        total_filament_num: gi_j.get("total_filament_num").u32() as usize,
        max_gap_threshold: gi_j.get("max_gap_threshold").f64(),
        mode: FgMode::from_i32(gi_j.get("mode").i32()),
        strategy: FgStrategy::from_i32(gi_j.get("strategy").i32()),
        ignore_ext_filament: gi_j.get("ignore_ext_filament").bool(),
        has_filament_switcher: gi_j.get("has_filament_switcher").bool(),
        filament_volume_map: gi_j
            .get("filament_volume_map")
            .arr()
            .iter()
            .map(Json::i32)
            .collect(),
    };

    let mac_j = ctx_j.get("machine_info");
    let machine_filament_info: Vec<Vec<FgMachineFilamentInfo>> = mac_j
        .get("machine_filament_info")
        .arr()
        .iter()
        .map(|ext_arr| {
            ext_arr
                .arr()
                .iter()
                .map(|mf| FgMachineFilamentInfo {
                    color: FgColor::from_hex(mf.get("color").str()),
                    filament_type: mf.get("type").str().to_string(),
                    is_support: mf.get("is_support").bool(),
                    usage_type: FilamentUsageType::from_i32(mf.get("usage_type").i32()),
                    extruder_id: mf.get("extruder_id").i32(),
                    is_extended: mf.get("is_extended").bool(),
                    filament_id: String::new(),
                })
                .collect()
        })
        .collect();
    let machine_info = FgMachineInfo {
        max_group_size: mac_j
            .get("max_group_size")
            .arr()
            .iter()
            .map(Json::i32)
            .collect(),
        machine_filament_info,
        prefer_non_model_filament: mac_j
            .get("prefer_non_model_filament")
            .arr()
            .iter()
            .map(Json::bool)
            .collect(),
        master_extruder_id: mac_j.get("master_extruder_id").i32(),
    };

    let sp_j = ctx_j.get("speed_info");
    let ctp_j = sp_j.get("change_time_params");
    let speed_info = FgSpeedInfo {
        filament_print_time: BTreeMap::new(),
        extruder_change_time: sp_j.get("extruder_change_time").f64(),
        filament_change_time: sp_j.get("filament_change_time").f64(),
        group_with_time: sp_j.get("group_with_time").bool(),
        change_time_params: FilamentChangeTimeParams {
            selector_load_time: ctp_j.get("selector_load_time").f64() as f32,
            selector_unload_time: ctp_j.get("selector_unload_time").f64() as f32,
            standard_load_time: ctp_j.get("standard_load_time").f64() as f32,
            standard_unload_time: ctp_j.get("standard_unload_time").f64() as f32,
        },
        ams_preload_enabled: sp_j
            .get("ams_preload_enabled")
            .arr()
            .iter()
            .map(Json::bool)
            .collect(),
    };

    let nz_j = ctx_j.get("nozzle_info");
    let mut extruder_nozzle_list: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    for (k, v) in nz_j.get("extruder_nozzle_list").obj() {
        extruder_nozzle_list.insert(k.parse().unwrap(), v.arr().iter().map(Json::i32).collect());
    }
    let nozzle_list: Vec<NozzleInfo> = nz_j
        .get("nozzle_list")
        .arr()
        .iter()
        .map(|n| NozzleInfo {
            diameter: n.get("diameter").str().to_string(),
            volume_type: NozzleVolumeType::from_i32(n.get("volume_type").i32()),
            extruder_id: n.get("extruder_id").i32(),
            group_id: n.get("group_id").i32(),
        })
        .collect();
    let mut nozzle_status: BTreeMap<i32, i32> = BTreeMap::new();
    for (k, v) in nz_j.get("nozzle_status").obj() {
        nozzle_status.insert(k.parse().unwrap(), v.i32());
    }

    GoldenCase {
        id,
        base_full_score,
        base_constraints_ok,
        ctx: FilamentGroupContext {
            model_info: FgModelInfo {
                flush_matrix,
                layer_filaments,
                filament_info,
                filament_ids,
                unprintable_filaments,
                unprintable_volumes,
            },
            group_info,
            machine_info,
            speed_info,
            nozzle_info: FgNozzleInfo {
                extruder_nozzle_list,
                nozzle_list,
                nozzle_status,
            },
        },
    }
}

fn collect_golden_json_files() -> Vec<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/filament_group");
    let mut out = Vec::new();
    for sub in ["config_a", "config_b", "config_c"] {
        let dir = root.join(sub);
        let entries = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("missing fixture dir {}: {e}", dir.display()));
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Layer 1: All 25 upstream golden JSON regression cases (Config A / B / C)
// ---------------------------------------------------------------------------

#[test]
fn upstream_filament_group_golden_regression() {
    let files = collect_golden_json_files();
    assert_eq!(
        files.len(),
        25,
        "expected all 25 upstream filament_group golden JSON fixtures"
    );

    for path in files {
        let tc = load_golden_case(&path);
        assert!(
            tc.base_constraints_ok,
            "{}: upstream golden baseline itself must be constraint-feasible",
            tc.id
        );
        let t0 = Instant::now();
        let solver = FilamentGroup::new(tc.ctx.clone());
        let map = solver.calc_filament_group();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let eval = full_evaluate_map(&tc.ctx, &map);

        let tolerance = (tc.base_full_score * 0.03).max(50.0);
        assert!(
            eval.constraints_ok,
            "{}: constraints violated: {:?} (map={map:?})",
            tc.id, eval.violations
        );
        assert!(
            eval.full_score <= tc.base_full_score + tolerance,
            "{}: score regressed: actual={:.2} > base={:.2} + tol={:.2} (flush={} time={:.1} map={map:?})",
            tc.id,
            eval.full_score,
            tc.base_full_score,
            tolerance,
            eval.flush_cost,
            eval.change_time,
        );
        assert!(
            elapsed_ms < 20_000.0,
            "{}: solver exceeded timeout ({elapsed_ms:.1} ms)",
            tc.id
        );
    }
}

// ---------------------------------------------------------------------------
// Layer 2: All 60 seeded property checks (Config A×20, Config B×25, Config C×15)
// ---------------------------------------------------------------------------

struct Rng64(u64);

impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        let mut z = self.0;
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range_usize(&mut self, lo: usize, hi: usize) -> usize {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() as usize) % (hi - lo + 1)
    }

    fn f32_range(&mut self, lo: f32, hi: f32) -> f32 {
        let u = ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
        lo + u * (hi - lo)
    }

    fn chance(&mut self, p: f64) -> bool {
        let u = ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
        u < p
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.range_usize(0, i);
            slice.swap(i, j);
        }
    }
}

struct PropertySpec {
    id: String,
    config: &'static str,
    seed: u64,
    num_filaments: usize,
    num_layers: usize,
    chaotic: bool,
    with_constraints: bool,
    mode: FgMode,
    strategy: FgStrategy,
    group_with_time: bool,
}

fn build_property_context(spec: &PropertySpec) -> FilamentGroupContext {
    let mut rng = Rng64::new(spec.seed);
    let n = spec.num_filaments;
    let used: Vec<u32> = (0..n as u32).collect();

    let mut nozzle_list = Vec::new();
    let mut extruder_nozzle_list = BTreeMap::new();
    let (num_ext, max_group_size, prefer_non_model) = match spec.config {
        "A" => {
            nozzle_list.push(NozzleInfo {
                diameter: "0.4".into(),
                volume_type: NozzleVolumeType::Standard,
                extruder_id: 0,
                group_id: 0,
            });
            nozzle_list.push(NozzleInfo {
                diameter: "0.4".into(),
                volume_type: NozzleVolumeType::Standard,
                extruder_id: 1,
                group_id: 1,
            });
            extruder_nozzle_list.insert(0, vec![0]);
            extruder_nozzle_list.insert(1, vec![1]);
            (2usize, vec![(n / 2 + 1) as i32; 2], vec![false, true])
        }
        "B" => {
            let k = rng.range_usize(2, 6);
            nozzle_list.push(NozzleInfo {
                diameter: "0.4".into(),
                volume_type: NozzleVolumeType::Standard,
                extruder_id: 0,
                group_id: 0,
            });
            let vts = [
                NozzleVolumeType::Standard,
                NozzleVolumeType::HighFlow,
                NozzleVolumeType::TpuHighFlow,
            ];
            let mut ext1 = Vec::new();
            for i in 0..k {
                let gid = (i + 1) as i32;
                nozzle_list.push(NozzleInfo {
                    diameter: "0.4".into(),
                    volume_type: vts[rng.range_usize(0, 2)],
                    extruder_id: 1,
                    group_id: gid,
                });
                ext1.push(gid);
            }
            extruder_nozzle_list.insert(0, vec![0]);
            extruder_nozzle_list.insert(1, ext1);
            let ext0_max = (n / 2 + 1).max(4) as i32;
            let ext1_max = (k * 2).max(n.saturating_sub(ext0_max as usize) + 1) as i32;
            (2usize, vec![ext0_max, ext1_max], vec![false, false])
        }
        _ => {
            let k = rng.range_usize(3, 9);
            let vts = [
                NozzleVolumeType::Standard,
                NozzleVolumeType::HighFlow,
                NozzleVolumeType::Hybrid,
                NozzleVolumeType::TpuHighFlow,
            ];
            let mut ids = Vec::new();
            for i in 0..k {
                nozzle_list.push(NozzleInfo {
                    diameter: "0.4".into(),
                    volume_type: vts[i % 4],
                    extruder_id: 0,
                    group_id: i as i32,
                });
                ids.push(i as i32);
            }
            extruder_nozzle_list.insert(0, ids);
            (1usize, vec![n as i32], vec![false])
        }
    };

    let mut flush_matrix = Vec::with_capacity(num_ext);
    for _ in 0..num_ext {
        let mut mat = vec![vec![0.0f32; n]; n];
        for (i, row) in mat.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                if i != j {
                    *cell = rng.f32_range(10.0, 600.0);
                }
            }
        }
        flush_matrix.push(mat);
    }

    let mut layer_filaments = Vec::with_capacity(spec.num_layers);
    let min_per = 2.min(n);
    let max_per = if spec.chaotic {
        n
    } else {
        n.min((n / 2 + 1).max(2))
    };
    let mut current: Vec<u32> = Vec::new();
    for layer in 0..spec.num_layers {
        if spec.chaotic || layer == 0 || rng.chance(0.10) {
            let count = rng.range_usize(min_per, max_per);
            let mut pool = used.clone();
            rng.shuffle(&mut pool);
            current = pool[..count].to_vec();
        } else {
            let mut next: Vec<u32> = current
                .iter()
                .copied()
                .filter(|_| rng.chance(0.70))
                .collect();
            if rng.chance(0.30) || next.is_empty() {
                let cands: Vec<u32> = used.iter().copied().filter(|f| !next.contains(f)).collect();
                if !cands.is_empty() {
                    next.push(cands[rng.range_usize(0, cands.len() - 1)]);
                }
            }
            if next.is_empty() {
                next.push(used[rng.range_usize(0, n - 1)]);
            }
            current = next;
        }
        current.sort_unstable();
        current.dedup();
        layer_filaments.push(current.clone());
    }

    let types = ["PLA", "ABS", "PETG", "TPU", "PA", "PLA-S"];
    let filament_info: Vec<FgFilamentInfo> = (0..n)
        .map(|_| {
            let ty = types[rng.range_usize(0, types.len() - 1)];
            let is_sup = ty == "PLA-S";
            FgFilamentInfo {
                color: FgColor {
                    r: rng.range_usize(0, 255) as u8,
                    g: rng.range_usize(0, 255) as u8,
                    b: rng.range_usize(0, 255) as u8,
                    a: 255,
                },
                filament_type: ty.to_string(),
                is_support: is_sup,
                usage_type: if is_sup {
                    FilamentUsageType::SupportOnly
                } else {
                    FilamentUsageType::ModelOnly
                },
            }
        })
        .collect();
    let filament_ids: Vec<String> = (0..n).map(|i| format!("GFL_{i}")).collect();

    let machine_filament_info: Vec<Vec<FgMachineFilamentInfo>> = (0..num_ext)
        .map(|ext| {
            (0..4)
                .map(|_| FgMachineFilamentInfo {
                    color: FgColor {
                        r: rng.range_usize(0, 255) as u8,
                        g: rng.range_usize(0, 255) as u8,
                        b: rng.range_usize(0, 255) as u8,
                        a: 255,
                    },
                    filament_type: "PLA".into(),
                    is_support: false,
                    usage_type: FilamentUsageType::ModelOnly,
                    extruder_id: ext as i32,
                    is_extended: false,
                    filament_id: String::new(),
                })
                .collect()
        })
        .collect();

    let mut unprintable_filaments: Vec<BTreeSet<i32>> = vec![BTreeSet::new(); num_ext];
    let mut unprintable_volumes: BTreeMap<i32, BTreeSet<NozzleVolumeType>> = BTreeMap::new();
    if spec.with_constraints {
        let num_c = rng.range_usize(1, (n / 2).max(1));
        for _ in 0..num_c {
            let fil = used[rng.range_usize(0, n - 1)] as i32;
            let ext = rng.range_usize(0, num_ext - 1);
            unprintable_filaments[ext].insert(fil);
        }
        for &f in &used {
            let fi = f as i32;
            if unprintable_filaments.iter().all(|s| s.contains(&fi)) {
                let keep = rng.range_usize(0, num_ext - 1);
                unprintable_filaments[keep].remove(&fi);
            }
        }
        if spec.config != "A" {
            let vts = [
                NozzleVolumeType::Standard,
                NozzleVolumeType::HighFlow,
                NozzleVolumeType::TpuHighFlow,
            ];
            let vc = rng.range_usize(1, 3);
            for _ in 0..vc {
                let fil = used[rng.range_usize(0, n - 1)] as i32;
                let vt = vts[rng.range_usize(0, 2)];
                unprintable_volumes.entry(fil).or_default().insert(vt);
            }
            for &f in &used {
                let fi = f as i32;
                if let Some(banned) = unprintable_volumes.get_mut(&fi) {
                    let any_ok = nozzle_list
                        .iter()
                        .any(|nz| !banned.contains(&nz.volume_type));
                    if !any_ok {
                        if let Some(&first) = banned.iter().next() {
                            banned.remove(&first);
                        }
                    }
                }
            }
        }
    }

    FilamentGroupContext {
        model_info: FgModelInfo {
            flush_matrix,
            layer_filaments,
            filament_info,
            filament_ids,
            unprintable_filaments,
            unprintable_volumes,
        },
        group_info: FgGroupInfo {
            total_filament_num: n,
            max_gap_threshold: 0.01,
            mode: spec.mode,
            strategy: spec.strategy,
            ignore_ext_filament: false,
            has_filament_switcher: false,
            filament_volume_map: vec![NozzleVolumeType::Hybrid as i32; n],
        },
        machine_info: FgMachineInfo {
            max_group_size,
            machine_filament_info,
            prefer_non_model_filament: prefer_non_model,
            master_extruder_id: 0,
        },
        speed_info: FgSpeedInfo {
            filament_print_time: BTreeMap::new(),
            extruder_change_time: 5.0,
            filament_change_time: 2.0,
            group_with_time: spec.group_with_time,
            change_time_params: FilamentChangeTimeParams {
                selector_load_time: 1.0,
                selector_unload_time: 1.0,
                standard_load_time: 3.0,
                standard_unload_time: 2.0,
            },
            ams_preload_enabled: vec![true; num_ext],
        },
        nozzle_info: FgNozzleInfo {
            extruder_nozzle_list,
            nozzle_list,
            nozzle_status: BTreeMap::new(),
        },
    }
}

fn build_60_property_specs() -> Vec<PropertySpec> {
    let mut specs = Vec::with_capacity(60);

    // Config A: 20 cases
    for i in 0..6u64 {
        let mut r = Rng64::new(90000 + i);
        specs.push(PropertySpec {
            id: format!("prop_a_basic_{i}"),
            config: "A",
            seed: 90000 + i,
            num_filaments: r.range_usize(2, 6),
            num_layers: r.range_usize(100, 400),
            chaotic: false,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..4u64 {
        let mut r = Rng64::new(90100 + i);
        specs.push(PropertySpec {
            id: format!("prop_a_stress_{i}"),
            config: "A",
            seed: 90100 + i,
            num_filaments: r.range_usize(7, 10),
            num_layers: r.range_usize(500, 1000),
            chaotic: false,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..4u64 {
        let mut r = Rng64::new(90200 + i);
        specs.push(PropertySpec {
            id: format!("prop_a_constraint_{i}"),
            config: "A",
            seed: 90200 + i,
            num_filaments: r.range_usize(3, 8),
            num_layers: r.range_usize(100, 400),
            chaotic: false,
            with_constraints: true,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..3u64 {
        let mut r = Rng64::new(90300 + i);
        specs.push(PropertySpec {
            id: format!("prop_a_edge_{i}"),
            config: "A",
            seed: 90300 + i,
            num_filaments: r.range_usize(2, 3),
            num_layers: r.range_usize(10, 50),
            chaotic: true,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    specs.push(PropertySpec {
        id: "prop_a_mode_match".into(),
        config: "A",
        seed: 90400,
        num_filaments: 5,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::Match,
        strategy: FgStrategy::BestCost,
        group_with_time: false,
    });
    specs.push(PropertySpec {
        id: "prop_a_mode_bestfit".into(),
        config: "A",
        seed: 90401,
        num_filaments: 5,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::AutoForBestFit,
        strategy: FgStrategy::BestFit,
        group_with_time: false,
    });
    specs.push(PropertySpec {
        id: "prop_a_mode_time".into(),
        config: "A",
        seed: 90402,
        num_filaments: 5,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::AutoForTime,
        strategy: FgStrategy::BestCost,
        group_with_time: true,
    });

    // Config B (H2C 2-ext × 1+K Vortek): 25 cases
    for i in 0..6u64 {
        let mut r = Rng64::new(91000 + i);
        specs.push(PropertySpec {
            id: format!("prop_b_basic_{i}"),
            config: "B",
            seed: 91000 + i,
            num_filaments: r.range_usize(3, 8),
            num_layers: r.range_usize(100, 400),
            chaotic: false,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..6u64 {
        let mut r = Rng64::new(91100 + i);
        specs.push(PropertySpec {
            id: format!("prop_b_stress_{i}"),
            config: "B",
            seed: 91100 + i,
            num_filaments: r.range_usize(9, 12),
            num_layers: r.range_usize(500, 1000),
            chaotic: false,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..7u64 {
        let mut r = Rng64::new(91200 + i);
        specs.push(PropertySpec {
            id: format!("prop_b_constraint_{i}"),
            config: "B",
            seed: 91200 + i,
            num_filaments: r.range_usize(4, 10),
            num_layers: r.range_usize(100, 400),
            chaotic: false,
            with_constraints: true,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..3u64 {
        let mut r = Rng64::new(91300 + i);
        specs.push(PropertySpec {
            id: format!("prop_b_edge_{i}"),
            config: "B",
            seed: 91300 + i,
            num_filaments: r.range_usize(2, 4),
            num_layers: r.range_usize(10, 50),
            chaotic: true,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    specs.push(PropertySpec {
        id: "prop_b_mode_match".into(),
        config: "B",
        seed: 91400,
        num_filaments: 6,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::Match,
        strategy: FgStrategy::BestCost,
        group_with_time: false,
    });
    specs.push(PropertySpec {
        id: "prop_b_mode_bestfit".into(),
        config: "B",
        seed: 91401,
        num_filaments: 6,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::AutoForBestFit,
        strategy: FgStrategy::BestFit,
        group_with_time: false,
    });
    specs.push(PropertySpec {
        id: "prop_b_mode_time".into(),
        config: "B",
        seed: 91402,
        num_filaments: 6,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::AutoForTime,
        strategy: FgStrategy::BestCost,
        group_with_time: true,
    });

    // Config C (1-ext × K-nozzle): 15 cases
    for i in 0..5u64 {
        let mut r = Rng64::new(92000 + i);
        specs.push(PropertySpec {
            id: format!("prop_c_basic_{i}"),
            config: "C",
            seed: 92000 + i,
            num_filaments: r.range_usize(3, 9),
            num_layers: r.range_usize(100, 400),
            chaotic: false,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..3u64 {
        let mut r = Rng64::new(92100 + i);
        specs.push(PropertySpec {
            id: format!("prop_c_stress_{i}"),
            config: "C",
            seed: 92100 + i,
            num_filaments: r.range_usize(10, 15),
            num_layers: r.range_usize(500, 1000),
            chaotic: false,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..3u64 {
        let mut r = Rng64::new(92200 + i);
        specs.push(PropertySpec {
            id: format!("prop_c_constraint_{i}"),
            config: "C",
            seed: 92200 + i,
            num_filaments: r.range_usize(4, 9),
            num_layers: r.range_usize(100, 400),
            chaotic: false,
            with_constraints: true,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    for i in 0..2u64 {
        let mut r = Rng64::new(92300 + i);
        specs.push(PropertySpec {
            id: format!("prop_c_edge_{i}"),
            config: "C",
            seed: 92300 + i,
            num_filaments: r.range_usize(2, 4),
            num_layers: r.range_usize(10, 50),
            chaotic: true,
            with_constraints: false,
            mode: FgMode::Flush,
            strategy: FgStrategy::BestCost,
            group_with_time: false,
        });
    }
    specs.push(PropertySpec {
        id: "prop_c_mode_match".into(),
        config: "C",
        seed: 92400,
        num_filaments: 6,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::Match,
        strategy: FgStrategy::BestCost,
        group_with_time: false,
    });
    specs.push(PropertySpec {
        id: "prop_c_mode_bestfit".into(),
        config: "C",
        seed: 92401,
        num_filaments: 6,
        num_layers: 200,
        chaotic: false,
        with_constraints: false,
        mode: FgMode::AutoForBestFit,
        strategy: FgStrategy::BestFit,
        group_with_time: false,
    });

    assert_eq!(specs.len(), 60);
    specs
}

#[test]
fn upstream_filament_group_60_property_checks() {
    let specs = build_60_property_specs();
    assert_eq!(specs.len(), 60);

    for spec in &specs {
        let ctx = build_property_context(spec);
        let used = collect_sorted_used_filaments(&ctx.model_info.layer_filaments);
        let feasible = is_constraint_feasible(&ctx, &used);

        let t0 = Instant::now();
        let solver = FilamentGroup::new(ctx.clone());
        let map = solver.calc_filament_group();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let eval = full_evaluate_map(&ctx, &map);

        assert_eq!(
            map.len(),
            ctx.group_info.total_filament_num,
            "{}: map length mismatch",
            spec.id
        );
        assert!(
            eval.flush_cost >= 0,
            "{}: negative flush_cost {}",
            spec.id,
            eval.flush_cost
        );
        assert!(
            elapsed_ms < 10_000.0,
            "{}: exceeded 10s timeout ({elapsed_ms:.1} ms)",
            spec.id
        );
        if feasible {
            assert!(
                eval.constraints_ok,
                "{}: feasible case violated constraints: {:?} (map={map:?})",
                spec.id, eval.violations
            );
        }
    }
}
