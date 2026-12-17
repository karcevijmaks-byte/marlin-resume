use crate::firmware::FirmwareProfile;
use crate::gcode::{
    inspect_gcode, is_motion_cmd, parse_param, prepare_resume, strip_comment, ResumeOptions,
};
use serde::{Deserialize, Serialize};
use serialport::{SerialPort, SerialPortType};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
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
    /// Extra Z height (mm) already lifted above `current_z` during a clean `stop` / `Ctrl+C`.
    #[serde(default)]
    pub z_already_lifted_mm: f64,
}

pub fn state_file_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("marlin-resume").join("state.json")
}

pub fn stop_flag_path() -> PathBuf {
    state_file_path().with_file_name("stop.flag")
}

pub fn is_stop_requested(running: Option<&AtomicBool>) -> bool {
    if let Some(r) = running {
        if !r.load(Ordering::SeqCst) {
            return true;
        }
    }
    stop_flag_path().exists()
}

pub fn clear_stop_flag() {
    let _ = std::fs::remove_file(stop_flag_path());
}

/// Attempt safe cooldown and Z+10mm lift. Returns actual Z lift confirmed by the printer (`10.0` or `0.0`).
/// Sends `M108` first to break out of blocking `M109`/`M190` waits on firmwares with `EMERGENCY_PARSER=1`.
pub fn safe_emergency_cooldown_and_lift(port: &mut Transport) -> f64 {
    let _ = send_command_inner(port, "M108", Duration::from_secs(2), false, None);
    for cmd in ["M104 S0", "M140 S0", "M107"] {
        let _ = send_command_inner(port, cmd, Duration::from_secs(5), false, None);
    }
    let mut lifted = 0.0;
    if send_command_inner(port, "G91", Duration::from_secs(5), false, None).is_ok() {
        if send_command_inner(port, "G1 Z10 F600", Duration::from_secs(10), false, None).is_ok() {
            lifted = 10.0;
        }
        let _ = send_command_inner(port, "G90", Duration::from_secs(5), false, None);
    }
    let _ = send_command_inner(port, "M84", Duration::from_secs(5), false, None);
    lifted
}

