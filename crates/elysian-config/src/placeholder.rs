//! C++ `PlaceholderParser` compatible template and expression evaluator:
//! `[key]`, `[arr[idx]]`, `[arr_[idx]]`, `{expr}`, and `{if}/{elsif}/{else}/{endif}`.

use std::collections::BTreeMap;
use std::fmt;

/// Error returned by strict placeholder evaluation ([`try_expand_placeholders`] and
/// [`evaluate_boolean_expression`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceholderError {
    /// Failed to tokenize or parse an expression or macro.
    Syntax(String),
    /// Referenced variable does not exist or could not be indexed.
    UnknownVariable(String),
    /// A `FloatOrPercent` percentage option has no unambiguous `ratio_over` base
    /// (for example `first_layer_speed` set to a percentage).
    AmbiguousPercent(String),
    /// Division or modulo by zero, invalid function argument, or type mismatch.
    Eval(String),
    /// Invalid regular expression syntax in `=~ /.../` or `!~ /.../`.
    InvalidRegex(String),
}

impl fmt::Display for PlaceholderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(msg) => write!(f, "placeholder syntax error: {msg}"),
            Self::UnknownVariable(k) => write!(f, "unknown placeholder variable: {k}"),
            Self::AmbiguousPercent(k) => {
                write!(
                    f,
                    "FloatOrPercent variable `{k}` failed to resolve ratio_over"
                )
            }
            Self::Eval(msg) => write!(f, "placeholder evaluation error: {msg}"),
            Self::InvalidRegex(msg) => write!(f, "invalid regex: {msg}"),
        }
    }
}

impl std::error::Error for PlaceholderError {}

#[derive(Debug, Clone)]
enum CtxVal {
    Scalar(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    FloatOrPercent {
        value: f64,
        percent: bool,
        ratio_over: Option<String>,
    },
    List(Vec<String>),
    IntList(Vec<i64>),
    FloatList(Vec<f64>),
}

#[derive(Debug, Default, Clone)]
pub struct PlaceholderContext {
    vars: BTreeMap<String, CtxVal>,
}

impl PlaceholderContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl ToString) {
        self.vars
            .insert(key.into(), CtxVal::Scalar(value.to_string()));
    }

    pub fn set_int(&mut self, key: impl Into<String>, value: i64) {
        self.vars.insert(key.into(), CtxVal::Int(value));
    }

    pub fn set_float(&mut self, key: impl Into<String>, value: f64) {
        self.vars.insert(key.into(), CtxVal::Float(value));
    }

    pub fn set_bool(&mut self, key: impl Into<String>, value: bool) {
        self.vars.insert(key.into(), CtxVal::Bool(value));
    }

    pub fn set_string(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.vars.insert(key.into(), CtxVal::Scalar(value.into()));
    }

    /// Set a `ConfigOptionFloatOrPercent` value using BambuStudio's default `ratio_over`
    /// relationship for standard print config keys.
    pub fn set_float_or_percent(&mut self, key: impl Into<String>, value: f64, percent: bool) {
        let key = key.into();
        let ratio_over = default_ratio_over(&key).map(str::to_string);
        self.vars.insert(
            key,
            CtxVal::FloatOrPercent {
                value,
                percent,
                ratio_over,
            },
        );
    }

    /// Set a `ConfigOptionFloatOrPercent` value with an explicit `ratio_over` parent key.
    pub fn set_float_or_percent_over(
        &mut self,
        key: impl Into<String>,
        value: f64,
        percent: bool,
        ratio_over: Option<String>,
    ) {
        self.vars.insert(
            key.into(),
            CtxVal::FloatOrPercent {
                value,
                percent,
                ratio_over,
            },
        );
    }

    pub fn set_list(
        &mut self,
        key: impl Into<String>,
        values: impl IntoIterator<Item = impl ToString>,
    ) {
        self.vars.insert(
            key.into(),
            CtxVal::List(values.into_iter().map(|v| v.to_string()).collect()),
        );
    }

    pub fn set_ints(&mut self, key: impl Into<String>, values: impl IntoIterator<Item = i64>) {
        self.vars
            .insert(key.into(), CtxVal::IntList(values.into_iter().collect()));
    }

    pub fn set_floats(&mut self, key: impl Into<String>, values: impl IntoIterator<Item = f64>) {
        self.vars
            .insert(key.into(), CtxVal::FloatList(values.into_iter().collect()));
    }

    fn get_display(&self, key: &str, idx: Option<i64>) -> Result<Option<String>, PlaceholderError> {
        let Some(val) = self.vars.get(key) else {
            return Ok(None);
        };
        let out = match val {
            CtxVal::Scalar(s) => s.clone(),
            CtxVal::Int(i) => i.to_string(),
            CtxVal::Float(f) => fmt_num(*f),
            CtxVal::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            CtxVal::FloatOrPercent { .. } => {
                let resolved = self.resolve_float_or_percent(key, 0)?;
                fmt_num(resolved)
            }
            CtxVal::List(v) => {
                if v.is_empty() {
                    return Ok(None);
                }
                let i = idx.unwrap_or(0);
                if i < 0 {
                    return Err(PlaceholderError::Eval(format!("negative index {i}")));
                }
                let pos = if (i as usize) < v.len() {
                    i as usize
                } else {
                    0
                };
                v[pos].clone()
            }
            CtxVal::IntList(v) => {
                if v.is_empty() {
                    return Ok(None);
                }
                let i = idx.unwrap_or(0);
                if i < 0 {
                    return Err(PlaceholderError::Eval(format!("negative index {i}")));
                }
                let pos = if (i as usize) < v.len() {
                    i as usize
                } else {
                    0
                };
                v[pos].to_string()
            }
            CtxVal::FloatList(v) => {
                if v.is_empty() {
                    return Ok(None);
                }
                let i = idx.unwrap_or(0);
                if i < 0 {
                    return Err(PlaceholderError::Eval(format!("negative index {i}")));
                }
                let pos = if (i as usize) < v.len() {
                    i as usize
                } else {
                    0
                };
                fmt_num(v[pos])
            }
        };
        Ok(Some(out))
    }

    fn resolve_float_or_percent(&self, key: &str, depth: usize) -> Result<f64, PlaceholderError> {
        if depth > 16 {
            return Err(PlaceholderError::AmbiguousPercent(key.to_string()));
        }
        let Some(entry) = self.vars.get(key) else {
            return Err(PlaceholderError::UnknownVariable(key.to_string()));
        };
        match entry {
            CtxVal::Float(f) => Ok(*f),
            CtxVal::Int(i) => Ok(*i as f64),
            CtxVal::Scalar(s) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| PlaceholderError::Eval(format!("non-numeric `{key}`"))),
            CtxVal::FloatList(v) => v
                .first()
                .copied()
                .ok_or_else(|| PlaceholderError::UnknownVariable(key.to_string())),
            CtxVal::IntList(v) => v
                .first()
                .map(|&x| x as f64)
                .ok_or_else(|| PlaceholderError::UnknownVariable(key.to_string())),
            CtxVal::List(v) => v
                .first()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .ok_or_else(|| PlaceholderError::UnknownVariable(key.to_string())),
            CtxVal::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
            CtxVal::FloatOrPercent {
                value,
                percent,
                ratio_over,
            } => {
                if is_extrusion_width_key(key) {
                    if !*percent {
                        if *value > 0.0 {
                            return Ok(*value);
                        }
                        // Auto extrusion width: C++ Flow::auto_extrusion_width = nozzle_diameter * 1.125
                        let nozzle = self.nozzle_diameter_0().unwrap_or(0.4);
                        return Ok(auto_extrusion_width(key, nozzle));
                    }
                    let Some(parent) = ratio_over.as_deref() else {
                        return Err(PlaceholderError::AmbiguousPercent(key.to_string()));
                    };
                    let base = self.resolve_float_or_percent(parent, depth + 1)?;
                    return Ok((*value) * 0.01 * base);
                }
                if !*percent {
                    return Ok(*value);
                }
                let Some(parent) = ratio_over.as_deref() else {
                    return Err(PlaceholderError::AmbiguousPercent(key.to_string()));
                };
                let base = self.resolve_float_or_percent(parent, depth + 1)?;
                Ok((*value) * 0.01 * base)
            }
        }
    }

    fn nozzle_diameter_0(&self) -> Option<f64> {
        let key = if self.vars.contains_key("nozzle_diameter") {
            "nozzle_diameter"
        } else if self.vars.contains_key("nozzle_diameter_at_nozzle_id") {
            "nozzle_diameter_at_nozzle_id"
        } else {
            return None;
        };
        match self.vars.get(key)? {
            CtxVal::Float(f) => Some(*f),
            CtxVal::Int(i) => Some(*i as f64),
            CtxVal::FloatList(v) => v.first().copied(),
            CtxVal::IntList(v) => v.first().map(|&x| x as f64),
            CtxVal::Scalar(s) => s.trim().parse().ok(),
            CtxVal::List(v) => v.first().and_then(|s| s.trim().parse().ok()),
            CtxVal::FloatOrPercent { value, .. } => Some(*value),
            CtxVal::Bool(_) => None,
        }
    }
}

