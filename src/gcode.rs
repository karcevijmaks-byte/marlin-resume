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
            prime_y: 5.0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeResult {
    pub output_path: String,
    pub resume_z: f64,
    pub start_line: usize,
    pub commands_written: usize,
    pub nozzle_temp: f64,
    pub bed_temp: f64,
    pub fan_speed: u8,
    pub relative_extrusion: bool,
}

/// Strip `;` comment and trim whitespace.
pub fn strip_comment(line: &str) -> &str {
    match line.find(';') {
        Some(idx) => line[..idx].trim(),
        None => line.trim(),
    }
}

fn parse_param(line: &str, prefix: char) -> Option<f64> {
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
    // OrcaSlicer / PrusaSlicer: `;Z:6.4`
    if let Some(rest) = trimmed.strip_prefix(";Z:") {
        return rest.trim().parse::<f64>().ok();
    }
    None
}

/// Inspect a G-code file: extract bounding box, layer info, temps, and optional probe XY point at `probe_z`.
pub fn inspect_gcode(path: &Path, probe_z: Option<f64>) -> Result<GcodeSummary, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Cannot stat {}: {e}", path.display()))?;
    let file = File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let reader = BufReader::new(file);

    let mut total_lines = 0usize;
    let mut layers: Vec<LayerInfo> = Vec::new();
    let mut cur_z = 0.0f64;
    let mut max_z = 0.0f64;
    let mut relative_extrusion = false;
    let mut nozzle_temp = None;
    let mut bed_temp = None;
    let mut fan_speed = None;

    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut has_xy = false;

    let mut best_probe: Option<(f64, f64)> = None;
    let mut in_body = false;

    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        total_lines = line_no;
        let line = line_res.map_err(|e| format!("Read error at line {line_no}: {e}"))?;
        let trimmed = line.trim();

        if let Some(z) = parse_z_marker(trimmed) {
            in_body = true;
            cur_z = z;
            if z > max_z {
                max_z = z;
            }
            layers.push(LayerInfo { z, line: line_no });
            continue;
        }

        let cmd = strip_comment(trimmed);
        if cmd.is_empty() {
            continue;
        }

        if cmd == "M83" {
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
        } else if (cmd.starts_with("G1 ") || cmd.starts_with("G0 ")) && in_body {
            if let Some(z) = parse_param(cmd, 'Z') {
                cur_z = z;
                if z > max_z {
                    max_z = z;
                }
            }
            let has_e = parse_param(cmd, 'E').is_some_and(|e| e > 0.0);
            if has_e {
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

    let mut active_nozzle = 215.0f64;
    let mut active_bed = 60.0f64;
    let mut active_fan = 0u8;
    let mut relative_extrusion = false;
    let mut cur_z = 0.0f64;
    let mut start_line: Option<usize> = None;
    let mut resume_z = 0.0f64;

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

        if let Some(z) = parse_z_marker(trimmed) {
            cur_z = z;
            if let Some(tz) = opts.target_z {
                if z + 1e-6 >= tz {
                    start_line = Some(line_no);
                    resume_z = z;
                    break;
                }
            }
        }

        let cmd = strip_comment(trimmed);
        if cmd == "M83" {
            relative_extrusion = true;
        } else if cmd == "M82" {
            relative_extrusion = false;
        } else if cmd.starts_with("M104 ") || cmd.starts_with("M109 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                if s > 0.0 {
                    active_nozzle = s;
                }
            }
        } else if cmd.starts_with("M140 ") || cmd.starts_with("M190 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                if s > 0.0 {
                    active_bed = s;
                }
            }
        } else if cmd.starts_with("M106 ") {
            if let Some(s) = parse_param(cmd, 'S') {
                active_fan = s.clamp(0.0, 255.0) as u8;
            }
        } else if cmd == "M107" {
            active_fan = 0;
        } else if (cmd.starts_with("G1 ") || cmd.starts_with("G0 ")) && opts.target_z.is_some() {
            if let Some(z) = parse_param(cmd, 'Z') {
                cur_z = z;
            }
        }
    }

    let mut cut_idx = start_line.ok_or_else(|| {
        format!(
            "Could not find target layer/line in {} (max Z reached: {cur_z:.2})",
            src_path.display()
        )
    })? - 1;

    // Skip any leading wipe/retract sequence right after `;Z:...` so we don't wipe across the cooled part
    let mut probe_idx = cut_idx;
    let limit = (cut_idx + 40).min(all_lines.len());
    while probe_idx < limit {
        let t = all_lines[probe_idx].trim();
        if t.contains(";WIPE_END") {
            cut_idx = probe_idx + 1;
            break;
        }
        if t.starts_with(";TYPE:") {
            break;
        }
        probe_idx += 1;
    }

    let nozzle = opts.nozzle_temp.unwrap_or(active_nozzle);
    let bed = opts.bed_temp.unwrap_or(active_bed);

    let out_file = File::create(out_path).map_err(|e| format!("Cannot create {}: {e}", out_path.display()))?;
    let mut w = BufWriter::new(out_file);

    let preamble = format!(
        "; Generated by marlin-resume (resume_z={resume_z:.2}, start_line={})\n\
         G90\n\
         {}\n\
         G91\n\
         G1 Z10 F600\n\
         G90\n\
         G1 X{:.2} Y{:.2} F3000\n\
         M140 S{:.0}\n\
         M104 S{:.0}\n\
         M190 S{:.0}\n\
         M109 S{:.0}\n\
         M106 S{}\n\
         G92 E0\n\
         G1 Z0.3 F600\n\
         G1 X{:.2} Y{:.2} E3.5 F600\n\
         G1 E-0.8 F2400\n\
         G1 Z{:.2} F1200\n",
        cut_idx + 1,
        if relative_extrusion { "M83" } else { "M82" },
        opts.prime_x,
        opts.prime_y,
        bed,
        nozzle,
        bed,
        nozzle,
        active_fan,
        opts.prime_x,
        opts.prime_y + 50.0,
        resume_z + 3.0,
    );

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
        commands_written,
        nozzle_temp: nozzle,
        bed_temp: bed,
        fan_speed: active_fan,
        relative_extrusion,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_inspect_and_resume() {
        let dir = std::env::temp_dir();
        let src = dir.join("marlin_resume_test.gcode");
        let out = dir.join("marlin_resume_test_out.gcode");
        let mut f = File::create(&src).unwrap();
        writeln!(
            f,
            "G90\nM83\nM140 S75\nM104 S230\nM106 S76\n;LAYER_CHANGE\n;Z:0.2\nG1 X50 Y50 E0.5\n;LAYER_CHANGE\n;Z:6.4\nG1 E-0.7\n;WIPE_START\nG1 X51 Y51\n;WIPE_END\nG1 X60 Y60 Z6.4 E0.2"
        )
        .unwrap();

        let summary = inspect_gcode(&src, Some(0.2)).unwrap();
        assert!(summary.relative_extrusion);
        assert_eq!(summary.layer_count, 2);
        assert_eq!(summary.nozzle_temp, Some(230.0));
        assert_eq!(summary.bed_temp, Some(75.0));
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
        assert_eq!(res.commands_written, 1);

        let _ = std::fs::remove_file(src);
        let _ = std::fs::remove_file(out);
    }
}
