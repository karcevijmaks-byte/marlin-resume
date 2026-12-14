use crate::gcode::strip_comment;
use serde::{Deserialize, Serialize};
use serialport::{SerialPort, SerialPortType};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
                    u.product.or(u.manufacturer).or_else(|| Some(format!("{:04x}:{:04x}", u.vid, u.pid))),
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
    if std::path::Path::new("/dev/ttyUSB0").exists() {
        return Ok("/dev/ttyUSB0".to_string());
    }
    Err("No USB serial printer found. Connect the printer or pass --port <PORT>.".to_string())
}

pub fn open_serial(port_name: &str, baud: u32) -> Result<Box<dyn SerialPort>, String> {
    let mut port = serialport::new(port_name, baud)
        .timeout(Duration::from_millis(200))
        .open()
        .map_err(|e| format!("Failed to open {port_name} at {baud} baud: {e}"))?;

    // Avoid toggling DTR if supported so we don't reset an active controller unnecessarily
    let _ = port.write_data_terminal_ready(false);
    std::thread::sleep(Duration::from_millis(1200));

    // Drain any startup/banner lines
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
    let line = format!("{cmd}\n");
    port.write_all(line.as_bytes())
        .map_err(|e| format!("Serial write failed on '{cmd}': {e}"))?;
    port.flush()
        .map_err(|e| format!("Serial flush failed on '{cmd}': {e}"))?;

    let mut reader = BufReader::new(port);
    let mut lines = Vec::new();
    let deadline = Instant::now() + timeout;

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

pub fn get_status(port_opt: Option<&str>, baud: u32) -> Result<PrinterStatus, String> {
    let port_name = resolve_port(port_opt)?;
    let mut port = open_serial(&port_name, baud)?;

    let m105 = send_command(&mut *port, "M105", Duration::from_secs(5))?;
    let m114 = send_command(&mut *port, "M114", Duration::from_secs(5))?;
    let m115 = send_command(&mut *port, "M115", Duration::from_secs(5))?;

    let raw_temps = m105.into_iter().find(|l| l.contains("T:") || l.contains("B:"));
    let raw_pos = m114.into_iter().find(|l| l.contains("X:") && l.contains("Z:"));
    let firmware = m115.iter().find(|l| l.contains("FIRMWARE_NAME")).cloned();
    let has_z_probe = m115
        .iter()
        .find(|l| l.contains("Z_PROBE:"))
        .map(|l| l.ends_with(":1"));

    Ok(PrinterStatus {
        port: port_name,
        baud,
        raw_temps,
        raw_pos,
        firmware,
        has_z_probe,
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

pub fn stream_print(gcode_path: &Path, port_opt: Option<&str>, baud: u32) -> Result<(), String> {
    let port_name = resolve_port(port_opt)?;
    let file = File::open(gcode_path).map_err(|e| format!("Cannot open {}: {e}", gcode_path.display()))?;
    let reader = BufReader::new(file);

    let mut cmds: Vec<(usize, f64, String)> = Vec::new();
    let mut cur_z = 0.0f64;
    for (idx, line_res) in reader.lines().enumerate() {
        let line_no = idx + 1;
        let raw = line_res.map_err(|e| format!("Read error: {e}"))?;
        let trimmed = raw.trim();
        if let Some(z_str) = trimmed.strip_prefix(";Z:") {
            if let Ok(z) = z_str.trim().parse::<f64>() {
                cur_z = z;
            }
        }
        let cmd = strip_comment(trimmed);
        if !cmd.is_empty() {
            cmds.push((line_no, cur_z, cmd.to_string()));
        }
    }

    if cmds.is_empty() {
        return Err("No G-code commands found in file.".to_string());
    }

    let running = Arc::new(AtomicBool::new(true));
    let r_clone = Arc::clone(&running);
    let _ = ctrlc::set_handler(move || {
        r_clone.store(false, Ordering::SeqCst);
    });

    let mut port = open_serial(&port_name, baud)?;
    let total = cmds.len();
    eprintln!(
        "Streaming {} commands from {} to {} ({} baud)...",
        total,
        gcode_path.display(),
        port_name,
        baud
    );

    let start = Instant::now();
    let mut last_log = Instant::now() - Duration::from_secs(20);

    for (i, (line_no, z, cmd)) in cmds.iter().enumerate() {
        if !running.load(Ordering::SeqCst) {
            eprintln!("\nInterrupted! Cooling down and lifting Z+10mm...");
            for stop_cmd in ["M104 S0", "M140 S0", "M107", "G91", "G1 Z10 F600", "G90"] {
                let _ = send_command(&mut *port, stop_cmd, Duration::from_secs(5));
            }
            return Err("Print aborted by user".to_string());
        }

        let timeout = if cmd.starts_with("M109") || cmd.starts_with("M190") || cmd.starts_with("G28") {
            Duration::from_secs(600)
        } else {
            Duration::from_secs(120)
        };
        send_command(&mut *port, cmd, timeout)?;

        let idx = i + 1;
        let pct = (idx as f64) * 100.0 / (total as f64);
        if last_log.elapsed() >= Duration::from_secs(10)
            || idx == total
            || cmd.starts_with("M109")
            || cmd.starts_with("M190")
        {
            let mins = start.elapsed().as_secs() / 60;
            eprintln!("{pct:5.1}% | Z={z:.2} | line {line_no} | {mins}m | {cmd}");
            save_state(&PrintState {
                file: gcode_path.display().to_string(),
                port: port_name.clone(),
                baud,
                current_line: *line_no,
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

    eprintln!("Print finished successfully!");
    Ok(())
}