fn is_extrusion_width_key(key: &str) -> bool {
    key.ends_with("extrusion_width") || key.ends_with("line_width")
}

/// C++ `Flow::auto_extrusion_width` defaults (matches PrusaSlicer / BambuStudio `Flow.cpp`).
fn auto_extrusion_width(key: &str, nozzle_diameter: f64) -> f64 {
    let factor = match key {
        "external_perimeter_extrusion_width" | "outer_wall_line_width" => 1.125,
        "perimeter_extrusion_width" | "inner_wall_line_width" | "line_width" => 1.125,
        "first_layer_extrusion_width" | "initial_layer_line_width" => 1.125,
        "solid_infill_extrusion_width" | "internal_solid_infill_line_width" => 1.125,
        "top_infill_extrusion_width" | "top_surface_line_width" => 1.0,
        "infill_extrusion_width" | "sparse_infill_line_width" => 1.125,
        "support_material_extrusion_width" | "support_line_width" => 0.9,
        _ => 1.125,
    };
    nozzle_diameter * factor
}

/// Standard `ratio_over` links from BambuStudio `PrintConfig.cpp`.
fn default_ratio_over(key: &str) -> Option<&'static str> {
    match key {
        "first_layer_extrusion_width" | "initial_layer_line_width" => Some("first_layer_height"),
        "perimeter_extrusion_width"
        | "external_perimeter_extrusion_width"
        | "infill_extrusion_width"
        | "solid_infill_extrusion_width"
        | "top_infill_extrusion_width"
        | "support_material_extrusion_width"
        | "extrusion_width"
        | "line_width"
        | "outer_wall_line_width"
        | "inner_wall_line_width"
        | "sparse_infill_line_width"
        | "internal_solid_infill_line_width"
        | "top_surface_line_width"
        | "support_line_width" => Some("layer_height"),
        "support_material_xy_spacing" => Some("external_perimeter_extrusion_width"),
        "external_perimeter_speed" => Some("perimeter_speed"),
        "infill_overlap" => Some("perimeter_extrusion_width"),
        "first_layer_height" | "initial_layer_print_height" => Some("layer_height"),
        // `first_layer_speed` as percent has no single target extrusion speed -> ambiguous.
        "first_layer_speed" => None,
        _ => None,
    }
}

/// Known BambuStudio floating-point placeholder keys so `ctx.set("flush_length", 100.0)`
/// (whose `Display` output is `"100"`) still evaluates with float division in `{flush_length / 125}`.
fn is_known_float_key(key: &str) -> bool {
    matches!(
        key,
        "flush_length"
            | "flush_length_1"
            | "flush_length_2"
            | "flush_length_3"
            | "flush_length_4"
            | "flush_volume"
            | "layer_z"
            | "max_layer_z"
            | "layer_height"
            | "first_layer_height"
            | "initial_layer_print_height"
            | "nozzle_diameter"
            | "nozzle_diameter_at_nozzle_id"
            | "flush_volumetric_speeds"
            | "filament_max_volumetric_speed"
            | "old_filament_e_feedrate"
            | "new_filament_e_feedrate"
            | "retraction_distance_when_cut"
            | "retraction_distance_when_ec"
            | "retraction_distances_when_cut"
            | "filament_retract_length_nc"
            | "old_retract_length_toolchange"
            | "new_retract_length_toolchange"
            | "new_extruder_retracted_length"
            | "hotend_cooling_rate"
            | "hotend_heating_rate"
            | "x_after_toolchange"
            | "y_after_toolchange"
            | "z_after_toolchange"
            | "travel_point_1_x"
            | "travel_point_1_y"
            | "travel_point_2_x"
            | "travel_point_2_y"
            | "travel_point_3_x"
            | "travel_point_3_y"
            | "wipe_tower_center_pos_x"
            | "wipe_tower_center_pos_y"
            | "wipe_avoid_pos_x"
            | "outer_wall_volumetric_speed"
            | "filament_tower_interface_purge_volume"
            | "first_layer_print_min"
            | "first_layer_print_size"
            | "first_layer_center_no_wipe_tower"
            | "initial_layer_acceleration"
            | "default_acceleration"
    )
}

/// Expand macros in `template` using `ctx`. Unknown `{if}` without `{endif}` drops the body.
/// Keeps unresolvable placeholders intact for backward compatibility.
pub fn expand_placeholders(template: &str, ctx: &PlaceholderContext) -> String {
    expand_range(template, 0, template.len(), ctx, false)
        .map(|(out, _)| out)
        .unwrap_or_else(|_| template.to_string())
}

/// Strict version of [`expand_placeholders`] matching C++ `PlaceholderParser::process`:
/// returns `Err` on ambiguous `FloatOrPercent`, division by zero, unknown variables, or syntax errors.
pub fn try_expand_placeholders(
    template: &str,
    ctx: &PlaceholderContext,
) -> Result<String, PlaceholderError> {
    expand_range(template, 0, template.len(), ctx, true).map(|(out, _)| out)
}

/// Evaluate a standalone boolean expression using the full PlaceholderParser syntax
/// (matching C++ `PlaceholderParser::evaluate_boolean_expression`).
pub fn evaluate_boolean_expression(
    expr: &str,
    ctx: &PlaceholderContext,
) -> Result<bool, PlaceholderError> {
    let val = eval_value(expr, ctx, true)?;
    Ok(truthy(&val))
}

