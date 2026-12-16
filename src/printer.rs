use crate::firmware::FirmwareProfile;
use crate::gcode::{
    inspect_gcode, is_motion_cmd, parse_param, prepare_resume, strip_comment, ResumeOptions,
};
use serde::{Deserialize, Serialize};
use serialport::{SerialPort, SerialPortType};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Marlin planner buffer typically holds ~16 lookahead moves acknowledged with `ok`
/// before physical execution finishes. Rewind slightly on power loss to avoid missing wall segments.
const MARLIN_BUFFER_REWIND: usize = 18;

#[derive(Debug, Clone, Serialize)]
pub struct PortInfo {
    pub name: String,
    pub kind: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrinterStatus {
    pub port: String,
    pub baud: u32,
    pub raw_temps: Option<String>,
    pub raw_pos: Option<String>,
    pub firmware: Option<String>,
    pub has_z_probe: Option<bool>,
    pub profile: FirmwareProfile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintState {
    pub file: String,
    pub port: String,
    pub baud: u32,
    pub current_line: usize,
    pub total_commands: usize,
    pub current_z: f64,
    pub percent: f64,
    pub finished: bool,
    pub updated_unix: u64,
}

pub fn state_file_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("marlin-resume").join("state.json")
}

pub fn load_state() -> Option<PrintState> {
    let path = state_file_path();
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

pub fn save_state(state: &PrintState) {
    let path = state_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(state) {
        let _ = std::fs::write(path, json);
    }
}

pub fn list_ports() -> Vec<PortInfo> {
    let Ok(ports) = serialport::available_ports() else {
        return Vec::new();
    };
    ports
        .into_iter()
        .map(|p| {
            let (kind, description) = match p.port_type {
                SerialPortType::UsbPort(u) => (
                    "USB".to_string(),
                    u.product
                        .or(u.manufacturer)
                        .or_else(|| Some(format!("{:04x}:{:04x}", u.vid, u.pid))),
                ),
                SerialPortType::PciPort => ("PCI".to_string(), None),
                SerialPortType::BluetoothPort => ("Bluetooth".to_string(), None),
                SerialPortType::Unknown => ("Unknown".to_string(), None),
            };
            PortInfo {
                name: p.port_name,
                kind,
                description,
            }
        })
        .collect()
}

pub fn resolve_port(explicit: Option<&str>) -> Result<String, String> {
    if let Some(p) = explicit {
        return Ok(p.to_string());
    }
    let ports = list_ports();
    if let Some(p) = ports.iter().find(|p| p.name.contains("ttyUSB")) {
        return Ok(p.name.clone());
    }
    if let Some(p) = ports.iter().find(|p| p.kind == "USB") {
        return Ok(p.name.clone());
    }
    if Path::new("/dev/ttyUSB0").exists() {
        return Ok("/dev/ttyUSB0".to_string());
    }
    Err("No USB serial printer found. Connect the printer or pass --port <PORT>.".to_string())
}

pub fn open_serial(port_name: &str, baud: u32) -> Result<Box<dyn SerialPort>, String> {
    let mut port = serialport::new(port_name, baud)
        .timeout(Duration::from_millis(200))
        .open()
        .map_err(|e| format!("Failed to open {port_name} at {baud} baud: {e}"))?;

    let _ = port.write_data_terminal_ready(false);
    std::thread::sleep(Duration::from_millis(1200));

    let mut buf = [0u8; 512];
    while let Ok(n) = port.read(&mut buf) {
        if n == 0 {
            break;
        }
    }
    Ok(port)
}

pub fn send_command(
    port: &mut dyn SerialPort,
    cmd: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    send_command_inner(port, cmd, timeout, true)
}

fn send_command_inner(
    port: &mut dyn SerialPort,
    cmd: &str,
    timeout: Duration,
    auto_confirm: bool,
) -> Result<Vec<String>, String> {
    let line = format!("{cmd}\n");
    port.write_all(line.as_bytes())
        .map_err(|e| format!("Serial write failed on '{cmd}': {e}"))?;
    port.flush()
        .map_err(|e| format!("Serial flush failed on '{cmd}': {e}"))?;

    let mut reader = BufReader::new(port);
    let mut lines = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut last_auto_confirm = Instant::now() - Duration::from_secs(10);

    loop {
        if Instant::now() > deadline {
            return Err(format!("Timeout waiting for 'ok' on '{cmd}'"));
        }
        let mut resp = String::new();
        match reader.read_line(&mut resp) {
            Ok(0) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(_) => {
                let t = resp.trim().to_string();
                if t.is_empty() {
                    continue;
                }
                if t.starts_with("Error:") || t.to_lowercase().contains("printer halted") {
                    return Err(format!("Printer error on '{cmd}': {t}"));
                }
                if auto_confirm
                    && (t.contains("paused for user") || t.starts_with("//action:prompt_show"))
                    && last_auto_confirm.elapsed() >= Duration::from_millis(1500)
                {
                    eprintln!("Auto-confirming Marlin screen prompt ({t}) -> M876 S0 / M108");
                    let _ = reader.get_mut().write_all(b"M876 S0\nM108\n");
                    let _ = reader.get_mut().flush();
                    last_auto_confirm = Instant::now();
                }
                let is_ok = t == "ok" || t.starts_with("ok ");
                lines.push(t);
                if is_ok {
                    return Ok(lines);
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::TimedOut => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(format!("Serial read error on '{cmd}': {e}")),
        }
    }
}

pub fn detect_firmware(port: &mut dyn SerialPort) -> FirmwareProfile {
    match send_command_inner(port, "M115", Duration::from_secs(5), false) {
        Ok(lines) => FirmwareProfile::from_m115(&lines),
        Err(_) => FirmwareProfile::default(),
    }
}

pub fn get_status(port_opt: Option<&str>, baud: u32) -> Result<PrinterStatus, String> {
    let port_name = resolve_port(port_opt)?;
    let mut port = open_serial(&port_name, baud)?;

    let m105 = send_command(&mut *port, "M105", Duration::from_secs(5))?;
    let m114 = send_command(&mut *port, "M114", Duration::from_secs(5))?;
    let m115 = send_command_inner(&mut *port, "M115", Duration::from_secs(5), false)?;

    let raw_temps = m105.into_iter().find(|l| l.contains("T:") || l.contains("B:"));
    let raw_pos = m114.into_iter().find(|l| l.contains("X:") && l.contains("Z:"));
    let profile = FirmwareProfile::from_m115(&m115);

    Ok(PrinterStatus {
        port: port_name,
        baud,
        raw_temps,
        raw_pos,
        firmware: profile.raw_name.clone(),
        has_z_probe: Some(profile.has_z_probe),
        profile,
    })
}

pub fn list_sd_files(port_opt: Option<&str>, baud: u32) -> Result<Vec<String>, String> {
    let port_name = resolve_port(port_opt)?;
    let mut port = open_serial(&port_name, baud)?;
    let resp = send_command(&mut *port, "M20", Duration::from_secs(10))?;
    Ok(resp
        .into_iter()
        .filter(|l| l != "Begin file list" && l != "End file list" && l != "ok")
        .collect())
}

/// Load executable G-code commands with `(orig_file_line, printing_z, cmd)`.
/// Tracks Z-hop safely (only commits Z when extruding) and respects G90/G91.
/// When loading a resumed file, maps lines back to the original G-code line numbers.
fn load_commands(
    gcode_path: &Path,
    preamble_lines: usize,
    orig_start_line: usize,
    initial_z: f64,
) -> Result<Vec<(usize, f64, String)>, String> {
    let file = File::open(gcode_path).map_err(|e| format!("Cannot open {}: {e}", gcode_path.display()))?;
    let reader = BufReader::new(file);

    let mut cmds = Vec::new();
    let mut cur_z = initial_z;
    let mut pending_z = initial_z;
    let mut relative_pos = false;

    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        let orig_line = if preamble_lines == 0 {
            line_no
        } else if line_no <= preamble_lines {
            orig_start_line
        } else {
            orig_start_line + (line_no - preamble_lines - 1)
        };

        let raw = line_res.map_err(|e| format!("Read error: {e}"))?;
        let trimmed = raw.trim();
        if let Some(z_str) = trimmed.strip_prefix(";Z:") {
            if let Ok(z) = z_str.trim().parse::<f64>() {
                cur_z = z;
                pending_z = z;
            }
        }
        let cmd = strip_comment(trimmed);
        if cmd.is_empty() {
            continue;
        }
        if cmd == "G90" {
            relative_pos = false;
        } else if cmd == "G91" {
            relative_pos = true;
        } else if is_motion_cmd(cmd) && !relative_pos && line_no > preamble_lines {
            if let Some(z) = parse_param(cmd, 'Z') {
                pending_z = z;
            }
            if parse_param(cmd, 'E').is_some_and(|e| e > 0.0) && pending_z > 0.0 {
                cur_z = pending_z;
            }
        }
        cmds.push((orig_line, cur_z, cmd.to_string()));
    }
    Ok(cmds)
}

/// Wait for the printer to come back online after a power loss, pinging every 3 seconds.
fn wait_for_reconnect(
    port_opt: Option<&str>,
    baud: u32,
    running: &AtomicBool,
) -> Result<(String, Box<dyn SerialPort>), String> {
    eprintln!("Waiting for printer to come back online (pinging USB every 3s)...");
    while running.load(Ordering::SeqCst) {
        if let Ok(port_name) = resolve_port(port_opt) {
            if let Ok(mut ser) = open_serial(&port_name, baud) {
                if send_command(&mut *ser, "M105", Duration::from_secs(3)).is_ok() {
                    eprintln!("Printer is back online on {port_name}!");
                    return Ok((port_name, ser));
                }
            }
        }
        for _ in 0..30 {
            if !running.load(Ordering::SeqCst) {
                return Err("Aborted while waiting for power recovery".to_string());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err("Aborted while waiting for power recovery".to_string())
}

fn send_recovery_homing(
    ser: &mut dyn SerialPort,
    profile: &FirmwareProfile,
    original_gcode: &Path,
    last_z: f64,
) -> Result<(), String> {
    // Always lift Z first so nozzle clears the printed part
    send_command_inner(ser, "G91", Duration::from_secs(10), profile.supports_marlin_prompt_ack)?;
    send_command_inner(ser, "G1 Z10 F600", Duration::from_secs(30), profile.supports_marlin_prompt_ack)?;
    send_command_inner(ser, "G90", Duration::from_secs(10), profile.supports_marlin_prompt_ack)?;
    send_command_inner(ser, "G28 X Y", Duration::from_secs(60), profile.supports_marlin_prompt_ack)?;

    let summary = inspect_gcode(original_gcode, None).ok();
    let corner_clear = summary
        .as_ref()
        .and_then(|s| s.bbox.as_ref())
        .is_some_and(|b| b.min_x > 25.0 || b.min_y > 25.0);

    let (allow_z_home, reason) = profile.can_safe_home_z(corner_clear, last_z, 25.0);
    if allow_z_home {
        eprintln!("{reason}");
        send_command_inner(ser, "G28 Z", Duration::from_secs(60), profile.supports_marlin_prompt_ack)?;
    } else {
        let lifted_z = last_z + 10.0;
        eprintln!("{reason}; syncing Z={lifted_z:.2}mm via G92.");
        send_command_inner(
            ser,
            &format!("G92 Z{lifted_z:.2}"),
            Duration::from_secs(10),
            profile.supports_marlin_prompt_ack,
        )?;
    }
    Ok(())
}

pub fn stream_print(
    gcode_path: &Path,
    port_opt: Option<&str>,
    baud: u32,
    auto_recover: bool,
    ignore_runout: bool,
) -> Result<(), String> {
    // Always keep reference to the original source G-code so multiple blackouts never nest `_autorecover`
    let original_path = gcode_path.to_path_buf();
    let mut active_path = original_path.clone();
    let mut port_name = resolve_port(port_opt)?;
    let mut cmds = load_commands(&active_path, 0, 1, 0.0)?;
    if cmds.is_empty() {
        return Err("No G-code commands found in file.".to_string());
    }

    let running = Arc::new(AtomicBool::new(true));
    let r_clone = Arc::clone(&running);
    let _ = ctrlc::set_handler(move || {
        r_clone.store(false, Ordering::SeqCst);
    });

    let mut port = open_serial(&port_name, baud)?;
    let mut profile = detect_firmware(&mut *port);
    eprintln!(
        "Detected firmware: {} (z_probe={}, runout={}, emergency_parser={})",
        profile.kind, profile.has_z_probe, profile.has_runout_sensor, profile.has_emergency_parser
    );
    if profile.has_runout_sensor && !profile.has_emergency_parser && !ignore_runout {
        eprintln!(
            "Tip: Runout sensor detected with EMERGENCY_PARSER=0. Pass -f/--force for unattended printing."
        );
    }
    // Disable Marlin's native SD Power Loss Recovery prompt while streaming over USB
    if profile.supports_marlin_plr {
        let _ = send_command_inner(&mut *port, "M413 S0", Duration::from_secs(5), false);
    }
    if ignore_runout && profile.supports_marlin_runout_toggle {
        let _ = send_command_inner(&mut *port, "M412 S0", Duration::from_secs(5), false);
    }

    loop {
        let total = cmds.len();
        eprintln!(
            "Streaming {} commands from {} to {} ({} baud, auto_recover={})...",
            total,
            active_path.display(),
            port_name,
            baud,
            auto_recover
        );

        let start = Instant::now();
        let mut last_log = Instant::now() - Duration::from_secs(20);
        let mut last_ok_idx = 0usize;
        let mut lost_connection = false;

        for (i, (orig_line, z, cmd)) in cmds.iter().enumerate() {
            if !running.load(Ordering::SeqCst) {
                eprintln!("\nInterrupted! Cooling down and lifting Z+10mm...");
                for stop_cmd in ["M104 S0", "M140 S0", "M107", "G91", "G1 Z10 F600", "G90"] {
                    let _ = send_command(&mut *port, stop_cmd, Duration::from_secs(5));
                }
                return Err("Print aborted by user".to_string());
            }

            let timeout =
                if cmd.starts_with("M109") || cmd.starts_with("M190") || cmd.starts_with("G28") {
                    Duration::from_secs(600)
                } else {
                    Duration::from_secs(120)
                };

            if let Err(err) = send_command_inner(
                &mut *port,
                cmd,
                timeout,
                profile.supports_marlin_prompt_ack,
            ) {
                if !auto_recover {
                    return Err(err);
                }
                // Rewind by MARLIN_BUFFER_REWIND commands to compensate for Marlin's ~16-move planner queue
                let rewind_idx = last_ok_idx.saturating_sub(MARLIN_BUFFER_REWIND);
                let (rec_line, rec_z, _) = &cmds[rewind_idx];
                eprintln!(
                    "\nConnection/power lost at line {orig_line} (rewinding {MARLIN_BUFFER_REWIND} cmds -> line {rec_line}, Z={rec_z:.2}mm): {err}"
                );
                save_state(&PrintState {
                    file: original_path.display().to_string(),
                    port: port_name.clone(),
                    baud,
                    current_line: *rec_line,
                    total_commands: total,
                    current_z: *rec_z,
                    percent: (rewind_idx as f64) * 100.0 / (total as f64),
                    finished: false,
                    updated_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                });
                last_ok_idx = rewind_idx;
                lost_connection = true;
                break;
            }

            last_ok_idx = i;

            let idx = i + 1;
            let pct = (idx as f64) * 100.0 / (total as f64);
            if last_log.elapsed() >= Duration::from_secs(10)
                || idx == total
                || cmd.starts_with("M109")
                || cmd.starts_with("M190")
            {
                let mins = start.elapsed().as_secs() / 60;
                eprintln!("{pct:5.1}% | Z={z:.2} | line {orig_line} | {mins}m | {cmd}");
                save_state(&PrintState {
                    file: original_path.display().to_string(),
                    port: port_name.clone(),
                    baud,
                    current_line: *orig_line,
                    total_commands: total,
                    current_z: *z,
                    percent: pct,
                    finished: idx == total,
                    updated_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                });
                last_log = Instant::now();
            }
        }

        if !lost_connection {
            eprintln!("Print finished successfully!");
            return Ok(());
        }

        let (rec_line, rec_z, _) = &cmds[last_ok_idx];
        let rec_line = *rec_line;
        let rec_z = *rec_z;

        // Wait for printer to come back online, heat bed immediately from original G-code, home safely, and resume
        drop(port);
        let (new_port_name, mut new_port) = wait_for_reconnect(port_opt, baud, &running)?;
        port_name = new_port_name;

        let resume_out = original_path.with_file_name(format!(
            "{}_autorecover.gcode",
            original_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("print")
        ));
        let res = prepare_resume(
            &original_path,
            &resume_out,
            &ResumeOptions {
                target_z: Some(rec_z),
                from_line: Some(rec_line),
                ..Default::default()
            },
        )?;

        // Re-detect firmware after reboot, disable Marlin SD PLR prompt (M413 S0) if supported,
        // optionally ignore filament runout (M412 S0), and restore bed heat before homing
        profile = detect_firmware(&mut *new_port);
        if profile.supports_marlin_plr {
            let _ = send_command_inner(&mut *new_port, "M413 S0", Duration::from_secs(5), false);
        }
        if ignore_runout && profile.supports_marlin_runout_toggle {
            let _ = send_command_inner(&mut *new_port, "M412 S0", Duration::from_secs(5), false);
        }
        let bed_cmd = format!("M140 S{:.0}", res.bed_temp);
        let _ = send_command_inner(&mut *new_port, &bed_cmd, Duration::from_secs(5), false);
        eprintln!(
            "Auto-recovering [{}] from original line {} (Z={:.2}mm, nozzle={:.0}°C, bed={:.0}°C)...",
            profile.kind, res.start_line, res.resume_z, res.nozzle_temp, res.bed_temp
        );

        send_recovery_homing(&mut *new_port, &profile, &original_path, rec_z)?;

        active_path = resume_out;
        cmds = load_commands(&active_path, res.preamble_lines, res.start_line, res.resume_z)?;
        port = new_port;
    }
}
