use serde::Serialize;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct BoundingBox {
    pub min_x: f64,
    pub max_x: f64,
    pub min_y: f64,
    pub max_y: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LayerInfo {
    pub z: f64,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GcodeSummary {
    pub path: String,
    pub file_size_bytes: u64,
    pub total_lines: usize,
    pub layer_count: usize,
    pub max_z: f64,
    pub relative_extrusion: bool,
    pub nozzle_temp: Option<f64>,
    pub bed_temp: Option<f64>,
    pub fan_speed: Option<u8>,
    pub bbox: Option<BoundingBox>,
    pub probe_point: Option<(f64, f64)>,
}

pub struct ResumeOptions {
    pub target_z: Option<f64>,
    pub from_line: Option<usize>,
    pub nozzle_temp: Option<f64>,
    pub bed_temp: Option<f64>,
    pub prime_x: f64,
    pub prime_y: f64,
}

impl Default for ResumeOptions {
    fn default() -> Self {
        Self {
            target_z: None,
            from_line: None,
            nozzle_temp: None,
            bed_temp: None,
            prime_x: 5.0,
            // Start purge at Y=20mm to clear glass bed binder clips on Ender 3 / V2
            prime_y: 20.0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeResult {
    pub output_path: String,
    pub resume_z: f64,
    pub start_line: usize,
    pub preamble_lines: usize,
    pub commands_written: usize,
    pub nozzle_temp: f64,
    pub bed_temp: f64,
    pub fan_speed: u8,
    pub relative_extrusion: bool,
    pub bed_prime_used: bool,
}

/// Strip `;` comment and trim whitespace.
pub fn strip_comment(line: &str) -> &str {
    match line.find(';') {
        Some(idx) => line[..idx].trim(),
        None => line.trim(),
    }
}

pub fn is_motion_cmd(cmd: &str) -> bool {
    cmd.starts_with("G0 ")
        || cmd.starts_with("G1 ")
        || cmd.starts_with("G2 ")
        || cmd.starts_with("G3 ")
}

pub fn parse_param(line: &str, prefix: char) -> Option<f64> {
    for tok in line.split_whitespace() {
        if let Some(rest) = tok.strip_prefix(prefix) {
            if let Ok(v) = rest.parse::<f64>() {
                return Some(v);
            }
        }
    }
    None
}

fn parse_z_marker(trimmed: &str) -> Option<f64> {
    if let Some(rest) = trimmed.strip_prefix(";Z:") {
        return rest.trim().parse::<f64>().ok();
    }
    None
}

fn is_end_gcode_marker(trimmed: &str, cmd: &str, has_seen_extrusion: bool) -> bool {
    if !has_seen_extrusion {
        return false;
    }
    if trimmed.starts_with(";End of Gcode")
        || trimmed.starts_with("; EXECUTABLE_BLOCK_END")
        || trimmed.starts_with("; END_GCODE")
    {
        return true;
    }
    if cmd.starts_with("M104 ") && parse_param(cmd, 'S').is_some_and(|s| s <= 0.0) {
        return true;
    }
    false
}

/// Inspect a G-code file: extract bounding box, layer info, temps, and optional probe XY point at `probe_z`.
/// Supports Orca/PrusaSlicer (`;Z:`), Cura (`G0/G1 Z` with Z-hop filtering), G2/G3 arcs, and G90/G91 end-gcode filtering.
pub fn inspect_gcode(path: &Path, probe_z: Option<f64>) -> Result<GcodeSummary, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Cannot stat {}: {e}", path.display()))?;
    let file = File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let reader = BufReader::new(file);

    let mut total_lines = 0usize;
    let mut layers: Vec<LayerInfo> = Vec::new();
    let mut cur_z = 0.0f64;
    let mut pending_z = 0.0f64;
    let mut max_z = 0.0f64;
    let mut last_recorded_z = -1.0f64;
    let mut relative_extrusion = false;
    let mut relative_pos = false;
    let mut nozzle_temp = None;
    let mut bed_temp = None;
    let mut fan_speed = None;

    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut has_xy = false;

    let mut best_probe: Option<(f64, f64)> = None;
    let mut has_seen_extrusion = false;
    let mut seen_first_layer = false;
    let mut in_end_gcode = false;

    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        total_lines = line_no;
        let line = line_res.map_err(|e| format!("Read error at line {line_no}: {e}"))?;
        let trimmed = line.trim();
        let cmd = strip_comment(trimmed);

        if is_end_gcode_marker(trimmed, cmd, has_seen_extrusion) {
            in_end_gcode = true;
        }
        if in_end_gcode {
            continue;
        }

        if (trimmed.starts_with(";LAYER_CHANGE") || trimmed == ";LAYER:0") && !seen_first_layer {
            seen_first_layer = true;
            // Reset any start-gcode purge line captured before the first actual layer
            min_x = f64::INFINITY;
            max_x = f64::NEG_INFINITY;
            min_y = f64::INFINITY;
            max_y = f64::NEG_INFINITY;
            has_xy = false;
            best_probe = None;
            layers.clear();
            max_z = 0.0;
            last_recorded_z = -1.0;
        }

        if let Some(z) = parse_z_marker(trimmed) {
            cur_z = z;
            pending_z = z;
            if z > max_z {
                max_z = z;
            }
            if (z - last_recorded_z).abs() > 1e-4 {
                layers.push(LayerInfo { z, line: line_no });
                last_recorded_z = z;
            }
            continue;
        }

        if cmd.is_empty() {
            continue;
        }

        if cmd == "G90" {
            relative_pos = false;
        } else if cmd == "G91" {
            relative_pos = true;
        } else if cmd == "M83" {
            relative_extrusion = true;
        } else if cmd == "M82" {
            relative_extrusion = false;
        } else if cmd.starts_with("M104 ") || cmd.starts_with("M109 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                if s > 0.0 {
                    nozzle_temp = Some(s);
                }
            }
        } else if cmd.starts_with("M140 ") || cmd.starts_with("M190 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                if s > 0.0 {
                    bed_temp = Some(s);
                }
            }
        } else if cmd.starts_with("M106 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                fan_speed = Some(s.clamp(0.0, 255.0) as u8);
            }
        } else if cmd == "M107" {
            fan_speed = Some(0);
        } else if is_motion_cmd(cmd) && !relative_pos {
            if let Some(z) = parse_param(cmd, 'Z') {
                pending_z = z;
            }
            let has_e = parse_param(cmd, 'E').is_some_and(|e| e > 0.0);
            if has_e {
                has_seen_extrusion = true;
                // Commit Z only when actually extruding so Z-hop moves are ignored
                if pending_z > 0.0 {
                    cur_z = pending_z;
                    if cur_z > max_z {
                        max_z = cur_z;
                    }
                    if (cur_z - last_recorded_z).abs() > 1e-4 {
                        layers.push(LayerInfo {
                            z: cur_z,
                            line: line_no,
                        });
                        last_recorded_z = cur_z;
                    }
                }
                if let (Some(x), Some(y)) = (parse_param(cmd, 'X'), parse_param(cmd, 'Y')) {
                    has_xy = true;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);

                    if let Some(pz) = probe_z {
                        if best_probe.is_none() && (cur_z - pz).abs() <= 0.25 {
                            best_probe = Some((x, y));
                        }
                    } else if best_probe.is_none() && cur_z >= 1.0 {
                        best_probe = Some((x, y));
                    }
                }
            }
        }
    }

    Ok(GcodeSummary {
        path: path.display().to_string(),
        file_size_bytes: meta.len(),
        total_lines,
        layer_count: layers.len(),
        max_z,
        relative_extrusion,
        nozzle_temp,
        bed_temp,
        fan_speed,
        bbox: if has_xy {
            Some(BoundingBox {
                min_x,
                max_x,
                min_y,
                max_y,
            })
        } else {
            None
        },
        probe_point: best_probe,
    })
}

