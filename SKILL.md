---
name: marlin-resume
description: Control Marlin 3D printers over USB, stream G-code, inspect G-code geometry, and safely recover/resume prints after power loss using `marlin-resume` CLI or MCP.
---

# marlin-resume

Use `marlin-resume` (`--json` or MCP `marlin-resume mcp`) to print over USB and recover interrupted Marlin 3D prints safely.

## Power-Loss Recovery Workflow
1. **Prevent part detachment immediately:**
   `marlin-resume heat-bed 75` (or match the G-code bed temp).
2. **Check printer & SD card:**
   `marlin-resume --json status` and `marlin-resume --json sd-list` (verify matching file byte size if printed from SD).
3. **Inspect G-code & find safe probe point:**
   `marlin-resume --json inspect model.gcode --z <approx_mm>`
   - Check `bbox` to verify if corner `(0, 0)` is clear of the part.
   - If the part is low and clear of the corner, home `G28 X Y` then `G28 Z` in the empty corner; otherwise lift Z first (`G91` / `G1 Z15`) and avoid `G28 Z` if the X gantry would collide.
4. **Verify exact top layer height:**
   Move nozzle to `probe_point` at `Z = approx + 0.5`, step down until touching, and determine the next unprinted layer `Z`.
5. **Prepare and stream resumed G-code:**
   `marlin-resume resume model.gcode --z <next_layer_z>`
