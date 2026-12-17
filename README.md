# marlin-resume

> **Release `v0.1.0` — Hardware-verified on Kingroon KP3S Pro (Marlin 2.1.x, OrcaSlicer, PETG)**

Lightweight Rust CLI, USB G-code streamer, automatic power-loss recovery tool, and **MCP server** for Marlin 3D printers.

Built for both **humans** (one-command USB printing with automatic sleep-inhibit, crash state tracking, and unattended blackout recovery) and **AI agents** (JSON output + stdio MCP server + ready-to-use `SKILL.md`).

## Live Hardware Demo
Watch real power-loss recovery on a Kingroon KP3S Pro (PETG 230°C / 75°C):  
**[Watch Demo Video on TikTok (@techno_mandarin)](https://www.tiktok.com/@techno_mandarin/video/7719605299287559430)**

## Supported Hardware & Honest Limitations
- **Tested & Verified:** **Kingroon KP3S Pro** (Marlin bugfix-2.1.x, OrcaSlicer, PETG).
- **Firmware Support:** Currently built and tested **only for Marlin** over USB serial. Other USB G-code firmwares (Prusa Buddy, Repetier, Smoothieware, RepRapFirmware) are **untested — use at your own risk** (always check with `--dry-run` first; the author takes no responsibility for untested firmwares).
- **Not Supported:** Proprietary / closed-ecosystem printers without open USB-serial G-code (such as **Bambu Lab**, FlashForge, etc.) will **not** work.
- **Part Geometry Notes:**
  - Works great on simple and medium-sized parts.
  - Very small, fragile/thin parts or models with steep overhangs/curves can be tricky or brittle at the resume seam.
  - **Physics limit:** if power stays out long enough for your PEI bed to fully cool down and the part detaches, software cannot re-stick it.
  - For tall parts (`Z > 25 mm`), parts occupying the home corner, or printers with a **Z-probe / BLTouch / CR-Touch / PINDA** (auto-detected via `M115`), `G28 Z` is automatically skipped to prevent crashing the probe/gantry into the printed part (Z is synced via `G92`).

## Key Features
- **Unattended Blackout Recovery (default in `print`):** if USB disconnects mid-print, `marlin-resume` pings the serial port every 3s, immediately restores bed heat from your `.gcode` (PLA/PETG/ABS/TPU — reads exact `M140`/`M104`/`M106`), rewinds 18 commands to compensate for Marlin's planner buffer, safely homes, and resumes from the exact interrupted spot.
- **Clean Corner Purge & Seam Precision:** two-pass purge line + dry wipe move in the corner (`Z=0.3` only when safe; air-prime for tall/corner parts), then travels at `Z+3` directly over `(last_x, last_y)`, drops to exact `resume_z`, and restores feedrate (`last_f`).
- **Full Slicer Compatibility:** native support for OrcaSlicer / PrusaSlicer / SuperSlicer / Bambu Studio (`;Z:`, `;WIPE_END`, `G2`/`G3` arcs, `M83`) + fallback support for Cura / Simplify3D (`M82` absolute extrusion via `G92 E<last_e>`, Z-hop & `G91` end-gcode filtering).
- **Multi-Blackout Safe:** always tracks line numbers against the original `.gcode` file (no nested `_autorecover` files).
- **Firmware Auto-Detection, Ender 3 & BLTouch Safety (`v0.2.0-alpha.2`):**
  - Parses `M115` (Marlin, Prusa Buddy, Repetier, RepRapFirmware, Smoothieware) with **fail-closed `G28 Z`** (only runs `G28 Z` when firmware explicitly reports `Marlin` + `Cap:Z_PROBE:0`; all Z-probe/BLTouch/CR-Touch/unknown firmwares sync safely via `G92 Z`).
  - Automatically restores saved bed mesh (**`M420 S1`**) after `G28 X Y` on auto-leveling printers (Ender 3 V2 / S1 / Neo).
  - Corner purge starts at **`Y=20..70 mm`** to avoid hitting glass-bed binder clips on Ender 3 / V2.
  - **DTR-safe reconnect** (holds serial port open up to 10s so older Ender 3 / Arduino boards don't get stuck in a reboot loop), plus **`/dev/ttyACM*`** (SKR Mini E3) and automatic **`115200` → `250000` baud** fallback (mriscoc Professional Firmware).
  - Includes a built-in **Linux PTY virtual printer emulator** in `cargo test` to simulate Ender 3 V2 BLTouch slow-boot, KP3S Pro, and unknown firmwares without hardware.
- **SSH / Headless Friendly:** prevents Linux sleep via `systemd-inhibit`, auto-confirms Marlin screen prompts (`M876 S0` / `M108`), disables SD PLR prompts (`M413 S0`), and supports `-f` / `--force` (`M412 S0`) for printers whose filament runout sensor blocks unattended restarts.
- **Built-in MCP Server:** expose printer control & G-code inspection directly to AI agents.

## Install / Build

### Prebuilt Binaries (No Rust Required)
Download the latest release archive for **Windows (`.exe`)**, **Linux (`x86_64`)**, **Raspberry Pi (`linux-aarch64`)**, or **macOS (`aarch64`)** from **[GitHub Releases](https://github.com/karcevijmaks-byte/marlin-resume/releases)**.

### Build from Source
```bash
git clone https://github.com/karcevijmaks-byte/marlin-resume.git
cd marlin-resume
cargo build --release
cp target/release/marlin-resume ~/.local/bin/   # or ~/bin/
```

## CLI Usage
```bash
# List USB serial ports
marlin-resume ports

# Query printer temps, position, firmware, and saved print state
marlin-resume status

# Keep bed warm immediately after power returns
marlin-resume heat-bed 75

# Inspect a G-code file (and find a solid XY probe point near Z=6.2mm)
marlin-resume inspect model.gcode --z 6.2

# Stream a G-code file over USB (auto-recover enabled by default)
marlin-resume print model.gcode

# Safely stop an active print from another terminal / SSH (heaters off, Z+10mm, motors off)
marlin-resume stop

# Unattended print ignoring filament runout sensor (M412 S0)
marlin-resume print model.gcode -f

# Disable automatic power-loss recovery
marlin-resume print model.gcode --no-auto-recover

# Resume manually from Z=6.4mm (--dry-run generates the file without printing)
marlin-resume resume model.gcode --z 6.4 --dry-run

# Resume from last saved USB print state (~/.local/state/marlin-resume/state.json)
marlin-resume resume model.gcode --from-state

# Machine-readable JSON output for scripts & AI agents
marlin-resume --json status

# Print or control over TCP-to-serial bridge (Android Termux without root, ESP-link, ser2net)
marlin-resume status --port tcp://127.0.0.1:7777
marlin-resume print model.gcode --port tcp://127.0.0.1:7777
```

## Android (Termux, No Root Required)
You can run `marlin-resume` directly on an old Android phone (acting as both print host and built-in battery UPS during blackouts):
1. Connect the printer via a USB-OTG cable (or an OTG Y-splitter with charging).
2. Start any free **USB-Serial to TCP bridge** app on Android (which uses Android's USB Host API without root) listening on e.g. `127.0.0.1:7777` at `115200` baud.
3. In **Termux**, install and add to PATH:
   ```bash
   pkg install rust git
   cargo install --git https://github.com/karcevijmaks-byte/marlin-resume
   cp ~/.cargo/bin/marlin-resume $PREFIX/bin/
   marlin-resume print model.gcode --port tcp://127.0.0.1:7777 -f
   ```

## MCP Server (for AI Agents)
Run as a stdio MCP server:
```bash
marlin-resume mcp
```
Tools exposed over MCP:
- `printer_status` — temps (`M105`), position (`M114`), firmware (`M115`), saved state
- `printer_command` — send a single G-code command (`M140 S75`, `G28 X Y`, etc.)
- `printer_stop` — safely stop an active print (heaters off, fan off, lift Z+10mm, motors off)
- `sd_list` — list files and byte sizes on the printer SD card (`M20`)
- `gcode_inspect` — bounding box, layers, temps, solid XY probe point
- `gcode_prepare_resume` — generate a safe resumed `.gcode` from `target_z` or `from_line`

## Tested Printers
Tested `marlin-resume` on your printer? **[Submit a compatibility report](https://github.com/karcevijmaks-byte/marlin-resume/issues/new?template=printer-compatibility-report.yml)** to get your model added!

| Printer | Board / Firmware | Slicer | Extrusion (M82/M83) | Status |
| :--- | :--- | :--- | :--- | :--- |
| Kingroon KP3S Pro | MKS Robin Nano / Marlin bugfix-2.1.x | OrcaSlicer | M83 (Relative) | Verified (Live Blackout Test, PETG) |

## Roadmap
- **`v0.1.0` (Released):** Marlin USB streaming, unattended blackout recovery, MCP server, live hardware verification.
- **`v0.2.0` (Multi-Firmware USB & SD Card):**
  - Auto-detect firmware via `M115` (Marlin, Prusa Buddy, Repetier, Smoothieware, RepRapFirmware) and adapt firmware-specific commands (`M413`, `M876`, `M108`).
  - Headless SD-card resume using `M23` / `M26` / `M24` (byte-offset resume without screen prompts).
- **`v0.3.0` (Klipper / Moonraker):** optional HTTP backend (`--moonraker`) alongside USB serial.

## License
MIT — Created by Maksym Korchevyi.
