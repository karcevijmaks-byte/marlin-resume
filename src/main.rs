mod firmware;
mod gcode;
mod mcp;
mod printer;

use clap::{Parser, Subcommand};
use gcode::{inspect_gcode, prepare_resume, ResumeOptions};
use printer::{
    get_status, list_ports, list_sd_files, load_state, open_and_probe, resolve_port, send_command,
    stop_print, stream_print, stream_resumed_print,
};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "marlin-resume",
    version,
    about = "USB 3D-printer streamer, smart power-loss resume CLI, and MCP server for Marlin printers"
)]
struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List available serial ports
    Ports,
    /// Query printer temperatures, position, firmware, and saved print state
    Status {
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
    },
    /// Inspect a G-code file (bounding box, layers, temps, probe point)
    Inspect {
        file: PathBuf,
        #[arg(long)]
        z: Option<f64>,
    },
    /// Stream a G-code file over USB to the printer (prevents sleep on Linux)
    Print {
        file: PathBuf,
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
        /// Disable automatic power-loss wait & resume if USB disconnects
        #[arg(long)]
        no_auto_recover: bool,
        /// Disable Marlin filament runout sensor (M412 S0) to prevent unattended "Continue" prompts
        #[arg(short = 'f', long = "force", visible_alias = "ignore-runout")]
        ignore_runout: bool,
    },
    /// Generate a resumed G-code from a given Z height or saved state (and optionally start printing)
    Resume {
        /// Path to original .gcode (optional when using --from-state)
        file: Option<PathBuf>,
        #[arg(long)]
        z: Option<f64>,
        #[arg(long)]
        from_line: Option<usize>,
        #[arg(long)]
        from_state: bool,
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Only generate the resumed G-code without starting USB print
        #[arg(long)]
        dry_run: bool,
        /// Disable automatic power-loss wait & resume if USB disconnects
        #[arg(long)]
        no_auto_recover: bool,
        /// Disable Marlin filament runout sensor (M412 S0) to prevent unattended "Continue" prompts
        #[arg(short = 'f', long = "force", visible_alias = "ignore-runout")]
        ignore_runout: bool,
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
    },
    /// Immediately heat the bed (useful right after power returns so the part stays stuck)
    HeatBed {
        temp: u16,
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
    },
    /// Safely stop an active print (signals running `print` or connects directly: heaters off, Z+10mm, motors off)
    Stop {
        /// Skip signaling an active `marlin-resume print` and connect directly to the printer
        #[arg(long)]
        direct: bool,
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
    },
    /// Send a single G-code command to the printer
    Cmd {
        gcode: String,
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
    },
    /// List files on the printer's SD card (M20)
    SdList {
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, default_value_t = 115200)]
        baud: u32,
    },
    /// Run stdio MCP server for AI agents
    Mcp,
}

struct TermuxWakeLock {
    active: bool,
}

impl TermuxWakeLock {
    fn acquire_if_termux() -> Self {
        let is_termux = cfg!(target_os = "android") || std::env::var_os("TERMUX_VERSION").is_some();
        if !is_termux {
            return Self { active: false };
        }
        let ok = std::process::Command::new("termux-wake-lock")
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            eprintln!("Acquired Android wake lock (termux-wake-lock) so screen-off won't pause printing.");
        }
        Self { active: ok }
    }
}

impl Drop for TermuxWakeLock {
    fn drop(&mut self) {
        if self.active {
            let _ = std::process::Command::new("termux-wake-unlock").status();
        }
    }
}

