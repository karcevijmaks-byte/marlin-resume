use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum FirmwareKind {
    Marlin,
    Prusa,
    Repetier,
    RepRapFirmware,
    Smoothieware,
    Unknown,
}

impl std::fmt::Display for FirmwareKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FirmwareKind::Marlin => write!(f, "Marlin"),
            FirmwareKind::Prusa => write!(f, "Prusa"),
            FirmwareKind::Repetier => write!(f, "Repetier"),
            FirmwareKind::RepRapFirmware => write!(f, "RepRapFirmware"),
            FirmwareKind::Smoothieware => write!(f, "Smoothieware"),
            FirmwareKind::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FirmwareProfile {
    pub kind: FirmwareKind,
    pub raw_name: Option<String>,
    pub has_z_probe: bool,
    pub has_autolevel: bool,
    pub has_emergency_parser: bool,
    pub has_runout_sensor: bool,
    pub has_host_prompts: bool,
    pub supports_marlin_plr: bool,
    pub supports_marlin_runout_toggle: bool,
    pub supports_marlin_prompt_ack: bool,
}

impl Default for FirmwareProfile {
    fn default() -> Self {
        Self {
            kind: FirmwareKind::Unknown,
            raw_name: None,
            has_z_probe: false,
            has_autolevel: false,
            has_emergency_parser: false,
            has_runout_sensor: false,
            has_host_prompts: false,
            supports_marlin_plr: false,
            supports_marlin_runout_toggle: false,
            supports_marlin_prompt_ack: false,
        }
    }
}

impl FirmwareProfile {
    /// Parse the response lines from an `M115` command into a structured firmware capability profile.
    pub fn from_m115(lines: &[String]) -> Self {
        let mut profile = Self::default();

        for line in lines {
            let trimmed = line.trim();
            if trimmed.contains("FIRMWARE_NAME:") {
                profile.raw_name = Some(trimmed.to_string());
                let lower = trimmed.to_lowercase();
                profile.kind = if lower.contains("prusa") {
                    FirmwareKind::Prusa
                } else if lower.contains("marlin") {
                    FirmwareKind::Marlin
                } else if lower.contains("repetier") {
                    FirmwareKind::Repetier
                } else if lower.contains("reprapfirmware") || lower.contains("duet") {
                    FirmwareKind::RepRapFirmware
                } else if lower.contains("smoothie") {
                    FirmwareKind::Smoothieware
                } else {
                    FirmwareKind::Unknown
                };
            }

            if let Some(cap) = trimmed.strip_prefix("Cap:") {
                match cap {
                    "Z_PROBE:1" => profile.has_z_probe = true,
                    "AUTOLEVEL:1" => profile.has_autolevel = true,
                    "EMERGENCY_PARSER:1" => profile.has_emergency_parser = true,
                    "RUNOUT:1" => profile.has_runout_sensor = true,
                    "PROMPT_SUPPORT:1" | "HOST_ACTION_COMMANDS:1" => {
                        profile.has_host_prompts = true;
                    }
                    _ => {}
                }
            }
        }

        // Prusa printers (MK3/MK4/Mini/XL) always home Z using a PINDA/Loadcell probe over the bed
        if profile.kind == FirmwareKind::Prusa {
            profile.has_z_probe = true;
            profile.has_autolevel = true;
        }

        // Only Marlin reliably supports M413 (SD PLR), M412 (runout toggle), and M876/M108 host prompts
        if profile.kind == FirmwareKind::Marlin {
            profile.supports_marlin_plr = true;
            profile.supports_marlin_runout_toggle = true;
            profile.supports_marlin_prompt_ack = true;
        }

        profile
    }