fn expand_range(
    s: &str,
    start: usize,
    end: usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<(String, usize), PlaceholderError> {
    let bytes = s.as_bytes();
    let mut out = String::new();
    let mut i = start;
    while i < end {
        match bytes[i] {
            b'{' => {
                if let Some((brace, next)) = parse_brace(s, i) {
                    match brace {
                        Brace::If(cond) => {
                            let (body, after) = take_if(s, next, &cond, ctx, strict)?;
                            out.push_str(&body);
                            i = after;
                            continue;
                        }
                        Brace::Expr(inner) => match eval_to_string(&inner, ctx, strict) {
                            Ok(value) => {
                                out.push_str(&value);
                                i = next;
                                continue;
                            }
                            Err(err) if strict => return Err(err),
                            Err(_) => {
                                out.push_str(&s[i..next]);
                                i = next;
                                continue;
                            }
                        },
                        Brace::Elsif(_) | Brace::Else | Brace::Endif => {
                            out.push_str(&s[i..next]);
                            i = next;
                            continue;
                        }
                    }
                }
            }
            b'[' => {
                if let Some(close) = find_closing(bytes, i, b'[', b']') {
                    let inner = s[i + 1..close].trim();
                    match expand_legacy_bracket(inner, ctx, strict) {
                        Ok(Some(value)) => {
                            out.push_str(&value);
                            i = close + 1;
                            continue;
                        }
                        Ok(None) => {
                            if strict {
                                return Err(PlaceholderError::UnknownVariable(inner.to_string()));
                            }
                            out.push_str(&s[i..=close]);
                            i = close + 1;
                            continue;
                        }
                        Err(err) if strict => return Err(err),
                        Err(_) => {
                            out.push_str(&s[i..=close]);
                            i = close + 1;
                            continue;
                        }
                    }
                }
            }
            _ => {}
        }
        let ch = s[i..end].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok((out, i))
}

/// Expand legacy `[var]`, `[var_0]`, `[var[idx]]`, `[var_[idx]]`, and `[ var_ [idx] ]`.
fn expand_legacy_bracket(
    inner: &str,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Option<String>, PlaceholderError> {
    // Nested indexed syntax: `arr[idx]` or `arr_[idx]` or `arr_ [idx]`
    if let Some(lb) = inner.find('[') {
        if inner.ends_with(']') {
            let prefix = inner[..lb].trim();
            let idx_str = inner[lb + 1..inner.len() - 1].trim();
            if is_ident(prefix) && !idx_str.is_empty() {
                let idx_val = if let Ok(n) = idx_str.parse::<i64>() {
                    n
                } else {
                    let evaluated = eval_value(idx_str, ctx, strict)?;
                    evaluated.as_i64_exact().ok_or_else(|| {
                        PlaceholderError::Eval(format!("non-integer index `{idx_str}`"))
                    })?
                };
                if let Some(val) = ctx.get_display(prefix, Some(idx_val))? {
                    return Ok(Some(val));
                }
                if let Some(stripped) = prefix.strip_suffix('_') {
                    if let Some(val) = ctx.get_display(stripped, Some(idx_val))? {
                        return Ok(Some(val));
                    }
                }
                return Ok(None);
            }
        }
        return Ok(None);
    }

    // Simple identifier or legacy `vec_0` suffix indexing
    if is_ident(inner) {
        if let Some(val) = ctx.get_display(inner, None)? {
            return Ok(Some(val));
        }
        if let Some(us) = inner.rfind('_') {
            let base = &inner[..us];
            let tail = &inner[us + 1..];
            if !base.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(idx) = tail.parse::<i64>() {
                    if let Some(val) = ctx.get_display(base, Some(idx))? {
                        return Ok(Some(val));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[derive(Debug)]
enum Brace {
    If(String),
    Elsif(String),
    Else,
    Endif,
    Expr(String),
}

fn parse_brace(s: &str, i: usize) -> Option<(Brace, usize)> {
    let end = find_closing(s.as_bytes(), i, b'{', b'}')?;
    let inner = s[i + 1..end].trim();
    let brace = if inner == "else" {
        Brace::Else
    } else if inner == "endif" {
        Brace::Endif
    } else if let Some(rest) = strip_kw(inner, "elsif") {
        Brace::Elsif(rest.to_string())
    } else if let Some(rest) = strip_kw(inner, "if") {
        Brace::If(rest.to_string())
    } else {
        Brace::Expr(inner.to_string())
    };
    Some((brace, end + 1))
}

fn strip_kw<'a>(inner: &'a str, kw: &str) -> Option<&'a str> {
    let rest = inner.strip_prefix(kw)?;
    if rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace() || c == '(') {
        Some(rest.trim())
    } else {
        None
    }
}

fn take_if(
    s: &str,
    mut pos: usize,
    first_cond: &str,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<(String, usize), PlaceholderError> {
    let mut chosen = None;
    let mut take = eval_bool(first_cond, ctx, strict)?;
    let mut collecting = String::new();
    let mut depth = 0usize;
    let bytes = s.as_bytes();
    while pos < s.len() {
        if bytes[pos] == b'{' {
            if let Some((brace, next)) = parse_brace(s, pos) {
                if depth == 0 {
                    match brace {
                        Brace::Elsif(cond) => {
                            commit_branch(&mut chosen, take, &mut collecting);
                            take = chosen.is_none() && eval_bool(&cond, ctx, strict)?;
                            pos = next;
                            continue;
                        }
                        Brace::Else => {
                            commit_branch(&mut chosen, take, &mut collecting);
                            take = chosen.is_none();
                            pos = next;
                            continue;
                        }
                        Brace::Endif => {
                            commit_branch(&mut chosen, take, &mut collecting);
                            let body = chosen.unwrap_or_default();
                            let expanded = expand_range(&body, 0, body.len(), ctx, strict)?.0;
                            return Ok((expanded, next));
                        }
                        Brace::If(_) => {
                            depth = 1;
                            collecting.push_str(&s[pos..next]);
                            pos = next;
                            continue;
                        }
                        Brace::Expr(_) => {
                            collecting.push_str(&s[pos..next]);
                            pos = next;
                            continue;
                        }
                    }
                } else {
                    match brace {
                        Brace::If(_) => depth += 1,
                        Brace::Endif => depth -= 1,
                        _ => {}
                    }
                    collecting.push_str(&s[pos..next]);
                    pos = next;
                    continue;
                }
            }
        }
        let ch = s[pos..].chars().next().unwrap();
        collecting.push(ch);
        pos += ch.len_utf8();
    }
    commit_branch(&mut chosen, take, &mut collecting);
    let body = chosen.unwrap_or_default();
    let expanded = expand_range(&body, 0, body.len(), ctx, strict)?.0;
    Ok((expanded, pos))
}

fn commit_branch(chosen: &mut Option<String>, take: bool, collecting: &mut String) {
    if take && chosen.is_none() {
        *chosen = Some(std::mem::take(collecting));
    } else {
        collecting.clear();
    }
}

fn find_closing(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if open == b'{' && b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn eval_bool(expr: &str, ctx: &PlaceholderContext, strict: bool) -> Result<bool, PlaceholderError> {
    match eval_value(expr, ctx, strict) {
        Ok(val) => Ok(truthy(&val)),
        Err(err) if strict => Err(err),
        Err(_) => Ok(false),
    }
}

fn eval_to_string(
    expr: &str,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<String, PlaceholderError> {
    Ok(match eval_value(expr, ctx, strict)? {
        Val::Int(n) => n.to_string(),
        Val::Float(n) => fmt_num(n),
        Val::Bool(b) => if b { "1" } else { "0" }.into(),
        Val::Str(s) => s,
    })
}

#[derive(Debug, Clone, PartialEq)]
enum Val {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

impl Val {
    fn as_f64(&self) -> Option<f64> {
        match self {
            Val::Int(n) => Some(*n as f64),
            Val::Float(n) => Some(*n),
            Val::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Val::Str(s) => s.trim().parse().ok(),
        }
    }

    fn as_i64_exact(&self) -> Option<i64> {
        match self {
            Val::Int(n) => Some(*n),
            Val::Float(n) => Some(n.round() as i64),
            Val::Bool(b) => Some(i64::from(*b)),
            Val::Str(s) => s.trim().parse().ok(),
        }
    }

    fn as_i64_trunc(&self) -> Option<i64> {
        match self {
            Val::Int(n) => Some(*n),
            Val::Float(n) => Some(*n as i64),
            Val::Bool(b) => Some(i64::from(*b)),
            Val::Str(s) => s.trim().parse::<f64>().ok().map(|x| x as i64),
        }
    }

    fn is_float(&self) -> bool {
        matches!(self, Val::Float(_))
    }

    fn is_numeric(&self) -> bool {
        matches!(self, Val::Int(_) | Val::Float(_))
    }

    fn to_display_string(&self) -> String {
        match self {
            Val::Int(n) => n.to_string(),
            Val::Float(n) => fmt_num(*n),
            Val::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Val::Str(s) => s.clone(),
        }
    }
}

fn eval_value(expr: &str, ctx: &PlaceholderContext, strict: bool) -> Result<Val, PlaceholderError> {
    let toks = tokenize(expr)?;
    let mut i = 0;
    let v = parse_ternary(&toks, &mut i, ctx, strict)?;
    if i != toks.len() {
        return Err(PlaceholderError::Syntax(format!(
            "unexpected trailing token in `{expr}`"
        )));
    }
    Ok(v)
}

/// C++ `PlaceholderParser` ternary (`cond ? a : b`), right-associative over `||`/`or`.
fn parse_ternary(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let cond = parse_or(toks, i, ctx, strict)?;
    if !matches!(toks.get(*i), Some(Tok::Question)) {
        return Ok(cond);
    }
    *i += 1;
    let then_v = parse_ternary(toks, i, ctx, strict)?;
    if !matches!(toks.get(*i), Some(Tok::Colon)) {
        return Err(PlaceholderError::Syntax("expected `:` in ternary".into()));
    }
    *i += 1;
    let else_v = parse_ternary(toks, i, ctx, strict)?;
    Ok(if truthy(&cond) { then_v } else { else_v })
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Int(i64),
    Float(f64),
    Bool(bool),
    Ident(String),
    Str(String),
    Regex(String),
    Eq,
    Ne,
    RegexEq,
    RegexNe,
    Le,
    Ge,
    Lt,
    Gt,
    And,
    Or,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    LParen,
    RParen,
    LBrack,
    RBrack,
    Comma,
    Not,
    Question,
    Colon,
}

fn tokenize(s: &str) -> Result<Vec<Tok>, PlaceholderError> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Regex literal `/.../` immediately following `=~` or `!~`.
        if c == b'/' && matches!(out.last(), Some(Tok::RegexEq | Tok::RegexNe)) {
            i += 1;
            let mut pat = String::new();
            let mut closed = false;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() {
                    if b[i + 1] == b'/' {
                        pat.push('/');
                    } else {
                        pat.push('\\');
                        let next_ch = s[i + 1..].chars().next().unwrap();
                        pat.push(next_ch);
                        i += 1 + next_ch.len_utf8();
                        continue;
                    }
                    i += 2;
                    continue;
                }
                if b[i] == b'/' {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = s[i..].chars().next().unwrap();
                pat.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(PlaceholderError::Syntax(
                    "unterminated regex literal".into(),
                ));
            }
            out.push(Tok::Regex(pat));
            continue;
        }
        if c == b'"' {
            i += 1;
            let mut lit = String::new();
            let mut closed = false;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() {
                    let next = s[i + 1..].chars().next().unwrap();
                    lit.push(match next {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => other,
                    });
                    i += 1 + next.len_utf8();
                    continue;
                }
                if b[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                let ch = s[i..].chars().next().unwrap();
                lit.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(PlaceholderError::Syntax(
                    "unterminated string literal".into(),
                ));
            }
            out.push(Tok::Str(lit));
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && i + 1 < b.len() && b[i + 1].is_ascii_digit()) {
            let start = i;
            let mut is_float = c == b'.';
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                if b[i] == b'.' {
                    is_float = true;
                }
                i += 1;
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                is_float = true;
                i += 1;
                if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                    i += 1;
                }
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let slice = &s[start..i];
            if is_float {
                let n = slice.parse::<f64>().map_err(|_| {
                    PlaceholderError::Syntax(format!("invalid float literal `{slice}`"))
                })?;
                out.push(Tok::Float(n));
            } else {
                let n = slice.parse::<i64>().map_err(|_| {
                    PlaceholderError::Syntax(format!("invalid int literal `{slice}`"))
                })?;
                out.push(Tok::Int(n));
            }
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &s[start..i];
            match word {
                "and" => out.push(Tok::And),
                "or" => out.push(Tok::Or),
                "not" => out.push(Tok::Not),
                "true" => out.push(Tok::Bool(true)),
                "false" => out.push(Tok::Bool(false)),
                _ => out.push(Tok::Ident(word.to_string())),
            }
            continue;
        }
        let two = if i + 1 < b.len() {
            Some((c, b[i + 1]))
        } else {
            None
        };
        match two {
            Some((b'=', b'=')) => {
                out.push(Tok::Eq);
                i += 2;
                continue;
            }
            Some((b'!', b'=')) | Some((b'<', b'>')) => {
                out.push(Tok::Ne);
                i += 2;
                continue;
            }
            Some((b'=', b'~')) => {
                out.push(Tok::RegexEq);
                i += 2;
                continue;
            }
            Some((b'!', b'~')) => {
                out.push(Tok::RegexNe);
                i += 2;
                continue;
            }
            Some((b'<', b'=')) => {
                out.push(Tok::Le);
                i += 2;
                continue;
            }
            Some((b'>', b'=')) => {
                out.push(Tok::Ge);
                i += 2;
                continue;
            }
            Some((b'&', b'&')) => {
                out.push(Tok::And);
                i += 2;
                continue;
            }
            Some((b'|', b'|')) => {
                out.push(Tok::Or);
                i += 2;
                continue;
            }
            _ => {}
        }
        out.push(match c {
            b'<' => Tok::Lt,
            b'>' => Tok::Gt,
            b'+' => Tok::Plus,
            b'-' => Tok::Minus,
            b'*' => Tok::Star,
            b'/' => Tok::Slash,
            b'%' => Tok::Percent,
            b'(' => Tok::LParen,
            b')' => Tok::RParen,
            b'[' => Tok::LBrack,
            b']' => Tok::RBrack,
            b',' => Tok::Comma,
            b'!' => Tok::Not,
            b'?' => Tok::Question,
            b':' => Tok::Colon,
            _ => {
                return Err(PlaceholderError::Syntax(format!(
                    "unexpected character `{}`",
                    c as char
                )))
            }
        });
        i += 1;
    }
    Ok(out)
}

fn parse_or(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let mut v = parse_and(toks, i, ctx, strict)?;
    while matches!(toks.get(*i), Some(Tok::Or)) {
        *i += 1;
        let r = parse_and(toks, i, ctx, strict)?;
        v = Val::Bool(truthy(&v) || truthy(&r));
    }
    Ok(v)
}

fn parse_and(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let mut v = parse_eq(toks, i, ctx, strict)?;
    while matches!(toks.get(*i), Some(Tok::And)) {
        *i += 1;
        let r = parse_eq(toks, i, ctx, strict)?;
        v = Val::Bool(truthy(&v) && truthy(&r));
    }
    Ok(v)
}

fn parse_eq(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let mut l = parse_rel(toks, i, ctx, strict)?;
    loop {
        match toks.get(*i) {
            Some(Tok::Eq) => {
                *i += 1;
                let r = parse_rel(toks, i, ctx, strict)?;
                l = Val::Bool(vals_equal(&l, &r));
            }
            Some(Tok::Ne) => {
                *i += 1;
                let r = parse_rel(toks, i, ctx, strict)?;
                l = Val::Bool(!vals_equal(&l, &r));
            }
            Some(Tok::RegexEq) => {
                *i += 1;
                let Some(Tok::Regex(pat)) = toks.get(*i) else {
                    return Err(PlaceholderError::Syntax(
                        "expected `/regex/` after `=~`".into(),
                    ));
                };
                *i += 1;
                let subject = l.to_display_string();
                l = Val::Bool(regex_full_match(pat, &subject)?);
            }
            Some(Tok::RegexNe) => {
                *i += 1;
                let Some(Tok::Regex(pat)) = toks.get(*i) else {
                    return Err(PlaceholderError::Syntax(
                        "expected `/regex/` after `!~`".into(),
                    ));
                };
                *i += 1;
                let subject = l.to_display_string();
                l = Val::Bool(!regex_full_match(pat, &subject)?);
            }
            _ => return Ok(l),
        }
    }
}

fn vals_equal(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Int(x), Val::Int(y)) => x == y,
        (Val::Bool(x), Val::Bool(y)) => x == y,
        (Val::Str(x), Val::Str(y)) => x == y,
        (x, y) if x.is_numeric() && y.is_numeric() => {
            (x.as_f64().unwrap_or(0.0) - y.as_f64().unwrap_or(0.0)).abs() < 1e-8
        }
        (Val::Bool(x), y) | (y, Val::Bool(x)) if y.is_numeric() => {
            let bv = if *x { 1.0 } else { 0.0 };
            (bv - y.as_f64().unwrap_or(0.0)).abs() < 1e-8
        }
        (x, y) => x.to_display_string() == y.to_display_string(),
    }
}

fn parse_rel(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let mut l = parse_add(toks, i, ctx, strict)?;
    loop {
        match toks.get(*i) {
            Some(Tok::Lt) => {
                *i += 1;
                let r = parse_add(toks, i, ctx, strict)?;
                l = Val::Bool(cmp_num(&l, &r, |a, b| a < b, |a, b| a < b)?);
            }
            Some(Tok::Gt) => {
                *i += 1;
                let r = parse_add(toks, i, ctx, strict)?;
                l = Val::Bool(cmp_num(&l, &r, |a, b| a > b, |a, b| a > b)?);
            }
            Some(Tok::Le) => {
                *i += 1;
                let r = parse_add(toks, i, ctx, strict)?;
                l = Val::Bool(cmp_num(&l, &r, |a, b| a <= b, |a, b| a <= b)?);
            }
            Some(Tok::Ge) => {
                *i += 1;
                let r = parse_add(toks, i, ctx, strict)?;
                l = Val::Bool(cmp_num(&l, &r, |a, b| a >= b, |a, b| a >= b)?);
            }
            _ => return Ok(l),
        }
    }
}

fn cmp_num(
    l: &Val,
    r: &Val,
    ic: fn(i64, i64) -> bool,
    fc: fn(f64, f64) -> bool,
) -> Result<bool, PlaceholderError> {
    if let (Val::Int(a), Val::Int(b)) = (l, r) {
        return Ok(ic(*a, *b));
    }
    let a = l
        .as_f64()
        .ok_or_else(|| PlaceholderError::Eval("non-numeric relational lhs".into()))?;
    let b = r
        .as_f64()
        .ok_or_else(|| PlaceholderError::Eval("non-numeric relational rhs".into()))?;
    Ok(fc(a, b))
}

fn parse_add(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let mut v = parse_mul(toks, i, ctx, strict)?;
    loop {
        match toks.get(*i) {
            Some(Tok::Plus) => {
                *i += 1;
                let r = parse_mul(toks, i, ctx, strict)?;
                if matches!(v, Val::Str(_)) || matches!(r, Val::Str(_)) {
                    v = Val::Str(format!(
                        "{}{}",
                        v.to_display_string(),
                        r.to_display_string()
                    ));
                } else if let (Val::Int(a), Val::Int(b)) = (&v, &r) {
                    v = Val::Int(a.saturating_add(*b));
                } else {
                    let a = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `+` lhs".into()))?;
                    let b = r
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `+` rhs".into()))?;
                    v = Val::Float(a + b);
                }
            }
            Some(Tok::Minus) => {
                *i += 1;
                let r = parse_mul(toks, i, ctx, strict)?;
                if let (Val::Int(a), Val::Int(b)) = (&v, &r) {
                    v = Val::Int(a.saturating_sub(*b));
                } else {
                    let a = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `-` lhs".into()))?;
                    let b = r
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `-` rhs".into()))?;
                    v = Val::Float(a - b);
                }
            }
            _ => return Ok(v),
        }
    }
}

fn parse_mul(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let mut v = parse_unary(toks, i, ctx, strict)?;
    loop {
        match toks.get(*i) {
            Some(Tok::Star) => {
                *i += 1;
                let r = parse_unary(toks, i, ctx, strict)?;
                if let (Val::Int(a), Val::Int(b)) = (&v, &r) {
                    v = Val::Int(a.saturating_mul(*b));
                } else {
                    let a = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `*` lhs".into()))?;
                    let b = r
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `*` rhs".into()))?;
                    v = Val::Float(a * b);
                }
            }
            Some(Tok::Slash) => {
                *i += 1;
                let r = parse_unary(toks, i, ctx, strict)?;
                if let (Val::Int(a), Val::Int(b)) = (&v, &r) {
                    if *b == 0 {
                        return Err(PlaceholderError::Eval("division by zero".into()));
                    }
                    v = Val::Int(a / b);
                } else {
                    let a = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `/` lhs".into()))?;
                    let d = r
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `/` rhs".into()))?;
                    if d.abs() < 1e-18 {
                        return Err(PlaceholderError::Eval("division by zero".into()));
                    }
                    v = Val::Float(a / d);
                }
            }
            Some(Tok::Percent) => {
                *i += 1;
                let r = parse_unary(toks, i, ctx, strict)?;
                if let (Val::Int(a), Val::Int(b)) = (&v, &r) {
                    if *b == 0 {
                        return Err(PlaceholderError::Eval("modulo by zero".into()));
                    }
                    v = Val::Int(a % b);
                } else {
                    let a = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `%` lhs".into()))?;
                    let d = r
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("non-numeric `%` rhs".into()))?;
                    if d.abs() < 1e-18 {
                        return Err(PlaceholderError::Eval("modulo by zero".into()));
                    }
                    v = Val::Float(a % d);
                }
            }
            _ => return Ok(v),
        }
    }
}

fn parse_unary(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    match toks.get(*i) {
        Some(Tok::Minus) => {
            *i += 1;
            match parse_unary(toks, i, ctx, strict)? {
                Val::Int(n) => Ok(Val::Int(-n)),
                v => {
                    let f = v.as_f64().ok_or_else(|| {
                        PlaceholderError::Eval("cannot negate non-numeric".into())
                    })?;
                    Ok(Val::Float(-f))
                }
            }
        }
        Some(Tok::Plus) => {
            *i += 1;
            parse_unary(toks, i, ctx, strict)
        }
        Some(Tok::Not) => {
            *i += 1;
            Ok(Val::Bool(!truthy(&parse_unary(toks, i, ctx, strict)?)))
        }
        _ => parse_primary(toks, i, ctx, strict),
    }
}

fn parse_primary(
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    match toks.get(*i).cloned() {
        Some(Tok::Int(n)) => {
            *i += 1;
            Ok(Val::Int(n))
        }
        Some(Tok::Float(n)) => {
            *i += 1;
            Ok(Val::Float(n))
        }
        Some(Tok::Bool(b)) => {
            *i += 1;
            Ok(Val::Bool(b))
        }
        Some(Tok::Str(s)) => {
            *i += 1;
            Ok(Val::Str(s))
        }
        Some(Tok::LParen) => {
            *i += 1;
            let v = parse_ternary(toks, i, ctx, strict)?;
            if !matches!(toks.get(*i), Some(Tok::RParen)) {
                return Err(PlaceholderError::Syntax("expected `)`".into()));
            }
            *i += 1;
            Ok(v)
        }
        Some(Tok::Ident(name)) => {
            *i += 1;
            if matches!(toks.get(*i), Some(Tok::LParen)) {
                return parse_function_call(&name, toks, i, ctx, strict);
            }
            if matches!(toks.get(*i), Some(Tok::LBrack)) {
                *i += 1;
                let idx = parse_ternary(toks, i, ctx, strict)?;
                if !matches!(toks.get(*i), Some(Tok::RBrack)) {
                    return Err(PlaceholderError::Syntax("expected `]`".into()));
                }
                *i += 1;
                let index = idx
                    .as_i64_exact()
                    .ok_or_else(|| PlaceholderError::Eval("non-integer array index".into()))?;
                return lookup(ctx, &name, Some(index), strict);
            }
            lookup(ctx, &name, None, strict)
        }
        _ => Err(PlaceholderError::Syntax("expected expression".into())),
    }
}

fn parse_function_call(
    name: &str,
    toks: &[Tok],
    i: &mut usize,
    ctx: &PlaceholderContext,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    *i += 1; // consume `(`
    let mut args = Vec::new();
    if !matches!(toks.get(*i), Some(Tok::RParen)) {
        loop {
            args.push(parse_ternary(toks, i, ctx, strict)?);
            if matches!(toks.get(*i), Some(Tok::Comma)) {
                *i += 1;
                continue;
            }
            break;
        }
    }
    if !matches!(toks.get(*i), Some(Tok::RParen)) {
        return Err(PlaceholderError::Syntax(format!(
            "expected `)` after arguments to `{name}`"
        )));
    }
    *i += 1;

    match name {
        "min" | "max" => {
            if args.len() != 2 {
                return Err(PlaceholderError::Eval(format!(
                    "`{name}` requires 2 arguments"
                )));
            }
            let (a, b) = (&args[0], &args[1]);
            if !a.is_float() && !b.is_float() {
                if let (Val::Int(x), Val::Int(y)) = (a, b) {
                    return Ok(Val::Int(if name == "min" {
                        (*x).min(*y)
                    } else {
                        (*x).max(*y)
                    }));
                }
            }
            let x = a
                .as_f64()
                .ok_or_else(|| PlaceholderError::Eval(format!("`{name}` arg 1 not numeric")))?;
            let y = b
                .as_f64()
                .ok_or_else(|| PlaceholderError::Eval(format!("`{name}` arg 2 not numeric")))?;
            Ok(Val::Float(if name == "min" { x.min(y) } else { x.max(y) }))
        }
        "int" => {
            if args.len() != 1 {
                return Err(PlaceholderError::Eval("`int` requires 1 argument".into()));
            }
            let n = args[0]
                .as_i64_trunc()
                .ok_or_else(|| PlaceholderError::Eval("`int` arg not numeric".into()))?;
            Ok(Val::Int(n))
        }
        "round" => {
            if args.len() != 1 {
                return Err(PlaceholderError::Eval("`round` requires 1 argument".into()));
            }
            match &args[0] {
                Val::Int(n) => Ok(Val::Int(*n)),
                v => {
                    let f = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("`round` arg not numeric".into()))?;
                    Ok(Val::Int(f.round() as i64))
                }
            }
        }
        "floor" => {
            if args.len() != 1 {
                return Err(PlaceholderError::Eval("`floor` requires 1 argument".into()));
            }
            match &args[0] {
                Val::Int(n) => Ok(Val::Int(*n)),
                v => {
                    let f = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("`floor` arg not numeric".into()))?;
                    Ok(Val::Int(f.floor() as i64))
                }
            }
        }
        "ceil" => {
            if args.len() != 1 {
                return Err(PlaceholderError::Eval("`ceil` requires 1 argument".into()));
            }
            match &args[0] {
                Val::Int(n) => Ok(Val::Int(*n)),
                v => {
                    let f = v
                        .as_f64()
                        .ok_or_else(|| PlaceholderError::Eval("`ceil` arg not numeric".into()))?;
                    Ok(Val::Int(f.ceil() as i64))
                }
            }
        }
        "digits" | "zdigits" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(PlaceholderError::Eval(format!(
                    "`{name}` requires 2 or 3 arguments"
                )));
            }
            let leading_zeros = name == "zdigits";
            let Val::Int(width_raw) = args[1] else {
                return Err(PlaceholderError::Eval(format!(
                    "`{name}` width must be integer"
                )));
            };
            let width = width_raw.clamp(0, 64) as usize;
            if args.len() == 3 {
                let Val::Int(dec_raw) = args[2] else {
                    return Err(PlaceholderError::Eval(format!(
                        "`{name}` decimals must be integer"
                    )));
                };
                let decimals = dec_raw.clamp(0, 64) as usize;
                let v = args[0]
                    .as_f64()
                    .ok_or_else(|| PlaceholderError::Eval(format!("`{name}` arg 1 not numeric")))?;
                let formatted = if leading_zeros {
                    format!("{v:0width$.decimals$}")
                } else {
                    format!("{v:width$.decimals$}")
                };
                Ok(Val::Str(formatted))
            } else {
                let n = args[0]
                    .as_i64_exact()
                    .ok_or_else(|| PlaceholderError::Eval(format!("`{name}` arg 1 not numeric")))?;
                let formatted = if leading_zeros {
                    format!("{n:0width$}")
                } else {
                    format!("{n:width$}")
                };
                Ok(Val::Str(formatted))
            }
        }
        _ => Err(PlaceholderError::Syntax(format!(
            "unknown function `{name}`"
        ))),
    }
}