#[cfg(target_os = "linux")]
fn reexec_with_inhibit_if_needed() {
    if std::env::var_os("MARLIN_RESUME_INHIBITED").is_some() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let status = std::process::Command::new("systemd-inhibit")
            .arg("--what=idle:sleep")
            .arg("--who=marlin-resume")
            .arg("--why=3D printing via USB")
            .arg(exe)
            .args(args)
            .env("MARLIN_RESUME_INHIBITED", "1")
            .status();
        if let Ok(s) = status {
            std::process::exit(s.code().unwrap_or(0));
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn reexec_with_inhibit_if_needed() {}

fn main() {
    let cli = Cli::parse();
    let res = run(cli);
    if let Err(e) = res {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Commands::Ports => {
            let ports = list_ports();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&ports).unwrap());
            } else if ports.is_empty() {
                println!("No serial ports found.");
            } else {
                for p in ports {
                    println!(
                        "{} [{}] {}",
                        p.name,
                        p.kind,
                        p.description.unwrap_or_default()
                    );
                }
            }
        }
        Commands::Status { port, baud } => {
            let status = get_status(port.as_deref(), baud)?;
            let saved = load_state();
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "status": status,
                        "saved_state": saved,
                    }))
                    .unwrap()
                );
            } else {
                println!("Port: {}", status.port);
                println!("Firmware Type: {}", status.profile.kind);
                if let Some(fw) = status.firmware {
                    println!("Firmware: {fw}");
                }
                if let Some(t) = status.raw_temps {
                    println!("Temps: {t}");
                }
                if let Some(p) = status.raw_pos {
                    println!("Position: {p}");
                }
                println!(
                    "Z Probe: {} | Runout Sensor: {} | Emergency Parser: {}",
                    if status.profile.has_z_probe {
                        "yes (G28 Z blocked on recovery)"
                    } else {
                        "no (mechanical endstop)"
                    },
                    if status.profile.has_runout_sensor { "yes" } else { "no" },
                    if status.profile.has_emergency_parser { "yes" } else { "no" },
                );
                if let Some(st) = saved {
                    println!(
                        "Saved state: {} ({:.1}% | Z={:.2} | line {} | finished={})",
                        st.file, st.percent, st.current_z, st.current_line, st.finished
                    );
                }
            }
        }
        Commands::Inspect { file, z } => {
            let summary = inspect_gcode(&file, z)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!("File: {} ({} bytes)", summary.path, summary.file_size_bytes);
                println!(
                    "Layers: {} | Max Z: {:.2} mm | Extrusion: {}",
                    summary.layer_count,
                    summary.max_z,
                    if summary.relative_extrusion {
                        "relative (M83)"
                    } else {
                        "absolute (M82)"
                    }
                );
                if let Some(b) = summary.bbox {
                    println!(
                        "BBox: X {:.2}..{:.2} | Y {:.2}..{:.2}",
                        b.min_x, b.max_x, b.min_y, b.max_y
                    );
                }
                println!(
                    "Temps: nozzle={:?}°C, bed={:?}°C, fan={:?}",
                    summary.nozzle_temp, summary.bed_temp, summary.fan_speed
                );
                if let Some((px, py)) = summary.probe_point {
                    println!("Suggested probe XY: X={px:.2}, Y={py:.2}");
                }
            }
        }
        Commands::Print {
            file,
            port,
            baud,
            no_auto_recover,
            ignore_runout,
        } => {
            reexec_with_inhibit_if_needed();
            let _wake_lock = TermuxWakeLock::acquire_if_termux();
            stream_print(&file, port.as_deref(), baud, !no_auto_recover, ignore_runout)?;
        }
        Commands::Resume {
            file,
            z,
            from_line,
            from_state,
            out,
            dry_run,
            no_auto_recover,
            ignore_runout,
            port,
            baud,
        } => {
            if !dry_run {
                reexec_with_inhibit_if_needed();
            }
            let saved_state = if from_state {
                Some(load_state().ok_or("No saved state found in state.json")?)
            } else {
                None
            };

            let src_file = match file {
                Some(p) => p,
                None => {
                    let st = saved_state
                        .as_ref()
                        .ok_or("Provide a .gcode file path or pass --from-state")?;
                    PathBuf::from(&st.file)
                }
            };

            let (target_z, line_opt, already_lifted_z) = if let Some(st) = &saved_state {
                (
                    Some(z.unwrap_or(st.current_z)),
                    Some(from_line.unwrap_or(st.current_line)),
                    st.z_already_lifted_mm,
                )
            } else {
                (z, from_line, 0.0)
            };

            let out_path = out.unwrap_or_else(|| {
                let stem = src_file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("resumed");
                src_file.with_file_name(format!("{stem}_resume.gcode"))
            });

            let res = prepare_resume(
                &src_file,
                &out_path,
                &ResumeOptions {
                    target_z,
                    from_line: line_opt,
                    ..Default::default()
                },
            )?;

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                println!(
                    "Prepared {} (Z={:.2}, line {}, {} commands, {}°C/{}°C)",
                    res.output_path,
                    res.resume_z,
                    res.start_line,
                    res.commands_written,
                    res.nozzle_temp,
                    res.bed_temp
                );
            }

            if !dry_run {
                let _wake_lock = TermuxWakeLock::acquire_if_termux();
                stream_resumed_print(
                    &src_file,
                    &out_path,
                    res.preamble_lines,
                    res.start_line,
                    res.resume_z,
                    already_lifted_z,
                    port.as_deref(),
                    baud,
                    !no_auto_recover,
                    ignore_runout,
                )?;
            }
        }
        Commands::HeatBed { temp, port, baud } => {
            let port_name = resolve_port(port.as_deref())?;
            let (_, mut ser) = open_and_probe(&port_name, baud, Duration::from_secs(8), None)?;
            let cmd = format!("M140 S{temp}");
            send_command(&mut ser, &cmd, Duration::from_secs(5))?;
            if cli.json {
                println!("{}", serde_json::json!({ "ok": true, "bed_temp": temp }));
            } else {
                println!("Bed heating set to {temp}°C on {port_name}");
            }
        }
        Commands::Stop { direct, port, baud } => {
            let msg = stop_print(port.as_deref(), baud, direct)?;
            if cli.json {
                println!("{}", serde_json::json!({ "ok": true, "message": msg }));
            } else {
                println!("{msg}");
            }
        }
        Commands::Cmd { gcode, port, baud } => {
            let port_name = resolve_port(port.as_deref())?;
            let (_, mut ser) = open_and_probe(&port_name, baud, Duration::from_secs(8), None)?;
            let resp = send_command(&mut ser, &gcode, Duration::from_secs(60))?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "gcode": gcode,
                        "response": resp
                    }))
                    .unwrap()
                );
            } else {
                for l in resp {
                    println!("{l}");
                }
            }
        }
        Commands::SdList { port, baud } => {
            let files = list_sd_files(port.as_deref(), baud)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&files).unwrap());
            } else {
                for f in files {
                    println!("{f}");
                }
            }
        }
        Commands::Mcp => {
            mcp::run_mcp_server()?;
        }
    }
    Ok(())
}
