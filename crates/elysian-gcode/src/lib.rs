//! G-code writer and processor.

#![forbid(unsafe_code)]

mod cooling;
mod envelope;
mod motion;
mod parse;
mod paths;
mod processor;
mod timelapse;
mod writer;

#[cfg(test)]
mod tests;

use thiserror::Error;

pub use cooling::{
    additional_fan_percent, apply_layer_cooling_slowdown, apply_part_cooling, part_fan_percent,
    set_additional_fan_gcode, set_exhaust_fan_gcode, set_fan_gcode,
};
pub use motion::{format_fixed_point, GCodeWriter};
pub use parse::{
    assert_matches_cpp, assert_matches_cpp_with, layer_stats, parse_config_comments, parse_gcode,
    validate_gcode, GcodeReport, GcodeValidation, LayerStats,
};
pub use processor::{
    format_time_dhms, process_gcode, process_gcode_moves, ExtruderUsage, FeatureTime,
    FilamentUsage, MoveRole, ProcessedMove, ProcessedToolpath, ProcessorResult,
};
pub use writer::{
    expand_change_filament_gcode, write_gcode, write_gcode_and_process, write_gcode_for_objects,
    write_gcode_for_objects_with_options, write_gcode_with_options, GcodeOptions,
    ToolchangeContext,
};

#[derive(Debug, Error)]
pub enum GcodeError {
    #[error("format: {0}")]
    Format(#[from] std::fmt::Error),
}
