# marlin-resume

> **Status: `v0.1.0-alpha` (Experimental / Pre-release)**  
> Core G-code inspection, resume slicing, and MCP schema are implemented and unit-tested. Live hardware testing of automatic blackout recovery (`--auto-recover`) is currently in progress.

Lightweight Rust CLI, USB G-code streamer, smart power-loss resume tool, and **MCP server** for Marlin 3D printers (Kingroon KP3S Pro, Ender 3, etc.).

Built for both **humans** (one-command USB printing with automatic sleep-inhibit, crash state tracking, and auto-reconnect) and **AI agents** (JSON output + stdio MCP server + ready-to-use `SKILL.md`).

## Why?
Cheap 3D printers often fail to resume reliably after a power outage (especially when printing from SD or when Power Loss Recovery wasn't triggered). `marlin-resume` lets you or an AI agent:
1. Stream G-code directly over USB with live progress, `systemd-inhibit` (Linux), safe `Ctrl+C` cooldown/lift, and continuous state saving (`~/.local/state/marlin-resume/state.json`).
2. **Auto-recover after a blackout** (enabled by default in `print`): if USB disconnects mid-print, `marlin-resume` keeps pinging the port every 3s, immediately restores bed heating from your `.gcode` (PLA/PETG/ABS/TPU — whatever you sliced with) as soon as power returns, safely homes, and resumes from the exact interrupted line.
3. Manually inspect `.gcode` bounding box, active temps, find a solid XY probe point (`inspect --z <approx_z>`), or slice a resumed `.gcode` (`resume --z <mm>`).

## Install / Build
```bash
cargo build --release
cp target/release/marlin-resume ~/.local/bin/   # or ~/bin/
```

## CLI Usage
```bash
# List USB serial ports
marlin-resume ports

# Query printer temps, position, firmware, and saved print state
marlin-resume status

# Keep bed warm right after power returns
marlin-resume heat-bed 75

# Inspect a G-code file (and find a solid XY point near Z=6.2mm)
marlin-resume inspect model.gcode --z 6.2

# Stream a G-code file over USB (with auto-recover on power loss enabled by default)
marlin-resume print model.gcode
# Or disable auto-recover:
marlin-resume print model.gcode --no-auto-recover

# Resume manually from Z=6.4mm (dry-run to inspect generated file first)
marlin-resume resume model.gcode --z 6.4 --dry-run

# Resume from last saved USB print state
marlin-resume resume model.gcode --from-state

# Machine-readable JSON for scripts & agents
marlin-resume --json status
```

## MCP Server (for AI Agents)
Run as a stdio MCP server:
```bash
marlin-resume mcp
```
Tools exposed over MCP:
- `printer_status` — temps (`M105`), position (`M114`), firmware (`M115`), saved state
- `printer_command` — send a single G-code command (`M140 S75`, `G28 X Y`, etc.)
- `sd_list` — list files and byte sizes on the printer SD card (`M20`)
- `gcode_inspect` — bounding box, layers, temps, solid XY probe point
- `gcode_prepare_resume` — generate a safe resumed `.gcode` from `target_z` or `from_line`

## Roadmap
- **`v0.1.0` (Marlin USB & Auto-Recover):** live hardware verification, demo video, stable release.
- **`v0.2.0` (Multi-Firmware USB & SD Card):**
  - Auto-detect firmware via `M115` (Marlin, Prusa Buddy, Repetier, Smoothieware, RepRapFirmware) and adapt firmware-specific commands (`M413`, `M876`, `M108`).
  - Headless SD-card resume using `M23` / `M26` / `M24` (byte-offset resume without screen prompts).
- **`v0.3.0` (Klipper / Moonraker):** optional HTTP backend (`--moonraker`) alongside USB serial.

## License
MIT — Created by Maksym Korchevyi.