fn lookup(
    ctx: &PlaceholderContext,
    name: &str,
    idx: Option<i64>,
    strict: bool,
) -> Result<Val, PlaceholderError> {
    let Some(entry) = ctx.vars.get(name) else {
        if strict {
            return Err(PlaceholderError::UnknownVariable(name.to_string()));
        }
        return Ok(Val::Int(0));
    };
    let force_float = is_known_float_key(name);
    match entry {
        CtxVal::Int(n) => Ok(if force_float {
            Val::Float(*n as f64)
        } else {
            Val::Int(*n)
        }),
        CtxVal::Float(f) => Ok(Val::Float(*f)),
        CtxVal::Bool(b) => Ok(Val::Bool(*b)),
        CtxVal::FloatOrPercent { .. } => {
            let resolved = ctx.resolve_float_or_percent(name, 0)?;
            Ok(Val::Float(resolved))
        }
        CtxVal::Scalar(s) => Ok(parse_scalar_string(s, force_float)),
        CtxVal::List(v) => {
            let i = idx.unwrap_or(0);
            if i < 0 {
                return if strict {
                    Err(PlaceholderError::Eval(format!("negative index {i}")))
                } else {
                    Ok(Val::Int(0))
                };
            }
            let Some(raw) = v.get(i as usize).or_else(|| v.first()) else {
                return Ok(Val::Int(0));
            };
            Ok(parse_scalar_string(raw, force_float))
        }
        CtxVal::IntList(v) => {
            let i = idx.unwrap_or(0);
            if i < 0 {
                return if strict {
                    Err(PlaceholderError::Eval(format!("negative index {i}")))
                } else {
                    Ok(Val::Int(0))
                };
            }
            let Some(&n) = v.get(i as usize).or_else(|| v.first()) else {
                return Ok(Val::Int(0));
            };
            Ok(if force_float {
                Val::Float(n as f64)
            } else {
                Val::Int(n)
            })
        }
        CtxVal::FloatList(v) => {
            let i = idx.unwrap_or(0);
            if i < 0 {
                return if strict {
                    Err(PlaceholderError::Eval(format!("negative index {i}")))
                } else {
                    Ok(Val::Float(0.0))
                };
            }
            let Some(&f) = v.get(i as usize).or_else(|| v.first()) else {
                return Ok(Val::Float(0.0));
            };
            Ok(Val::Float(f))
        }
    }
}