/// Generate a safe resumed G-code file starting at `target_z` or `from_line`.
/// Preserves M82/M83 (`G92 E<last_e>`), handles G2/G3 arcs, avoids Z=0.3 bed priming
/// on tall/corner parts, and moves back to `(last_x, last_y, resume_z)` with `last_f` before resuming.
pub fn prepare_resume(
    src_path: &Path,
    out_path: &Path,
    opts: &ResumeOptions,
) -> Result<ResumeResult, String> {
    if opts.target_z.is_none() && opts.from_line.is_none() {
        return Err("Either target_z or from_line must be specified".to_string());
    }

    let file = File::open(src_path).map_err(|e| format!("Cannot open {}: {e}", src_path.display()))?;
    let reader = BufReader::new(file);

    let mut active_nozzle: Option<f64> = None;
    let mut active_bed: Option<f64> = None;
    let mut active_fan = 0u8;
    let mut relative_extrusion = false;
    let mut relative_pos = false;
    let mut cur_z = 0.0f64;
    let mut pending_z = 0.0f64;
    let mut last_e = 0.0f64;
    let mut last_x: Option<f64> = None;
    let mut last_y: Option<f64> = None;
    let mut last_f: Option<f64> = None;
    let mut has_seen_extrusion = false;
    let mut seen_first_layer = false;
    let mut start_line: Option<usize> = None;
    let mut resume_z = 0.0f64;

    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;

    let all_lines: Vec<String> = reader
        .lines()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed reading G-code: {e}"))?;

    for (idx, line) in all_lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();

        if let Some(fl) = opts.from_line {
            if line_no >= fl {
                start_line = Some(line_no);
                resume_z = opts.target_z.unwrap_or(cur_z);
                break;
            }
        }

        if (trimmed.starts_with(";LAYER_CHANGE") || trimmed == ";LAYER:0") && !seen_first_layer {
            seen_first_layer = true;
            min_x = f64::INFINITY;
            min_y = f64::INFINITY;
        }

        if let Some(z) = parse_z_marker(trimmed) {
            cur_z = z;
            pending_z = z;
            if let Some(tz) = opts.target_z {
                if z + 1e-6 >= tz {
                    start_line = Some(line_no);
                    resume_z = z;
                    break;
                }
            }
        }

        let cmd = strip_comment(trimmed);
        if cmd == "G90" {
            relative_pos = false;
        } else if cmd == "G91" {
            relative_pos = true;
        } else if cmd == "M83" {
            relative_extrusion = true;
        } else if cmd == "M82" {
            relative_extrusion = false;
        } else if cmd.starts_with("G92 ") {
            if let Some(e) = parse_param(cmd, 'E') {
                last_e = e;
            }
        } else if cmd.starts_with("M104 ") || cmd.starts_with("M109 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                if s > 0.0 {
                    active_nozzle = Some(s);
                }
            }
        } else if cmd.starts_with("M140 ") || cmd.starts_with("M190 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                if s > 0.0 {
                    active_bed = Some(s);
                }
            }
        } else if cmd.starts_with("M106 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                active_fan = s.clamp(0.0, 255.0) as u8;
            }
        } else if cmd == "M107" {
            active_fan = 0;
        } else if is_motion_cmd(cmd) && !relative_pos {
            if let Some(f) = parse_param(cmd, 'F') {
                if f > 0.0 {
                    last_f = Some(f);
                }
            }
            if let Some(z) = parse_param(cmd, 'Z') {
                pending_z = z;
            }
            let e_param = parse_param(cmd, 'E');
            let is_extruding = e_param.is_some_and(|e| e > 0.0);

            // Cura fallback: trigger target_z when an extruding move happens at pending_z >= target_z
            if is_extruding && has_seen_extrusion {
                if let Some(tz) = opts.target_z {
                    if pending_z + 1e-6 >= tz {
                        start_line = Some(line_no);
                        resume_z = pending_z;
                        break;
                    }
                }
            }

            if let Some(e) = e_param {
                if e > 0.0 {
                    has_seen_extrusion = true;
                    if pending_z > 0.0 {
                        cur_z = pending_z;
                    }
                }
                if relative_extrusion {
                    last_e += e;
                } else {
                    last_e = e;
                }
            }
            if let Some(x) = parse_param(cmd, 'X') {
                last_x = Some(x);
                if has_seen_extrusion {
                    min_x = min_x.min(x);
                }
            }
            if let Some(y) = parse_param(cmd, 'Y') {
                last_y = Some(y);
                if has_seen_extrusion {
                    min_y = min_y.min(y);
                }
            }
        }
    }

    let orig_start_idx = start_line.ok_or_else(|| {
        format!(
            "Could not find target layer/line in {} (max Z reached: {cur_z:.2})",
            src_path.display()
        )
    })? - 1;
    let mut cut_idx = orig_start_idx;

    // Skip any leading wipe/retract sequence right after `;Z:...` so we don't wipe across the cooled part
    let mut skipped_wipe = false;
    let mut probe_idx = cut_idx;
    let limit = (cut_idx + 40).min(all_lines.len());
    while probe_idx < limit {
        let t = all_lines[probe_idx].trim();
        if t.contains(";WIPE_END") {
            cut_idx = probe_idx + 1;
            skipped_wipe = true;
            break;
        }
        if t.starts_with(";TYPE:") {
            break;
        }
        probe_idx += 1;
    }

    // Re-sync `last_e`, `last_x`, `last_y`, `last_f` across any skipped wipe lines
    for line in &all_lines[orig_start_idx..cut_idx] {
        let cmd = strip_comment(line);
        if cmd == "M83" {
            relative_extrusion = true;
        } else if cmd == "M82" {
            relative_extrusion = false;
        } else if cmd.starts_with("G92 ") {
            if let Some(e) = parse_param(cmd, 'E') {
                last_e = e;
            }
        } else if is_motion_cmd(cmd) {
            if let Some(x) = parse_param(cmd, 'X') {
                last_x = Some(x);
            }
            if let Some(y) = parse_param(cmd, 'Y') {
                last_y = Some(y);
            }
            if let Some(f) = parse_param(cmd, 'F') {
                if f > 0.0 {
                    last_f = Some(f);
                }
            }
            if let Some(e) = parse_param(cmd, 'E') {
                if relative_extrusion {
                    last_e += e;
                } else {
                    last_e = e;
                }
            }
        }
    }

    let nozzle = opts.nozzle_temp.or(active_nozzle).unwrap_or(0.0);
    let bed = opts.bed_temp.or(active_bed).unwrap_or(0.0);
    let cold_dry_run = nozzle <= 0.0 && bed <= 0.0;

    // Only drop to Z=0.3 for a bed prime line if heating is active, the part is low (<=10mm),
    // AND doesn't occupy the prime strip (prevents X-gantry collision on KP3S Pro / Ender 3).
    let prime_corner_occupied = min_x < (opts.prime_x + 15.0) && min_y < (opts.prime_y + 55.0);
    let safe_bed_prime = !cold_dry_run && resume_z <= 10.0 && !prime_corner_occupied;

    let heat_block = if cold_dry_run {
        String::new()
    } else {
        format!(
            "M140 S{bed:.0}\n\
             M104 S{nozzle:.0}\n\
             M190 S{bed:.0}\n\
             M109 S{nozzle:.0}\n\
             M106 S{active_fan}\n"
        )
    };

    let prime_block = if cold_dry_run {
        String::new()
    } else if safe_bed_prime {
        // Two-pass purge line + dry wipe move to cleanly shear off any nozzle ooze in the corner
        format!(
            "M83\n\
             G92 E0\n\
             G1 Z0.3 F600\n\
             G1 X{:.2} Y{:.2} E4.0 F600\n\
             G1 X{:.2} Y{:.2} F3000\n\
             G1 X{:.2} Y{:.2} E2.5 F600\n\
             G1 E-0.8 F2400\n\
             G1 X{:.2} Y{:.2} F6000\n",
            opts.prime_x,
            opts.prime_y + 50.0,
            opts.prime_x + 0.6,
            opts.prime_y + 50.0,
            opts.prime_x + 0.6,
            opts.prime_y + 5.0,
            opts.prime_x + 0.6,
            opts.prime_y,
        )
    } else {
        "M83\n\
         G92 E0\n\
         G1 E3.0 F300\n\
         G1 E-0.8 F2400\n"
            .to_string()
    };

    // Travel at safe clearance height directly over (last_x, last_y), drop to exact resume_z,
    // unretract the prime retract (unless slicer's own unretract follows skipped wipe),
    // restore extrusion mode + E position, and restore feedrate.
    let return_travel = match (last_x, last_y) {
        (Some(x), Some(y)) => format!("G0 X{x:.3} Y{y:.3} F3000\n"),
        _ => String::new(),
    };
    let unretract_cmd = if skipped_wipe || cold_dry_run {
        String::new()
    } else {
        "G1 E0.8 F1800\n".to_string()
    };
    let restore_feedrate = format!("G1 F{:.0}\n", last_f.unwrap_or(2400.0));
    let extrusion_restore = if cold_dry_run {
        String::new()
    } else if relative_extrusion {
        "M83\nG92 E0\n".to_string()
    } else {
        format!("M82\nG92 E{last_e:.5}\n")
    };

    let out_file = File::create(out_path).map_err(|e| format!("Cannot create {}: {e}", out_path.display()))?;
    let mut w = BufWriter::new(out_file);

    let preamble = format!(
        "; Generated by marlin-resume (resume_z={resume_z:.2}, start_line={}, mode={})\n\
         G90\n\
         G91\n\
         G1 Z10 F600\n\
         G90\n\
         G1 X{:.2} Y{:.2} F3000\n\
         {heat_block}\
         {prime_block}\
         G1 Z{:.3} F1200\n\
         {return_travel}\
         G1 Z{:.3} F600\n\
         {unretract_cmd}\
         {extrusion_restore}\
         {restore_feedrate}",
        cut_idx + 1,
        if relative_extrusion { "M83" } else { "M82" },
        opts.prime_x,
        opts.prime_y,
        resume_z + 3.0,
        resume_z,
    );

    let preamble_lines = preamble.lines().count();
    w.write_all(preamble.as_bytes()).map_err(|e| e.to_string())?;

    let mut commands_written = 0usize;
    for line in &all_lines[cut_idx..] {
        writeln!(w, "{line}").map_err(|e| e.to_string())?;
        if !strip_comment(line).is_empty() {
            commands_written += 1;
        }
    }
    w.flush().map_err(|e| e.to_string())?;

    Ok(ResumeResult {
        output_path: out_path.display().to_string(),
        resume_z,
        start_line: cut_idx + 1,
        preamble_lines,
        commands_written,
        nozzle_temp: nozzle,
        bed_temp: bed,
        fan_speed: active_fan,
        relative_extrusion,
        bed_prime_used: safe_bed_prime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_inspect_and_resume_m83_with_return_xy_z_f() {
        let dir = std::env::temp_dir();
        let src = dir.join("marlin_resume_test_m83.gcode");
        let out = dir.join("marlin_resume_test_m83_out.gcode");
        let mut f = File::create(&src).unwrap();
        writeln!(
            f,
            "G90\nM83\nM140 S75\nM104 S230\nM106 S76\nG1 X2 Y20 Z0.3 E5\nG1 X2 Y150 Z0.3 E10\n;LAYER_CHANGE\n;Z:0.2\nG1 F3600\nG2 X50 Y50 I5 J0 E0.5\n;LAYER_CHANGE\n;Z:6.4\nG1 E-0.7\n;WIPE_START\nG1 X51 Y51\n;WIPE_END\nG1 X60 Y60 E0.2"
        )
        .unwrap();

        let summary = inspect_gcode(&src, Some(0.2)).unwrap();
        assert!(summary.relative_extrusion);
        assert_eq!(summary.layer_count, 2);
        assert_eq!(summary.probe_point, Some((50.0, 50.0)));

        let res = prepare_resume(
            &src,
            &out,
            &ResumeOptions {
                target_z: Some(6.4),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.resume_z, 6.4);
        assert!(res.bed_prime_used);

        let content = std::fs::read_to_string(&out).unwrap();
        // Must travel at Z+3 to (51, 51), drop to Z6.400, unretract, and restore F3600
        assert!(content.contains("G1 Z9.400 F1200"));
        assert!(content.contains("G0 X51.000 Y51.000 F3000"));
        assert!(content.contains("G1 Z6.400 F600"));
        assert!(content.contains("G1 F3600"));

        let _ = std::fs::remove_file(src);
        let _ = std::fs::remove_file(out);
    }

    #[test]
    fn test_cura_m82_zhop_endgcode_and_tall_part() {
        let dir = std::env::temp_dir();
        let src = dir.join("marlin_resume_test_m82.gcode");
        let out = dir.join("marlin_resume_test_m82_out.gcode");
        let mut f = File::create(&src).unwrap();
        // Cura-style: M82, Z-hop to 0.8 (no E), tall Z=22.0, G2 arc, and end-gcode Z180
        writeln!(
            f,
            "G90\nM82\nM140 S60\nM104 S205\nG0 Z0.2\nG1 X50 Y50 E10.0 F1800\nG0 Z0.8\nG0 X55 Y55\nG0 Z0.4\nG3 X60 Y60 I2 J0 E1230.0\nG0 Z22.0\nG1 X65 Y65 E1240.5\nG1 X70 Y70 E1241.2\nM104 S0\nG91\nG1 Z10\nG90\nG1 Z180"
        )
        .unwrap();

        let summary = inspect_gcode(&src, Some(22.0)).unwrap();
        assert!(!summary.relative_extrusion);
        // Z-hop (0.8) and end-gcode (Z180) must be ignored -> 3 layers (0.2, 0.4, 22.0) and max_z = 22.0
        assert_eq!(summary.layer_count, 3);
        assert_eq!(summary.max_z, 22.0);

        let res = prepare_resume(
            &src,
            &out,
            &ResumeOptions {
                target_z: Some(22.0),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!res.relative_extrusion);
        assert!(!res.bed_prime_used);

        let content = std::fs::read_to_string(&out).unwrap();
        assert!(content.contains("M82\nG92 E1230.00000"));
        assert!(content.contains("G0 X60.000 Y60.000 F3000"));
        assert!(content.contains("G1 Z22.000 F600"));
        assert!(!content.contains("Z0.3"));

        let _ = std::fs::remove_file(src);
        let _ = std::fs::remove_file(out);
    }
}