/// Request an active `marlin-resume print` to stop cleanly via `stop.flag`,
/// or if no active USB stream is running, connect directly to the printer and stop/cooldown it.
pub fn stop_print(port_opt: Option<&str>, baud: u32, direct: bool) -> Result<String, String> {
    let state = load_state();
    let has_active_stream = !direct && state.as_ref().is_some_and(|s| !s.finished);

    if has_active_stream {
        let flag = stop_flag_path();
        if let Some(parent) = flag.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&flag, "stop\n")
            .map_err(|e| format!("Failed to write stop signal {}: {e}", flag.display()))?;

        // Wait up to 4 seconds for the active print process to observe the flag and clean up
        for _ in 0..40 {
            if !flag.exists() {
                return Ok(
                    "Active USB print stopped cleanly (heaters off, Z lifted +10mm).".to_string(),
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Active process wasn't running (stale state.json); remove flag and fall back to direct stop
        clear_stop_flag();
    }

    let port_name = resolve_port(port_opt)?;
    let (_, mut port) = open_and_probe(&port_name, baud, Duration::from_secs(6), None)?;
    // Abort SD print if any (M524 on Marlin), then cooldown & lift Z
    let _ = send_command_inner(&mut port, "M524", Duration::from_secs(3), false, None);
    let lifted = safe_emergency_cooldown_and_lift(&mut port);

    if let Some(mut st) = state {
        st.finished = true;
        st.z_already_lifted_mm += lifted;
        save_state(&st);
    }
    Ok(format!(
        "Direct stop sent to {port_name}: heaters off, fan off, Z lifted +{lifted:.0}mm, motors off."
    ))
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

fn looks_like_modem(desc: &Option<String>) -> bool {
    let Some(d) = desc else {
        return false;
    };
    let l = d.to_lowercase();
    l.contains("modem") || l.contains("wwan") || l.contains("ericsson") || l.contains("n5321")
}

/// Resolve USB serial port: prefers `/dev/ttyUSB*` (CH340/CP210x/FTDI), then non-modem
/// `/dev/ttyACM*` (SKR Mini E3 / STM32 / Arduino), then any other USB serial port.
pub fn resolve_port(explicit: Option<&str>) -> Result<String, String> {
    if let Some(p) = explicit {
        return Ok(p.to_string());
    }
    let ports = list_ports();
    if let Some(p) = ports.iter().find(|p| p.name.contains("ttyUSB")) {
        return Ok(p.name.clone());
    }
    if let Some(p) = ports
        .iter()
        .find(|p| p.name.contains("ttyACM") && !looks_like_modem(&p.description))
    {
        return Ok(p.name.clone());
    }
    if let Some(p) = ports
        .iter()
        .find(|p| p.kind == "USB" && !looks_like_modem(&p.description))
    {
        return Ok(p.name.clone());
    }
    if Path::new("/dev/ttyUSB0").exists() {
        return Ok("/dev/ttyUSB0".to_string());
    }
    if Path::new("/dev/ttyACM0").exists() {
        return Ok("/dev/ttyACM0".to_string());
    }
    Err("No USB serial printer found. Connect the printer or pass --port <PORT>.".to_string())
}

/// Unified transport supporting both USB serial ports and TCP-to-serial bridges (`tcp://host:port`,
/// e.g. Android Termux + USB-Serial TCP bridge without root, ESP-link, or `ser2net`).
pub enum Transport {
    Serial(Box<dyn SerialPort>),
    Tcp(TcpStream),
}

impl Transport {
    pub fn is_tcp(&self) -> bool {
        matches!(self, Transport::Tcp(_))
    }

    /// Flush/discard kernel serial TX/RX buffers before closing so Linux `ch341` driver
    /// never blocks indefinitely in `tty_wait_until_sent` during close() after power loss.
    pub fn clear_buffers(&mut self) {
        if let Transport::Serial(s) = self {
            let _ = s.clear(serialport::ClearBuffer::All);
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Transport::Serial(s) => s.read(buf),
            Transport::Tcp(t) => t.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Transport::Serial(s) => s.write(buf),
            Transport::Tcp(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            // Do NOT call SerialPort::flush() (tcdrain) on Linux: when CH340/USB-serial loses
            // power on the MCU side, tcdrain() blocks indefinitely in kernel `tty_wait_until_sent`.
            // Raw serial write() already writes directly to the kernel fd without userspace buffering.
            Transport::Serial(_) => Ok(()),
            Transport::Tcp(t) => t.flush(),
        }
    }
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

pub fn open_tcp(addr_str: &str) -> Result<TcpStream, String> {
    let host_port = addr_str
        .strip_prefix("tcp://")
        .ok_or_else(|| format!("Invalid TCP port spec: {addr_str}"))?;
    let sock_addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("Cannot resolve {host_port}: {e}"))?
        .next()
        .ok_or_else(|| format!("No socket address resolved for {host_port}"))?;
    let stream = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(4))
        .map_err(|e| format!("Failed to connect to {addr_str}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Probe an ALREADY-OPEN transport with `M105` up to `max_wait`, without closing/reopening
/// the connection. Prevents infinite DTR-reset boot loops on older Ender 3 / Arduino boards.
pub fn probe_port_ready(
    port: &mut Transport,
    max_wait: Duration,
    running: Option<&AtomicBool>,
) -> bool {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if let Some(r) = running {
            if !r.load(Ordering::SeqCst) {
                return false;
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_timeout = remaining.min(Duration::from_millis(2000));
        if send_command_inner(port, "M105", attempt_timeout, false, running).is_ok() {
            // Drain any stale queued `ok` responses from earlier M105 probes sent while MCU was booting
            std::thread::sleep(Duration::from_millis(120));
            port.clear_buffers();
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// Open a serial port OR a `tcp://host:port` bridge and verify Marlin responds;
/// for serial ports at default 115200, automatically retries 250000 baud (mriscoc / SKR).
pub fn open_and_probe(
    port_name: &str,
    preferred_baud: u32,
    boot_wait: Duration,
    running: Option<&AtomicBool>,
) -> Result<(u32, Transport), String> {
    if port_name.starts_with("tcp://") {
        let mut tr = Transport::Tcp(open_tcp(port_name)?);
        if probe_port_ready(&mut tr, boot_wait, running) {
            return Ok((preferred_baud, tr));
        }
        return Err(format!("Printer over {port_name} did not respond to M105"));
    }

    let candidates: Vec<u32> = if preferred_baud == 115200 {
        vec![115200, 250000]
    } else {
        vec![preferred_baud]
    };

    let mut last_err = String::new();
    for baud in candidates {
        match open_serial(port_name, baud) {
            Ok(ser) => {
                let mut tr = Transport::Serial(ser);
                if probe_port_ready(&mut tr, boot_wait, running) {
                    if baud != preferred_baud {
                        eprintln!("Auto-switched baud rate to {baud} on {port_name}.");
                    }
                    return Ok((baud, tr));
                }
                last_err = format!("Printer on {port_name} did not respond to M105 at {baud} baud");
            }
            Err(e) => {
                last_err = e;
            }
        }
    }
    Err(last_err)
}

pub fn send_command(
    port: &mut Transport,
    cmd: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    send_command_inner(port, cmd, timeout, true, None)
}

fn send_command_inner(
    port: &mut Transport,
    cmd: &str,
    timeout: Duration,
    auto_confirm: bool,
    cancel: Option<&AtomicBool>,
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
    let mut last_stop_check = Instant::now();
    let mut consecutive_zero_reads = 0u32;

    loop {
        if cancel.is_some() && last_stop_check.elapsed() >= Duration::from_millis(80) {
            if is_stop_requested(cancel) {
                return Err("STOP_REQUESTED".to_string());
            }
            last_stop_check = Instant::now();
        }
        if Instant::now() > deadline {
            return Err(format!("Timeout waiting for 'ok' on '{cmd}'"));
        }
        let mut resp = String::new();
        match reader.read_line(&mut resp) {
            Ok(0) => {
                if reader.get_ref().is_tcp() {
                    return Err(format!(
                        "TCP bridge closed connection while waiting for 'ok' on '{cmd}'"
                    ));
                }
                consecutive_zero_reads += 1;
                if consecutive_zero_reads >= 20 {
                    return Err(format!(
                        "USB serial device disconnected (EOF) while waiting for 'ok' on '{cmd}'"
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(_) => {
                consecutive_zero_reads = 0;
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
            Err(ref e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(format!("Serial read error on '{cmd}': {e}")),
        }
    }
}

pub fn detect_firmware(port: &mut Transport) -> FirmwareProfile {
    match send_command_inner(port, "M115", Duration::from_secs(5), false, None) {
        Ok(lines) => FirmwareProfile::from_m115(&lines),
        Err(_) => FirmwareProfile::default(),
    }
}

pub fn get_status_on_port(
    port: &mut Transport,
    port_name: &str,
    active_baud: u32,
) -> Result<PrinterStatus, String> {
    let m105 = send_command(port, "M105", Duration::from_secs(5))?;
    let m114 = send_command(port, "M114", Duration::from_secs(5))?;
    let m115 = send_command_inner(port, "M115", Duration::from_secs(5), false, None)?;

    let raw_temps = m105.into_iter().find(|l| l.contains("T:") || l.contains("B:"));
    let raw_pos = m114.into_iter().find(|l| l.contains("X:") && l.contains("Z:"));
    let profile = FirmwareProfile::from_m115(&m115);

    Ok(PrinterStatus {
        port: port_name.to_string(),
        baud: active_baud,
        raw_temps,
        raw_pos,
        firmware: profile.raw_name.clone(),
        has_z_probe: Some(profile.has_z_probe),
        profile,
    })
}

pub fn get_status(port_opt: Option<&str>, baud: u32) -> Result<PrinterStatus, String> {
    let port_name = resolve_port(port_opt)?;
    let (active_baud, mut port) =
        open_and_probe(&port_name, baud, Duration::from_secs(6), None)?;
    get_status_on_port(&mut port, &port_name, active_baud)
}

pub fn list_sd_on_port(port: &mut Transport) -> Result<Vec<String>, String> {
    let resp = send_command(port, "M20", Duration::from_secs(10))?;
    Ok(resp
        .into_iter()
        .filter(|l| l != "Begin file list" && l != "End file list" && l != "ok")
        .collect())
}

pub fn list_sd_files(port_opt: Option<&str>, baud: u32) -> Result<Vec<String>, String> {
    let port_name = resolve_port(port_opt)?;
    let (_, mut port) = open_and_probe(&port_name, baud, Duration::from_secs(6), None)?;
    list_sd_on_port(&mut port)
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

/// Wait for the printer to come back online after a power loss.
/// Once a port opens, keeps it open for up to 10s so DTR-reset boards (older Ender 3 / Arduino)
/// can finish booting Marlin without being stuck in a reboot loop.
fn wait_for_reconnect(
    port_opt: Option<&str>,
    known_baud: u32,
    running: &AtomicBool,
) -> Result<(String, u32, Transport), String> {
    eprintln!("Waiting for printer to come back online (DTR-safe reconnect @ {known_baud} baud)...");
    while !is_stop_requested(Some(running)) {
        if let Ok(port_name) = resolve_port(port_opt) {
            let attempt = if port_name.starts_with("tcp://") {
                open_tcp(&port_name).map(Transport::Tcp)
            } else {
                open_serial(&port_name, known_baud).map(Transport::Serial)
            };
            if let Ok(mut tr) = attempt {
                // Keep port open up to 6s per attempt so slow DTR-reset boards finish booting
                if probe_port_ready(&mut tr, Duration::from_secs(6), Some(running)) {
                    eprintln!("Printer is back online on {port_name} ({known_baud} baud)!");
                    return Ok((port_name, known_baud, tr));
                }
                tr.clear_buffers();
            }
        }
        for _ in 0..20 {
            if is_stop_requested(Some(running)) {
                clear_stop_flag();
                return Err("Stopped while waiting for power recovery".to_string());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    clear_stop_flag();
    Err("Stopped while waiting for power recovery".to_string())
}

pub fn send_recovery_homing(
    ser: &mut Transport,
    profile: &FirmwareProfile,
    original_gcode: &Path,
    last_z: f64,
) -> Result<(), String> {
    send_recovery_homing_with_offset(ser, profile, original_gcode, last_z, 0.0)
}

pub fn send_recovery_homing_with_offset(
    ser: &mut Transport,
    profile: &FirmwareProfile,
    original_gcode: &Path,
    last_z: f64,
    already_lifted_z: f64,
) -> Result<(), String> {
    let ack = profile.supports_marlin_prompt_ack;
    // Always lift Z first (if not already lifted) so nozzle clears the printed part
    let extra_lift = if already_lifted_z >= 10.0 { 0.0 } else { 10.0 };
    if extra_lift > 0.0 {
        send_command_inner(ser, "G91", Duration::from_secs(10), ack, None)?;
        send_command_inner(ser, &format!("G1 Z{extra_lift:.2} F600"), Duration::from_secs(30), ack, None)?;
        send_command_inner(ser, "G90", Duration::from_secs(10), ack, None)?;
    } else {
        send_command_inner(ser, "G90", Duration::from_secs(10), ack, None)?;
    }
    send_command_inner(ser, "G28 X Y", Duration::from_secs(60), ack, None)?;

    let summary = inspect_gcode(original_gcode, None).ok();
    let corner_clear = summary
        .as_ref()
        .and_then(|s| s.bbox.as_ref())
        .is_some_and(|b| b.min_x > 25.0 || b.min_y > 25.0);

    let (allow_z_home, reason) = profile.can_safe_home_z(corner_clear, last_z, 10.0);
    if allow_z_home {
        eprintln!("{reason}");
        send_command_inner(ser, "G28 Z", Duration::from_secs(60), ack, None)?;
    } else {
        let current_physical_z = last_z + already_lifted_z + extra_lift;
        eprintln!("{reason}; syncing Z={current_physical_z:.2}mm via G92.");
        send_command_inner(
            ser,
            &format!("G92 Z{current_physical_z:.2}"),
            Duration::from_secs(10),
            ack,
            None,
        )?;
    }

    // Stock Marlin (especially Creality / Ender 3) disables saved bed mesh after any G28.
    // Re-enable stored mesh bed leveling without re-probing!
    if profile.has_autolevel && profile.supports_marlin_plr {
        eprintln!("Re-enabling saved bed leveling mesh (M420 S1) after G28.");
        let _ = send_command_inner(ser, "M420 S1", Duration::from_secs(10), ack, None);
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
    stream_print_internal(
        gcode_path,
        gcode_path,
        0,
        1,
        0.0,
        None,
        port_opt,
        baud,
        auto_recover,
        ignore_runout,
    )
}

/// Start a resumed print cleanly (used by `marlin-resume resume` / `usbresume`):
/// performs safe recovery homing (accounting for any prior Z+10 lift from `stop`),
/// then streams the resumed G-code while mapping line numbers back to `original_path`.
#[allow(clippy::too_many_arguments)]
pub fn stream_resumed_print(
    original_path: &Path,
    resumed_path: &Path,
    preamble_lines: usize,
    start_line: usize,
    resume_z: f64,
    already_lifted_z: f64,
    port_opt: Option<&str>,
    baud: u32,
    auto_recover: bool,
    ignore_runout: bool,
) -> Result<(), String> {
    stream_print_internal(
        original_path,
        resumed_path,
        preamble_lines,
        start_line,
        resume_z,
        Some(already_lifted_z),
        port_opt,
        baud,
        auto_recover,
        ignore_runout,
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_print_internal(
    original_gcode: &Path,
    initial_stream_path: &Path,
    initial_preamble_lines: usize,
    initial_orig_start_line: usize,
    initial_z: f64,
    resume_homing_already_lifted: Option<f64>,
    port_opt: Option<&str>,
    baud: u32,
    auto_recover: bool,
    ignore_runout: bool,
) -> Result<(), String> {
    // Always keep reference to the original source G-code so multiple blackouts never nest `_autorecover`
    let original_path = original_gcode.to_path_buf();
    let mut active_path = initial_stream_path.to_path_buf();
    let mut port_name = resolve_port(port_opt)?;
    let mut cmds = load_commands(
        &active_path,
        initial_preamble_lines,
        initial_orig_start_line,
        initial_z,
    )?;
    if cmds.is_empty() {
        return Err("No G-code commands found in file.".to_string());
    }

    let running = Arc::new(AtomicBool::new(true));
    let r_clone = Arc::clone(&running);
    let _ = ctrlc::set_handler(move || {
        r_clone.store(false, Ordering::SeqCst);
    });
    clear_stop_flag();

    let (mut active_baud, mut port) =
        open_and_probe(&port_name, baud, Duration::from_secs(10), Some(&running))?;
    let mut profile = detect_firmware(&mut port);
    eprintln!(
        "Detected firmware: {} (z_probe={}, autolevel={}, runout={}, emergency_parser={})",
        profile.kind,
        profile.has_z_probe,
        profile.has_autolevel,
        profile.has_runout_sensor,
        profile.has_emergency_parser
    );
    if profile.has_runout_sensor && !profile.has_emergency_parser && !ignore_runout {
        eprintln!(
            "Tip: Runout sensor detected with EMERGENCY_PARSER=0. Pass -f/--force for unattended printing."
        );
    }
    if profile.supports_marlin_plr {
        let _ = send_command_inner(&mut port, "M413 S0", Duration::from_secs(5), false, None);
    }
    if ignore_runout && profile.supports_marlin_runout_toggle {
        let _ = send_command_inner(&mut port, "M412 S0", Duration::from_secs(5), false, None);
    }
    if let Some(already_lifted) = resume_homing_already_lifted {
        send_recovery_homing_with_offset(
            &mut port,
            &profile,
            &original_path,
            initial_z,
            already_lifted,
        )?;
    }

    loop {
        let total = cmds.len();
        eprintln!(
            "Streaming {} commands from {} to {} ({} baud, auto_recover={})...",
            total,
            active_path.display(),
            port_name,
            active_baud,
            auto_recover
        );

        let start = Instant::now();
        let mut last_log = Instant::now() - Duration::from_secs(20);
        let mut last_ok_idx = 0usize;
        let mut lost_connection = false;

        // Mark print as active immediately before the first command (e.g. long M190/M109 preheat)
        // so `marlin-resume stop` signals `stop.flag` instead of trying to open the busy serial port.
        let (first_line, first_z, _) = &cmds[0];
        save_state(&PrintState {
            file: original_path.display().to_string(),
            port: port_name.clone(),
            baud: active_baud,
            current_line: *first_line,
            total_commands: total,
            current_z: *first_z,
            percent: 0.0,
            finished: false,
            updated_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            z_already_lifted_mm: 0.0,
        });

        for (i, (orig_line, z, cmd)) in cmds.iter().enumerate() {
            if is_stop_requested(Some(&running)) {
                let rewind_idx = last_ok_idx.saturating_sub(MARLIN_BUFFER_REWIND);
                let (rec_line, rec_z, _) = &cmds[rewind_idx];
                eprintln!("\nStop requested! Cooling down heaters and lifting Z+10mm...");
                let lifted = safe_emergency_cooldown_and_lift(&mut port);
                clear_stop_flag();
                save_state(&PrintState {
                    file: original_path.display().to_string(),
                    port: port_name.clone(),
                    baud: active_baud,
                    current_line: *rec_line,
                    total_commands: total,
                    current_z: *rec_z,
                    percent: (rewind_idx as f64) * 100.0 / (total as f64),
                    finished: true,
                    updated_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    z_already_lifted_mm: lifted,
                });
                return Err("Print stopped by user".to_string());
            }

            let timeout =
                if cmd.starts_with("M109") || cmd.starts_with("M190") || cmd.starts_with("G28") {
                    Duration::from_secs(600)
                } else {
                    Duration::from_secs(120)
                };

            if let Err(err) = send_command_inner(
                &mut port,
                cmd,
                timeout,
                profile.supports_marlin_prompt_ack,
                Some(&running),
            ) {
                if err == "STOP_REQUESTED" || is_stop_requested(Some(&running)) {
                    let rewind_idx = last_ok_idx.saturating_sub(MARLIN_BUFFER_REWIND);
                    let (rec_line, rec_z, _) = &cmds[rewind_idx];
                    eprintln!("\nStop requested! Cooling down heaters and lifting Z+10mm...");
                    let lifted = safe_emergency_cooldown_and_lift(&mut port);
                    clear_stop_flag();
                    save_state(&PrintState {
                        file: original_path.display().to_string(),
                        port: port_name.clone(),
                        baud: active_baud,
                        current_line: *rec_line,
                        total_commands: total,
                        current_z: *rec_z,
                        percent: (rewind_idx as f64) * 100.0 / (total as f64),
                        finished: true,
                        updated_unix: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0),
                        z_already_lifted_mm: lifted,
                    });
                    return Err("Print stopped by user".to_string());
                }
                if !auto_recover {
                    return Err(err);
                }
                let rewind_idx = last_ok_idx.saturating_sub(MARLIN_BUFFER_REWIND);
                let (rec_line, rec_z, _) = &cmds[rewind_idx];
                eprintln!(
                    "\nConnection/power lost at line {orig_line} (rewinding {MARLIN_BUFFER_REWIND} cmds -> line {rec_line}, Z={rec_z:.2}mm): {err}"
                );
                save_state(&PrintState {
                    file: original_path.display().to_string(),
                    port: port_name.clone(),
                    baud: active_baud,
                    current_line: *rec_line,
                    total_commands: total,
                    current_z: *rec_z,
                    percent: (rewind_idx as f64) * 100.0 / (total as f64),
                    finished: false,
                    updated_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    z_already_lifted_mm: 0.0,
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
                    baud: active_baud,
                    current_line: *orig_line,
                    total_commands: total,
                    current_z: *z,
                    percent: pct,
                    finished: idx == total,
                    updated_unix: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                    z_already_lifted_mm: 0.0,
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

        port.clear_buffers();
        drop(port);
        let (new_port_name, new_baud, mut new_port) =
            wait_for_reconnect(port_opt, active_baud, &running)?;
        port_name = new_port_name;
        active_baud = new_baud;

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

        profile = detect_firmware(&mut new_port);
        if profile.supports_marlin_plr {
            let _ = send_command_inner(&mut new_port, "M413 S0", Duration::from_secs(5), false, None);
        }
        if ignore_runout && profile.supports_marlin_runout_toggle {
            let _ = send_command_inner(&mut new_port, "M412 S0", Duration::from_secs(5), false, None);
        }
        if res.bed_temp > 0.0 {
            let bed_cmd = format!("M140 S{:.0}", res.bed_temp);
            let _ = send_command_inner(&mut new_port, &bed_cmd, Duration::from_secs(5), false, None);
        }
        eprintln!(
            "Auto-recovering [{}] from original line {} (Z={:.2}mm, nozzle={:.0}°C, bed={:.0}°C)...",
            profile.kind, res.start_line, res.resume_z, res.nozzle_temp, res.bed_temp
        );

        send_recovery_homing(&mut new_port, &profile, &original_path, rec_z)?;

        active_path = resume_out;
        cmds = load_commands(&active_path, res.preamble_lines, res.start_line, res.resume_z)?;
        port = new_port;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::io::Write;
    use std::os::unix::io::FromRawFd;
    use std::sync::Mutex;

    /// Create a Linux PTY pair `(master_file, slave_path)` so tests can run real serialport I/O
    /// against virtual emulated 3D printers (Ender 3 V2 BLTouch, KP3S Pro, Repetier, etc.).
    fn create_pty() -> (File, String) {
        unsafe {
            let mfd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(mfd >= 0, "posix_openpt failed");
            assert_eq!(libc::grantpt(mfd), 0);
            assert_eq!(libc::unlockpt(mfd), 0);
            let name_ptr = libc::ptsname(mfd);
            assert!(!name_ptr.is_null());
            let slave_path = CStr::from_ptr(name_ptr).to_string_lossy().into_owned();

            // Put master into raw mode so echoed commands don't confuse Marlin response parsing
            let mut tio: libc::termios = std::mem::zeroed();
            libc::tcgetattr(mfd, &mut tio);
            libc::cfmakeraw(&mut tio);
            libc::tcsetattr(mfd, libc::TCSANOW, &tio);

            (File::from_raw_fd(mfd), slave_path)
        }
    }

    fn spawn_virtual_printer(
        master: File,
        m115_response: Vec<String>,
        boot_delay: Duration,
    ) -> (Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let log_clone = Arc::clone(&log);

        let handle = std::thread::spawn(move || {
            if !boot_delay.is_zero() {
                std::thread::sleep(boot_delay);
            }
            let mut writer = master.try_clone().unwrap();
            let mut reader = BufReader::new(master);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                let cmd = line.trim().to_string();
                line.clear();
                if cmd.is_empty() {
                    continue;
                }
                log_clone.lock().unwrap().push(cmd.clone());
                if cmd == "M115" {
                    for resp in &m115_response {
                        let _ = writeln!(writer, "{resp}");
                    }
                    let _ = writeln!(writer, "ok");
                } else if cmd == "M105" {
                    let _ = writeln!(writer, "ok T:210.0 /210.0 B:60.0 /60.0");
                } else {
                    let _ = writeln!(writer, "ok");
                }
                let _ = writer.flush();
            }
        });
        (log, handle)
    }

    #[test]
    fn test_virtual_ender3_v2_bltouch_slow_boot_and_m420() {
        let (master, slave_path) = create_pty();
        let m115 = vec![
            "FIRMWARE_NAME:Marlin 2.1.2.1 (mriscoc) MACHINE_TYPE:Ender-3 V2".to_string(),
            "Cap:AUTOLEVEL:1".to_string(),
            "Cap:Z_PROBE:1".to_string(),
            "Cap:EMERGENCY_PARSER:1".to_string(),
        ];
        // Simulate 2.5s cold-boot delay (DTR reset)
        let (cmd_log, handle) = spawn_virtual_printer(master, m115, Duration::from_millis(2500));

        let gcode = std::env::temp_dir().join("pty_test_ender3.gcode");
        std::fs::write(&gcode, "G90\nM83\n;LAYER_CHANGE\n;Z:0.2\nG1 X80 Y80 E1.0\n").unwrap();

        let mut tr = Transport::Serial(
            serialport::new(&slave_path, 115200)
                .timeout(Duration::from_millis(200))
                .open()
                .unwrap(),
        );
        assert!(probe_port_ready(&mut tr, Duration::from_secs(6), None));

        let profile = detect_firmware(&mut tr);
        assert!(profile.has_z_probe);
        assert!(profile.has_autolevel);

        send_recovery_homing(&mut tr, &profile, &gcode, 5.0).unwrap();
        drop(tr);
        let _ = handle.join();
        let _ = std::fs::remove_file(gcode);

        let sent = cmd_log.lock().unwrap();
        assert!(sent.contains(&"G28 X Y".to_string()));
        assert!(!sent.contains(&"G28 Z".to_string()), "BLTouch must NEVER run G28 Z!");
        assert!(sent.contains(&"G92 Z15.00".to_string()));
        assert!(sent.contains(&"M420 S1".to_string()), "Must re-enable bed mesh after G28!");
    }

    #[test]
    fn test_virtual_kp3s_pro_safe_z_homing_no_m420() {
        let (master, slave_path) = create_pty();
        let m115 = vec![
            "FIRMWARE_NAME:Marlin bugfix-2.1.x MACHINE_TYPE:KP3S Pro".to_string(),
            "Cap:AUTOLEVEL:0".to_string(),
            "Cap:Z_PROBE:0".to_string(),
            "Cap:RUNOUT:1".to_string(),
        ];
        let (cmd_log, handle) = spawn_virtual_printer(master, m115, Duration::ZERO);

        let gcode = std::env::temp_dir().join("pty_test_kp3s.gcode");
        std::fs::write(&gcode, "G90\nM83\n;LAYER_CHANGE\n;Z:0.2\nG1 X80 Y80 E1.0\n").unwrap();

        let mut tr = Transport::Serial(
            serialport::new(&slave_path, 115200)
                .timeout(Duration::from_millis(200))
                .open()
                .unwrap(),
        );
        let profile = detect_firmware(&mut tr);
        send_recovery_homing(&mut tr, &profile, &gcode, 6.2).unwrap();
        drop(tr);
        let _ = handle.join();
        let _ = std::fs::remove_file(gcode);

        let sent = cmd_log.lock().unwrap();
        assert!(sent.contains(&"G28 X Y".to_string()));
        assert!(sent.contains(&"G28 Z".to_string()));
        assert!(!sent.contains(&"M420 S1".to_string()));
    }

    #[test]
    fn test_virtual_unknown_firmware_fail_closed() {
        let (master, slave_path) = create_pty();
        let m115 = vec!["FIRMWARE_NAME:Repetier_1.0.4".to_string()];
        let (cmd_log, handle) = spawn_virtual_printer(master, m115, Duration::ZERO);

        let gcode = std::env::temp_dir().join("pty_test_repetier.gcode");
        std::fs::write(&gcode, "G90\nM83\n;LAYER_CHANGE\n;Z:0.2\nG1 X80 Y80 E1.0\n").unwrap();

        let mut tr = Transport::Serial(
            serialport::new(&slave_path, 115200)
                .timeout(Duration::from_millis(200))
                .open()
                .unwrap(),
        );
        let profile = detect_firmware(&mut tr);
        send_recovery_homing(&mut tr, &profile, &gcode, 4.0).unwrap();
        drop(tr);
        let _ = handle.join();
        let _ = std::fs::remove_file(gcode);

        let sent = cmd_log.lock().unwrap();
        assert!(sent.contains(&"G28 X Y".to_string()));
        assert!(!sent.contains(&"G28 Z".to_string()), "Unknown/Repetier must fail-closed!");
        assert!(sent.contains(&"G92 Z14.00".to_string()));
        assert!(!sent.contains(&"M420 S1".to_string()));
    }
}

#[cfg(test)]
mod tcp_tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn test_tcp_bridge_transport() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                let cmd = line.trim().to_string();
                line.clear();
                match cmd.as_str() {
                    "M105" => {
                        let _ = writeln!(writer, "ok T:230.0 /230.0 B:75.0 /75.0");
                    }
                    "M114" => {
                        let _ = writeln!(writer, "X:10.00 Y:20.00 Z:5.00 E:0.00");
                        let _ = writeln!(writer, "ok");
                    }
                    "M115" => {
                        let _ = writeln!(writer, "FIRMWARE_NAME:Marlin 2.1.x MACHINE_TYPE:KP3S Pro");
                        let _ = writeln!(writer, "Cap:Z_PROBE:0");
                        let _ = writeln!(writer, "ok");
                    }
                    _ => {
                        let _ = writeln!(writer, "ok");
                    }
                }
                let _ = writer.flush();
            }
        });

        let tcp_url = format!("tcp://{addr}");
        let (_, mut tr) = open_and_probe(&tcp_url, 115200, Duration::from_secs(4), None).unwrap();
        let status = get_status_on_port(&mut tr, &tcp_url, 115200).unwrap();
        assert_eq!(status.port, tcp_url);
        assert!(status.profile.explicit_no_z_probe);
        assert!(status.raw_temps.unwrap().contains("T:230.0"));

        drop(tr);
        let _ = server.join();
    }

    #[test]
    fn test_tcp_eof_detects_disconnect_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            // Read one command then drop socket immediately (simulates blackout killing USB bridge)
            let _ = reader.read_line(&mut line);
        });

        let tcp_url = format!("tcp://{addr}");
        let mut tr = Transport::Tcp(open_tcp(&tcp_url).unwrap());
        let t0 = Instant::now();
        let res = send_command(&mut tr, "G1 X10 Y10", Duration::from_secs(60));
        assert!(res.is_err());
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "TCP EOF must fail immediately, not wait for 60s timeout!"
        );
        let _ = server.join();
    }

    #[test]
    fn test_instant_cancel_during_long_command() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            // Hold connection open without replying `ok` (simulating a long M109/M190 heating wait)
            let _ = reader.read_line(&mut line);
            std::thread::sleep(Duration::from_secs(2));
        });

        let tcp_url = format!("tcp://{addr}");
        let mut tr = Transport::Tcp(open_tcp(&tcp_url).unwrap());
        let running = Arc::new(AtomicBool::new(true));
        let r_flag = Arc::clone(&running);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            r_flag.store(false, Ordering::SeqCst);
        });

        let t0 = Instant::now();
        let res = send_command_inner(&mut tr, "M109 S235", Duration::from_secs(60), false, Some(&running));
        assert_eq!(res.unwrap_err(), "STOP_REQUESTED");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "Cancel must interrupt long M109 wait immediately!"
        );
        let _ = server.join();
    }
}