fn parse_scalar_string(raw: &str, force_float: bool) -> Val {
    if raw == "true" || raw == "True" {
        return Val::Bool(true);
    }
    if raw == "false" || raw == "False" {
        return Val::Bool(false);
    }
    if !force_float && !raw.contains('.') && !raw.contains('e') && !raw.contains('E') {
        if let Ok(n) = raw.trim().parse::<i64>() {
            return Val::Int(n);
        }
    }
    if let Ok(f) = raw.trim().parse::<f64>() {
        return Val::Float(f);
    }
    Val::Str(raw.to_string())
}

fn truthy(v: &Val) -> bool {
    match v {
        Val::Bool(b) => *b,
        Val::Int(n) => *n != 0,
        Val::Float(n) => n.abs() > 1e-12,
        Val::Str(s) => {
            let t = s.trim();
            !t.is_empty() && t != "0" && t != "false" && t != "False"
        }
    }
}

fn fmt_num(x: f64) -> String {
    if !x.is_finite() {
        return "0".into();
    }
    if (x - x.round()).abs() < 1e-9 && x.abs() < 1e15 {
        format!("{}", x.round() as i64)
    } else {
        let s = format!("{x:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency full-match regex engine (matching C++ `boost::regex_match`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ReAtom {
    Any,
    Lit(char),
    Class { negated: bool, ranges: Vec<ReRange> },
    AnchorStart,
    AnchorEnd,
    Group(Vec<Vec<ReNode>>),
}

#[derive(Debug, Clone)]
enum ReRange {
    Single(char),
    Range(char, char),
    Digit,
    NonDigit,
    Word,
    NonWord,
    Space,
    NonSpace,
}

#[derive(Debug, Clone)]
struct ReNode {
    atom: ReAtom,
    min: usize,
    max: Option<usize>,
}

fn regex_full_match(pattern: &str, subject: &str) -> Result<bool, PlaceholderError> {
    let pchars: Vec<char> = pattern.chars().collect();
    let mut pos = 0;
    let alts = parse_re_alts(&pchars, &mut pos, false)?;
    if pos != pchars.len() {
        return Err(PlaceholderError::InvalidRegex(format!(
            "unexpected token at position {pos} in `/{pattern}/`"
        )));
    }
    let schars: Vec<char> = subject.chars().collect();
    Ok(match_alts(&alts, &schars, 0).contains(&schars.len()))
}

fn parse_re_alts(
    p: &[char],
    pos: &mut usize,
    in_group: bool,
) -> Result<Vec<Vec<ReNode>>, PlaceholderError> {
    let mut alts = Vec::new();
    let mut seq = Vec::new();
    while *pos < p.len() {
        match p[*pos] {
            ')' if in_group => {
                *pos += 1;
                alts.push(seq);
                return Ok(alts);
            }
            '|' => {
                *pos += 1;
                alts.push(std::mem::take(&mut seq));
            }
            _ => {
                seq.push(parse_re_node(p, pos)?);
            }
        }
    }
    if in_group {
        return Err(PlaceholderError::InvalidRegex(
            "unclosed `(` in regex".into(),
        ));
    }
    alts.push(seq);
    Ok(alts)
}

fn parse_re_node(p: &[char], pos: &mut usize) -> Result<ReNode, PlaceholderError> {
    let atom = match p[*pos] {
        '.' => {
            *pos += 1;
            ReAtom::Any
        }
        '^' => {
            *pos += 1;
            ReAtom::AnchorStart
        }
        '$' => {
            *pos += 1;
            ReAtom::AnchorEnd
        }
        '(' => {
            *pos += 1;
            if *pos + 1 < p.len() && p[*pos] == '?' && p[*pos + 1] == ':' {
                *pos += 2;
            }
            ReAtom::Group(parse_re_alts(p, pos, true)?)
        }
        '[' => parse_re_class(p, pos)?,
        '\\' => {
            *pos += 1;
            if *pos >= p.len() {
                return Err(PlaceholderError::InvalidRegex(
                    "trailing backslash in regex".into(),
                ));
            }
            let c = p[*pos];
            *pos += 1;
            match c {
                'd' => ReAtom::Class {
                    negated: false,
                    ranges: vec![ReRange::Digit],
                },
                'D' => ReAtom::Class {
                    negated: false,
                    ranges: vec![ReRange::NonDigit],
                },
                'w' => ReAtom::Class {
                    negated: false,
                    ranges: vec![ReRange::Word],
                },
                'W' => ReAtom::Class {
                    negated: false,
                    ranges: vec![ReRange::NonWord],
                },
                's' => ReAtom::Class {
                    negated: false,
                    ranges: vec![ReRange::Space],
                },
                'S' => ReAtom::Class {
                    negated: false,
                    ranges: vec![ReRange::NonSpace],
                },
                'n' => ReAtom::Lit('\n'),
                'r' => ReAtom::Lit('\r'),
                't' => ReAtom::Lit('\t'),
                other => ReAtom::Lit(other),
            }
        }
        '*' | '+' | '?' => {
            return Err(PlaceholderError::InvalidRegex(format!(
                "dangling quantifier `{}`",
                p[*pos]
            )));
        }
        other => {
            *pos += 1;
            ReAtom::Lit(other)
        }
    };

    let (min, max) = if *pos < p.len() {
        match p[*pos] {
            '*' => {
                *pos += 1;
                if *pos < p.len() && p[*pos] == '?' {
                    *pos += 1;
                }
                (0, None)
            }
            '+' => {
                *pos += 1;
                if *pos < p.len() && p[*pos] == '?' {
                    *pos += 1;
                }
                (1, None)
            }
            '?' => {
                *pos += 1;
                if *pos < p.len() && p[*pos] == '?' {
                    *pos += 1;
                }
                (0, Some(1))
            }
            '{' => parse_re_braces(p, pos)?,
            _ => (1, Some(1)),
        }
    } else {
        (1, Some(1))
    };

    Ok(ReNode { atom, min, max })
}

fn parse_re_braces(
    p: &[char],
    pos: &mut usize,
) -> Result<(usize, Option<usize>), PlaceholderError> {
    let save = *pos;
    *pos += 1; // skip '{'
    let start = *pos;
    while *pos < p.len() && p[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == start {
        *pos = save;
        return Ok((1, Some(1)));
    }
    let min: usize = p[start..*pos]
        .iter()
        .collect::<String>()
        .parse()
        .map_err(|_| PlaceholderError::InvalidRegex("invalid quantifier".into()))?;
    if *pos < p.len() && p[*pos] == '}' {
        *pos += 1;
        return Ok((min, Some(min)));
    }
    if *pos < p.len() && p[*pos] == ',' {
        *pos += 1;
        let max_start = *pos;
        while *pos < p.len() && p[*pos].is_ascii_digit() {
            *pos += 1;
        }
        if *pos < p.len() && p[*pos] == '}' {
            let max = if *pos == max_start {
                None
            } else {
                Some(
                    p[max_start..*pos]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .map_err(|_| PlaceholderError::InvalidRegex("invalid quantifier".into()))?,
                )
            };
            *pos += 1;
            return Ok((min, max));
        }
    }
    *pos = save;
    Ok((1, Some(1)))
}

fn parse_re_class(p: &[char], pos: &mut usize) -> Result<ReAtom, PlaceholderError> {
    *pos += 1; // skip '['
    let negated = if *pos < p.len() && p[*pos] == '^' {
        *pos += 1;
        true
    } else {
        false
    };
    let mut ranges = Vec::new();
    while *pos < p.len() && p[*pos] != ']' {
        let item = parse_re_class_item(p, pos)?;
        if let ReRange::Single(a) = item {
            if *pos + 1 < p.len() && p[*pos] == '-' && p[*pos + 1] != ']' {
                *pos += 1; // skip '-'
                if let ReRange::Single(b) = parse_re_class_item(p, pos)? {
                    ranges.push(ReRange::Range(a, b));
                    continue;
                }
            }
        }
        ranges.push(item);
    }
    if *pos >= p.len() || p[*pos] != ']' {
        return Err(PlaceholderError::InvalidRegex(
            "unclosed `[` in regex".into(),
        ));
    }
    *pos += 1;
    Ok(ReAtom::Class { negated, ranges })
}

fn parse_re_class_item(p: &[char], pos: &mut usize) -> Result<ReRange, PlaceholderError> {
    if p[*pos] == '\\' {
        *pos += 1;
        if *pos >= p.len() {
            return Err(PlaceholderError::InvalidRegex(
                "trailing backslash in char class".into(),
            ));
        }
        let c = p[*pos];
        *pos += 1;
        Ok(match c {
            'd' => ReRange::Digit,
            'D' => ReRange::NonDigit,
            'w' => ReRange::Word,
            'W' => ReRange::NonWord,
            's' => ReRange::Space,
            'S' => ReRange::NonSpace,
            'n' => ReRange::Single('\n'),
            'r' => ReRange::Single('\r'),
            't' => ReRange::Single('\t'),
            other => ReRange::Single(other),
        })
    } else {
        let c = p[*pos];
        *pos += 1;
        Ok(ReRange::Single(c))
    }
}

fn match_char_class(negated: bool, ranges: &[ReRange], ch: char) -> bool {
    let hit = ranges.iter().any(|r| match r {
        ReRange::Single(c) => *c == ch,
        ReRange::Range(a, b) => ch >= *a && ch <= *b,
        ReRange::Digit => ch.is_ascii_digit(),
        ReRange::NonDigit => !ch.is_ascii_digit(),
        ReRange::Word => ch.is_ascii_alphanumeric() || ch == '_',
        ReRange::NonWord => !(ch.is_ascii_alphanumeric() || ch == '_'),
        ReRange::Space => ch.is_whitespace(),
        ReRange::NonSpace => !ch.is_whitespace(),
    });
    if negated {
        !hit
    } else {
        hit
    }
}

/// NFA set-propagation matcher: returns all reachable end indices from `start`.
fn match_alts(alts: &[Vec<ReNode>], s: &[char], start: usize) -> Vec<usize> {
    let mut ends = Vec::new();
    for seq in alts {
        for pos in match_seq(seq, s, vec![start]) {
            if !ends.contains(&pos) {
                ends.push(pos);
            }
        }
    }
    ends
}

fn match_seq(seq: &[ReNode], s: &[char], mut states: Vec<usize>) -> Vec<usize> {
    for node in seq {
        if states.is_empty() {
            break;
        }
        states = match_node(node, s, states);
    }
    states
}

fn match_node(node: &ReNode, s: &[char], starts: Vec<usize>) -> Vec<usize> {
    let mut result = Vec::new();
    for start in starts {
        let mut current = vec![start];
        let mut count = 0usize;
        if node.min == 0 && !result.contains(&start) {
            result.push(start);
        }
        loop {
            if let Some(max) = node.max {
                if count >= max {
                    break;
                }
            }
            let mut next = Vec::new();
            for &pos in &current {
                for end_pos in match_atom(&node.atom, s, pos) {
                    if !next.contains(&end_pos) {
                        next.push(end_pos);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            count += 1;
            let mut progressed = false;
            for &pos in &next {
                if count >= node.min && !result.contains(&pos) {
                    result.push(pos);
                    progressed = true;
                }
            }
            // Prevent infinite loop on zero-width repetitions when unbounded.
            if node.max.is_none() && next == current && !progressed {
                break;
            }
            current = next;
        }
    }
    result
}

fn match_atom(atom: &ReAtom, s: &[char], pos: usize) -> Vec<usize> {
    match atom {
        ReAtom::Any => {
            if pos < s.len() {
                vec![pos + 1]
            } else {
                Vec::new()
            }
        }
        ReAtom::Lit(c) => {
            if pos < s.len() && s[pos] == *c {
                vec![pos + 1]
            } else {
                Vec::new()
            }
        }
        ReAtom::Class { negated, ranges } => {
            if pos < s.len() && match_char_class(*negated, ranges, s[pos]) {
                vec![pos + 1]
            } else {
                Vec::new()
            }
        }
        ReAtom::AnchorStart => {
            if pos == 0 {
                vec![pos]
            } else {
                Vec::new()
            }
        }
        ReAtom::AnchorEnd => {
            if pos == s.len() {
                vec![pos]
            } else {
                Vec::new()
            }
        }
        ReAtom::Group(alts) => match_alts(alts, s, pos),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_literal_text_is_preserved() {
        let template = "café 温度 \u{1f321} e\u{301}\n";
        assert_eq!(
            expand_placeholders(template, &PlaceholderContext::new()),
            template
        );
    }

    #[test]
    fn string_literal_escaped_non_ascii_does_not_panic() {
        let ctx = PlaceholderContext::new();
        assert_eq!(try_expand_placeholders("{\"\\é\"}", &ctx).unwrap(), "é");
        assert_eq!(
            try_expand_placeholders("{\"a\\温b\"}", &ctx).unwrap(),
            "a温b"
        );
        assert_eq!(try_expand_placeholders("{\"\\n\"}", &ctx).unwrap(), "\n");
    }

    #[test]
    fn unicode_nested_selected_branches_are_preserved() {
        let mut ctx = PlaceholderContext::new();
        let template =
            "{if outer}café {if inner}温度{elsif alternate}熱{else}冷{endif}{else}無{endif}";
        for (outer, inner, alternate, expected) in [
            (1, 1, 0, "café 温度"),
            (1, 0, 1, "café 熱"),
            (1, 0, 0, "café 冷"),
            (0, 1, 1, "無"),
        ] {
            ctx.set("outer", outer);
            ctx.set("inner", inner);
            ctx.set("alternate", alternate);
            assert_eq!(expand_placeholders(template, &ctx), expected);
        }
    }

    #[test]
    fn unicode_surrounding_expressions_and_legacy_placeholders_is_preserved() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("temperature", 210);
        for template in [
            "café{temperature + 1}温度[temperature]度",
            "{if 1}café{temperature + 1}温度[temperature]度{endif}",
        ] {
            assert_eq!(expand_placeholders(template, &ctx), "café211温度210度");
        }
    }

    #[test]
    fn unicode_inserted_context_and_expression_strings_are_preserved() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("label", "café 温度");
        ctx.set_list("labels", ["熱", "冷"]);
        for template in [
            "[label]|{label}|{labels[1]}|{\"café 温度\"}",
            "{if 1}{if 1}[label]|{label}|{labels[1]}|{\"café 温度\"}{endif}{endif}",
        ] {
            assert_eq!(
                expand_placeholders(template, &ctx),
                "café 温度|café 温度|冷|café 温度"
            );
        }
    }

    #[test]
    fn expands_layer_change_template() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("layer_num", 0);
        ctx.set("total_layer_count", 42);
        let out = expand_placeholders(
            "; layer num/total_layer_count: {layer_num+1}/[total_layer_count]\nM73 L{layer_num+1}\nM991 S0 P{layer_num} ;notify layer change",
            &ctx,
        );
        assert!(out.contains("1/42"), "{out}");
        assert!(out.contains("M73 L1"), "{out}");
        assert!(out.contains("M991 S0 P0"), "{out}");
    }

    #[test]
    fn if_else_picks_a_branch() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("long_retraction_when_cut", 1);
        let out = expand_placeholders("{if long_retraction_when_cut}YES{else}NO{endif}", &ctx);
        assert_eq!(out, "YES");
        ctx.set("long_retraction_when_cut", 0);
        let out = expand_placeholders("{if long_retraction_when_cut}YES{else}NO{endif}", &ctx);
        assert_eq!(out, "NO");
    }

    #[test]
    fn nested_z_park_uses_max_layer() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("max_layer_z", 20.2);
        let out = expand_placeholders(
            "{if (100.0 - max_layer_z/2) > 0}\n{if (max_layer_z + 100.0 - max_layer_z/2) < 320}\nG1 Z{max_layer_z + 100.0 - max_layer_z/2} F600\n{else}\nG1 Z320 F600\n{endif}\n{else}\nG1 Z{max_layer_z + 4.0} F600\n{endif}",
            &ctx,
        );
        assert!(out.contains("G1 Z110.1 F600"), "{out}");
        assert!(!out.contains("G1 Z320"), "{out}");
    }

    #[test]
    fn max_of_flush_and_floor() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("flush_volumetric_speeds", 12);
        ctx.set("current_filament_id", 0);
        let out = expand_placeholders(
            "F{max((flush_volumetric_speeds[current_filament_id]/2.4053*60), 200)}",
            &ctx,
        );
        assert!(out.starts_with('F'), "{out}");
        let n: f64 = out[1..].parse().unwrap();
        assert!((n - 12.0 / 2.4053 * 60.0).abs() < 1e-3, "{out}");
    }

    #[test]
    fn elsif_chain() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("bed_temperature", 40);
        let out = expand_placeholders(
            "{if (bed_temperature >45)}HI{elsif(bed_temperature >35)}MID{else}LO{endif}",
            &ctx,
        );
        assert_eq!(out, "MID");
    }

    #[test]
    fn array_index_and_modulo() {
        let mut ctx = PlaceholderContext::new();
        ctx.set_list("first_layer_print_min", [1.5, 2.25]);
        ctx.set("filament_map", 1);
        ctx.set("filament_type", "PLA");
        let out = expand_placeholders(
            "{first_layer_print_min[0]},{first_layer_print_min[1]} T{filament_map[0] % 2} {if filament_type[0] == \"PLA\"}yes{else}no{endif}",
            &ctx,
        );
        assert_eq!(out, "1.5,2.25 T1 yes");
        let mut list = PlaceholderContext::new();
        list.set_list("filament_map", [1]);
        list.set("initial_no_support_filament_id", 0);
        assert_eq!(
            expand_placeholders(
                "T{filament_map[initial_no_support_filament_id] % 2} G151 P{filament_map[initial_no_support_filament_id] % 2} M",
                &list,
            ),
            "T1 G151 P1 M"
        );
    }

    #[test]
    fn unary_plus_zero() {
        let ctx = PlaceholderContext::new();
        assert_eq!(expand_placeholders("Z{+0.0}", &ctx), "Z0");
    }

    #[test]
    fn ternary_picks_then_or_else() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("farthest_point_timelapse_enabled", 1);
        ctx.set("layer_z", 0.2);
        assert_eq!(
            expand_placeholders(
                "Z{layer_z + (farthest_point_timelapse_enabled ? 0.0 : 0.4)}",
                &ctx,
            ),
            "Z0.2"
        );
        ctx.set("farthest_point_timelapse_enabled", 0);
        assert_eq!(
            expand_placeholders(
                "Z{layer_z + (farthest_point_timelapse_enabled ? 0.0 : 0.4)}",
                &ctx,
            ),
            "Z0.6"
        );
    }

    #[test]
    fn h2c_timelapse_traditional_no_safe_pos() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("spiral_mode", 0);
        ctx.set("timelapse_inline_photo", 0);
        ctx.set("has_timelapse_safe_pos", 0);
        ctx.set("most_used_physical_extruder_id", 0);
        ctx.set("curr_physical_extruder_id", 0);
        ctx.set("timelapse_type", 0);
        ctx.set("farthest_point_timelapse_enabled", 1);
        ctx.set("layer_z", 0.2);
        ctx.set("max_layer_z", 20);
        let out = expand_placeholders(
            "{if !spiral_mode && !timelapse_inline_photo}\nM993 A2 B2 C2\n{endif}\n{if !spiral_mode && !(has_timelapse_safe_pos) }\n{if most_used_physical_extruder_id!= curr_physical_extruder_id || timelapse_type == 1}\nM83\nG1 Z{max_layer_z + 0.4} F1200\n{endif}\n{endif}\n{if timelapse_inline_photo}\nM971 S11\n{elsif has_timelapse_safe_pos && !spiral_mode}\nM9711 U\n{else}\n{if spiral_mode}\nM971 S11\n{else}\nM9711 M{timelapse_type} E{most_used_physical_extruder_id} Z{layer_z + (farthest_point_timelapse_enabled ? 0.0 : 0.4)} S11 C10 O0 T3000\n{endif}\n{endif}\n",
            &ctx,
        );
        assert!(out.contains("M993 A2 B2 C2"), "{out}");
        assert!(out.contains("M9711 M0 E0 Z0.2 S11 C10 O0 T3000"), "{out}");
        assert!(!out.contains("M83"), "{out}");
        assert!(!out.contains("G1 Z20.4"), "{out}");
        assert!(!out.contains("{if"), "{out}");
        assert!(!out.contains("?"), "{out}");
    }

    #[test]
    fn h2c_timelapse_traditional_safe_pos_uses_uv() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("spiral_mode", 0);
        ctx.set("timelapse_inline_photo", 0);
        ctx.set("has_timelapse_safe_pos", 1);
        ctx.set("timelapse_pos_x", 88);
        ctx.set("timelapse_pos_y", 20);
        ctx.set("most_used_physical_extruder_id", 1);
        ctx.set("curr_physical_extruder_id", 1);
        ctx.set("timelapse_type", 0);
        ctx.set("farthest_point_timelapse_enabled", 1);
        ctx.set("layer_z", 0.2);
        let out = expand_placeholders(
            "{if timelapse_inline_photo}\nM971 S11\n{elsif has_timelapse_safe_pos && !spiral_mode}\nM9711 M{timelapse_type} E{most_used_physical_extruder_id} U{timelapse_pos_x} V{timelapse_pos_y} Z{layer_z + (farthest_point_timelapse_enabled ? 0.0 : 0.4)}\n{else}\nM9711 M{timelapse_type} E{most_used_physical_extruder_id} Z{layer_z}\n{endif}\n",
            &ctx,
        );
        assert!(out.contains("M9711 M0 E1 U88 V20 Z0.2"), "{out}");
        assert!(!out.contains("{if"), "{out}");
    }

    #[test]
    fn h2c_wrapping_g39_on_layers_3_10_19() {
        let mut ctx = PlaceholderContext::new();
        ctx.set("spiral_mode", 0);
        let tmpl = "{if !spiral_mode}\n{if layer_num == 3 || layer_num == 10 || layer_num == 19}\nG39\nG1 Y295 F30000\n{endif}\n{endif}\n";
        ctx.set("layer_num", 3);
        let on = expand_placeholders(tmpl, &ctx);
        assert!(on.contains("G39"), "{on}");
        assert!(on.contains("G1 Y295 F30000"), "{on}");
        assert!(!on.contains("{if"), "{on}");
        ctx.set("layer_num", 4);
        let off = expand_placeholders(tmpl, &ctx);
        assert!(!off.contains("G39"), "{off}");
        ctx.set("layer_num", 3);
        ctx.set("spiral_mode", 1);
        let spiral = expand_placeholders(tmpl, &ctx);
        assert!(!spiral.contains("G39"), "{spiral}");
    }

    #[test]
    fn h2c_wrapping_oracle_template_hits_3_10_19() {
        let Some(paths) = crate::bbl_oracle_paths() else {
            return;
        };
        let mut s = crate::SliceSettings::default();
        crate::overlay_bbl_profile(&mut s, &paths.machine).unwrap();
        let mut hits = Vec::new();
        for n in 0..25 {
            let ctx = s.placeholder_wrapping_context(n, 0.2 * (n as f64 + 1.0), 20.0);
            let out = expand_placeholders(&s.wrapping_detection_gcode, &ctx);
            if out.lines().any(|l| l.trim() == "G39") {
                hits.push(n);
            }
        }
        assert_eq!(hits, vec![3, 10, 19], "{hits:?}");
    }

    #[test]
    fn calibration_h2c_precool_and_sync_ceil_expand_cleanly() {
        let mut ctx = PlaceholderContext::new();
        ctx.set_list("filament_pre_cooling_temperature_nc", [0, 150]);
        ctx.set("next_filament_id", 1);
        ctx.set("flush_length", 100.0);
        let out = expand_placeholders(
            "M620.15 P[filament_pre_cooling_temperature_nc[next_filament_id]]\nSYNC T{ceil(flush_length / 125) * 5}",
            &ctx,
        );
        assert_eq!(out, "M620.15 P150\nSYNC T5");
    }
}
