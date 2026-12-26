//! CPU topology discovery, power profile normalization, and policy constants.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

pub const DEFAULT_CPU_ROOT: &str = "/sys/devices/system/cpu";

pub const NO_CAP: &str = "max";
pub const WEIGHT_DEFAULT: &str = "100";
pub const WEIGHT_VISIBLE: &str = "200";
pub const WEIGHT_HIDDEN: &str = "25";

/// Cap at 15/16 of an E core, so rounding can never land above its capacity
/// (`util_fits_cpu()` treats a task as fitting the core when `uclamp.max <= capacity`).
pub const CAP_NUM: u32 = 15;
pub const CAP_DEN: u32 = 16;

/// One pegged thread can never show more than 1.0 cores, so "a full E core" has
/// to be detected a little below that.
pub const ENTER_CORES: f64 = 0.85;
pub const ENTER_HOLD_S: f64 = 2.0;

/// The same work needs only E/P of the CPU time once it runs on a P core. The
/// exit threshold is scaled by that ratio (times this margin), or a promoted app
/// would look idle at once and flip between the two states forever.
pub const EXIT_MARGIN: f64 = 0.6;
pub const EXIT_HOLD_S: f64 = 3.0;
pub const TICK_S: u64 = 1;

/// Longest interval one sample may count for (a stalled loop is not evidence).
pub const MAX_CREDIT_S: f64 = 1.5;
pub const HOLD_EPSILON_S: f64 = 0.05;

pub const PERFORMANCE: &str = "performance";
pub const BALANCED: &str = "balanced";
pub const POWER_SAVER: &str = "power-saver";

pub const VISIBLE: &str = "visible";
pub const AUDIO: &str = "audio";
pub const PROMOTED: &str = "promoted";
pub const CAPPED: &str = "capped";

/// Normalize a power profile name; unknown or missing profiles get no caps (`performance`).
pub fn normalize_profile(name: Option<&str>) -> &'static str {
    match name.map(str::trim) {
        Some("balanced") => BALANCED,
        Some("power-saver" | "low-power") => POWER_SAVER,
        _ => PERFORMANCE,
    }
}

/// Asymmetric CPU capacity description and derived `cpu.uclamp.max` percentage string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    pub e_capacity: u32,
    pub p_capacity: u32,
    pub cap: String,
}

/// Format the `cpu.uclamp.max` percentage string for a given E-core capacity.
pub fn format_cap(e_capacity: u32) -> String {
    let util = u64::from(e_capacity) * u64::from(CAP_NUM) / u64::from(CAP_DEN);
    format!("{:.2}", (util as f64) * 100.0 / 1024.0)
}

/// Return the [`Topology`], or `None` when all CPUs have equal capacity (nothing to steer).
pub fn read_topology(cpu_root: impl AsRef<Path>) -> Option<Topology> {
    let entries = fs::read_dir(cpu_root.as_ref()).ok()?;
    let mut min_cap: Option<i64> = None;
    let mut max_cap: Option<i64> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("cpu") else {
            continue;
        };
        if !rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let cap_path = entry.path().join("cpu_capacity");
        let Ok(text) = fs::read_to_string(&cap_path) else {
            continue;
        };
        let Ok(cap) = text.trim().parse::<i64>() else {
            continue;
        };
        min_cap = Some(min_cap.map_or(cap, |m| m.min(cap)));
        max_cap = Some(max_cap.map_or(cap, |m| m.max(cap)));
    }

    let (Some(lo), Some(hi)) = (min_cap, max_cap) else {
        return None;
    };
    if lo <= 0 || lo >= hi {
        return None;
    }
    let e_capacity = u32::try_from(lo).ok()?;
    let p_capacity = u32::try_from(hi).ok()?;
    Some(Topology {
        e_capacity,
        p_capacity,
        cap: format_cap(e_capacity),
    })
}

/// Governors that keep energy-aware scheduling off (EAS requires `schedutil`).
pub fn eas_blockers(cpu_root: impl AsRef<Path>) -> Vec<String> {
    let cpufreq = cpu_root.as_ref().join("cpufreq");
    let Ok(entries) = fs::read_dir(&cpufreq) else {
        return Vec::new();
    };
    let mut found = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|s| s.starts_with("policy")) {
            continue;
        }
        let gov_path = entry.path().join("scaling_governor");
        if let Ok(text) = fs::read_to_string(&gov_path) {
            let gov = text.trim();
            if gov != "schedutil" {
                found.insert(gov.to_owned());
            }
        }
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_fits_the_e_core_on_any_chip() {
        for ecap in 100u32..1000 {
            let cap_str = format_cap(ecap);
            // Mirror Linux kernel's capacity_from_percent().
            let pct: u64 = cap_str.replace('.', "").parse().unwrap();
            let kernel = (pct * 1024 + 5000) / 10000;
            assert!(
                kernel <= u64::from(ecap),
                "ecap={ecap} cap={cap_str} kernel={kernel}"
            );
            assert!(
                (kernel as f64) > (ecap as f64) * 0.9,
                "ecap={ecap} cap={cap_str} kernel={kernel}"
            );
        }
    }

    #[test]
    fn cap_matches_python_exact_decimals() {
        assert_eq!(format_cap(383), "35.06");
        // util = 205 * 15 / 16 = 192 -> 192 * 100 / 1024 = 18.75
        assert_eq!(format_cap(205), "18.75");
        // Round-half-to-even check: util = 32 -> 3.125 -> "3.12"; util = 96 -> 9.375 -> "9.38"
        assert_eq!(format!("{:.2}", 32.0f64 * 100.0 / 1024.0), "3.12");
        assert_eq!(format!("{:.2}", 96.0f64 * 100.0 / 1024.0), "9.38");
    }

    #[test]
    fn normalize_profile_aliases_and_unknowns() {
        assert_eq!(normalize_profile(Some("balanced")), BALANCED);
        assert_eq!(normalize_profile(Some(" balanced\n")), BALANCED);
        assert_eq!(normalize_profile(Some("power-saver")), POWER_SAVER);
        assert_eq!(normalize_profile(Some("low-power\n")), POWER_SAVER);
        assert_eq!(normalize_profile(Some("performance")), PERFORMANCE);
        assert_eq!(normalize_profile(Some("unknown-profile")), PERFORMANCE);
        assert_eq!(normalize_profile(Some("")), PERFORMANCE);
        assert_eq!(normalize_profile(None), PERFORMANCE);
    }
}