    /// Decide whether `G28 Z` is safe to execute during blackout recovery.
    /// Returns `(allowed, human_readable_reason)`.
    pub fn can_safe_home_z(&self, corner_clear: bool, last_z: f64, max_safe_z: f64) -> (bool, String) {
        if self.has_z_probe || self.has_autolevel {
            return (
                false,
                format!(
                    "Z-probe / auto-leveling detected ({}) — skipping G28 Z to avoid probing into the printed part",
                    self.kind
                ),
            );
        }
        if !corner_clear {
            return (
                false,
                "Home corner (0,0) is occupied by the part — skipping G28 Z".to_string(),
            );
        }
        if last_z > max_safe_z {
            return (
                false,
                format!(
                    "Part height Z={last_z:.2}mm exceeds safe gantry clearance ({max_safe_z:.1}mm) — skipping G28 Z"
                ),
            );
        }
        (
            true,
            format!(
                "Mechanical Z endstop ({}), empty home corner, Z={last_z:.2}mm <= {max_safe_z:.1}mm — safe to run G28 Z",
                self.kind
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_marlin_kp3s_pro_mechanical_endstop() {
        let lines = vec![
            "FIRMWARE_NAME:Marlin bugfix-2.1.x (Sep  8 2024 19:32:32) MACHINE_TYPE:KP3S Pro".to_string(),
            "Cap:AUTOLEVEL:0".to_string(),
            "Cap:RUNOUT:1".to_string(),
            "Cap:Z_PROBE:0".to_string(),
            "Cap:EMERGENCY_PARSER:0".to_string(),
            "Cap:PROMPT_SUPPORT:1".to_string(),
            "ok".to_string(),
        ];
        let p = FirmwareProfile::from_m115(&lines);
        assert_eq!(p.kind, FirmwareKind::Marlin);
        assert!(!p.has_z_probe);
        assert!(!p.has_autolevel);
        assert!(!p.has_emergency_parser);
        assert!(p.has_runout_sensor);
        assert!(p.supports_marlin_plr);
        assert!(p.supports_marlin_runout_toggle);

        let (ok, _) = p.can_safe_home_z(true, 6.2, 25.0);
        assert!(ok);

        let (ok_tall, _) = p.can_safe_home_z(true, 30.0, 25.0);
        assert!(!ok_tall);
    }

    #[test]
    fn test_marlin_bltouch_blocks_g28_z() {
        let lines = vec![
            "FIRMWARE_NAME:Marlin 2.1.2.1 MACHINE_TYPE:Ender-3 V2 Neo".to_string(),
            "Cap:AUTOLEVEL:1".to_string(),
            "Cap:Z_PROBE:1".to_string(),
            "Cap:EMERGENCY_PARSER:1".to_string(),
            "ok".to_string(),
        ];
        let p = FirmwareProfile::from_m115(&lines);
        assert_eq!(p.kind, FirmwareKind::Marlin);
        assert!(p.has_z_probe);
        assert!(p.has_emergency_parser);

        // Even on a tiny 3mm part in a clear corner, BLTouch must NEVER run G28 Z
        let (ok, reason) = p.can_safe_home_z(true, 3.0, 25.0);
        assert!(!ok);
        assert!(reason.contains("Z-probe"));
    }

    #[test]
    fn test_prusa_repetier_rrf_detection() {
        let prusa = FirmwareProfile::from_m115(&[
            "FIRMWARE_NAME:Prusa-Firmware-Buddy 6.0.0".to_string(),
            "ok".to_string(),
        ]);
        assert_eq!(prusa.kind, FirmwareKind::Prusa);
        assert!(prusa.has_z_probe);
        assert!(!prusa.supports_marlin_plr);
        assert!(!prusa.can_safe_home_z(true, 2.0, 25.0).0);

        let repetier = FirmwareProfile::from_m115(&[
            "FIRMWARE_NAME:Repetier_1.0.4 PROTOCOL_VERSION:1.0".to_string(),
            "ok".to_string(),
        ]);
        assert_eq!(repetier.kind, FirmwareKind::Repetier);
        assert!(!repetier.supports_marlin_plr);
        assert!(!repetier.supports_marlin_prompt_ack);

        let rrf = FirmwareProfile::from_m115(&[
            "FIRMWARE_NAME:RepRapFirmware for Duet 3 MB6HC FIRMWARE_VERSION:3.5.0".to_string(),
            "ok".to_string(),
        ]);
        assert_eq!(rrf.kind, FirmwareKind::RepRapFirmware);
        assert!(!rrf.supports_marlin_plr);
    }
}
