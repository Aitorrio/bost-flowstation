//! Host system health collector — temperatures, voltages, currents, power.
//!
//! Walks several Linux interfaces and collects whatever is available:
//!
//!   * `vcgencmd pmic_read_adc` — Raspberry Pi 4/5 firmware command, the ONLY
//!     source for PMIC rail voltages and currents on a Pi. We exec it because
//!     the rails aren't exposed through sysfs.
//!   * `/sys/class/hwmon/` — kernel-driver-exposed sensors: CPU temperature,
//!     motherboard voltages on x86 (coretemp, nct6779, etc.), NVMe temperature.
//!   * `/sys/class/powercap/intel-rapl:0/energy_uj` — Intel/AMD package energy
//!     counter, gives accurate x86 CPU power draw via a delta over time.
//!   * `/sys/class/power_supply/BAT*/power_now` — laptop / UPS HAT battery
//!     discharge in microwatts.
//!   * `/sys/class/thermal/thermal_zone*/temp` — generic kernel thermal zones
//!     (extra ARM SoC temps on RPi 4, Orange Pi, etc.) when no hwmon temp exists.
//!
//! Works on any Linux host. RPi 5 → full PMIC rail set with total power.
//! RPi 4 → CPU temp + whatever PMIC rails firmware exposes. x86 → RAPL +
//! motherboard sensors. Laptops → battery discharge. Other → just what hwmon
//! shows; total power may be None but temperatures still appear.
//!
//! Runs in its own background thread because both the shell exec and the
//! sysfs reads can stall briefly during driver IO.

mod resources;
pub use resources::spawn_sys_resources;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::net_telemetry::channel::TelemetrySink;
use crate::net_telemetry::events::{SysSensor, SysSensorKind, TelemetryEvent};

/// Sampling cadence. 2 s is the sweet spot — fast enough to feel live in the
/// topbar badge, slow enough that the `vcgencmd` exec (~10-30 ms) and a couple
/// of dozen sysfs reads don't add measurable system load.
const POLL_INTERVAL: Duration = Duration::from_millis(2000);

/// Spawn the background sampler. Returns immediately. The worker probes
/// each source on every tick and emits a TelemetryEvent::SysHealth with
/// whatever it managed to collect.
pub fn spawn_sys_health(sink: TelemetrySink) {
    thread::spawn(move || {
        // Probe vcgencmd once up-front. If it works we'll use it on every tick;
        // if it doesn't, we silently skip it and rely on hwmon/RAPL/battery.
        let have_vcgencmd = probe_vcgencmd();
        // A Pi 4 has no PMIC to read, but its firmware still reports a few voltages.
        let have_pi_volts = !have_vcgencmd && probe_pi_volts();
        if have_vcgencmd {
            tracing::info!("sys_telemetry: vcgencmd PMIC available — full Pi power data");
        } else {
            tracing::debug!("sys_telemetry: vcgencmd not available (non-Pi or older firmware)");
        }

        // RAPL gives cumulative microjoules. Power = ΔμJ / Δt. We seed with
        // the first reading and start emitting power numbers from the second
        // tick onward.
        let mut last_rapl: Option<(u64, Instant)> = read_rapl_uj().map(|uj| (uj, Instant::now()));

        loop {
            thread::sleep(POLL_INTERVAL);

            let mut sensors: Vec<SysSensor> = Vec::new();
            let mut total_power_w: Option<f32> = None;

            // ── 1. vcgencmd PMIC (Raspberry Pi) ───────────────────────────
            // This is the only way to get rail-level power on a Pi. The
            // command returns a chunk of "name_A current(N)=…A" and
            // "name_V volt(N)=…V" lines. We pair them by rail name and
            // emit voltage, current, and power = V × I for each.
            if have_vcgencmd {
                if let Some(pmic_total) = read_pmic(&mut sensors) {
                    total_power_w = Some(pmic_total);
                }
            }

            if have_pi_volts {
                read_pi_volts(&mut sensors);
            }

            // ── 2. hwmon scan (universal kernel sensors) ──────────────────
            scan_hwmon(&mut sensors);

            // ── 3. RAPL (Intel/AMD x86 only) ──────────────────────────────
            // More accurate CPU package power than anything in hwmon. Only
            // overrides `total_power_w` if no PMIC total was found.
            if let Some(new_uj) = read_rapl_uj() {
                let now = Instant::now();
                if let Some((prev_uj, prev_t)) = last_rapl {
                    let dt = now.duration_since(prev_t).as_secs_f64();
                    if dt > 0.05 && new_uj > prev_uj {
                        let watts = ((new_uj - prev_uj) as f64 / 1_000_000.0 / dt) as f32;
                        sensors.push(SysSensor {
                            name: "CPU package (RAPL)".into(),
                            kind: SysSensorKind::Power,
                            value: watts,
                        });
                        if total_power_w.is_none() {
                            total_power_w = Some(watts);
                        }
                    }
                }
                last_rapl = Some((new_uj, now));
            }

            // ── 4. Battery discharge rate (laptops, UPS HATs) ─────────────
            for battery_path in scan_power_supplies() {
                if let Some(uw) = read_int_file(&battery_path.join("power_now")) {
                    let watts = (uw.unsigned_abs() as f32) / 1_000_000.0;
                    if watts > 0.0 {
                        let name = battery_path
                            .file_name()
                            .map(|s| format!("Battery {}", s.to_string_lossy()))
                            .unwrap_or_else(|| "Battery".into());
                        sensors.push(SysSensor {
                            name,
                            kind: SysSensorKind::Power,
                            value: watts,
                        });
                        if total_power_w.is_none() {
                            total_power_w = Some(watts);
                        }
                    }
                }
            }

            // ── 5. NVMe disk temperatures ─────────────────────────────────
            scan_nvme_temps(&mut sensors);

            // ── 6. Generic thermal zones (fallback for ARM SoCs without hwmon) ─
            if !sensors.iter().any(|s| s.kind == SysSensorKind::Temperature) {
                scan_thermal_zones(&mut sensors);
            }

            sink.send(TelemetryEvent::SysHealth { total_power_w, sensors });
        }
    });
}

// ─────────────────────────────────────────────────────────────────────────
// vcgencmd PMIC (Raspberry Pi)
// ─────────────────────────────────────────────────────────────────────────

/// Returns true if `vcgencmd pmic_read_adc` exits cleanly with non-empty output.
fn probe_vcgencmd() -> bool {
    Command::new("vcgencmd")
        .arg("pmic_read_adc")
        .output()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
}

/// Run `vcgencmd pmic_read_adc`, parse the output, push sensors into `out`,
/// and return the total power computed by summing V × I per rail.
///
/// Output format:
///   3V7_WL_SW_A current(0)=0.04879650A
///   3V3_SYS_A current(1)=0.06050766A
///   …
///   3V7_WL_SW_V volt(8)=3.70627200V
///   3V3_SYS_V volt(9)=3.32766400V
///   …
///
/// Names ending in `_A` are currents, `_V` are voltages. The stripped prefix
/// (e.g. "3V7_WL_SW") is the rail key. We emit V, A, and W (= V × I) for each
/// rail and return the sum of W as the system total.
fn read_pmic(out: &mut Vec<SysSensor>) -> Option<f32> {
    let result = Command::new("vcgencmd").arg("pmic_read_adc").output().ok()?;
    if !result.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&result.stdout);

    use std::collections::HashMap;
    let mut currents: HashMap<String, f32> = HashMap::new();
    let mut voltages: HashMap<String, f32> = HashMap::new();

    // Parser is forgiving: any line matching "<NAME>_<A|V> <something>=<value><unit>"
    // contributes. Anything else is ignored.
    for line in text.lines() {
        let Some((name, value)) = parse_pmic_line(line) else {
            continue;
        };
        if let Some(prefix) = name.strip_suffix("_A") {
            currents.insert(prefix.to_string(), value);
        } else if let Some(prefix) = name.strip_suffix("_V") {
            voltages.insert(prefix.to_string(), value);
        }
    }

    // Stable presentation order: most-interesting rails first so the badge
    // and tab both show the SoC power before peripheral rails.
    const RAIL_ORDER: &[&str] = &[
        "VDD_CORE", // ARM cores — biggest single consumer
        "EXT5V",    // external 5V — voltage-only (no current measured)
        "1V8_SYS",
        "3V3_SYS",
        "1V1_SYS", // SoC supplies
        "0V8_SW",
        "0V8_AON", // switched and always-on
        "DDR_VDD2",
        "DDR_VDDQ",  // memory
        "3V7_WL_SW", // WiFi/BT
        "3V3_DAC",
        "3V3_ADC", // audio
        "HDMI",
        "BATT", // peripherals
    ];

    // Build the ordered key list. Anything that appears in voltages or currents
    // but isn't in our priority list goes at the end.
    let mut ordered: Vec<String> = RAIL_ORDER
        .iter()
        .map(|s| s.to_string())
        .filter(|s| voltages.contains_key(s) || currents.contains_key(s))
        .collect();
    let mut extras: Vec<String> = voltages
        .keys()
        .chain(currents.keys())
        .cloned()
        .filter(|k| !RAIL_ORDER.contains(&k.as_str()))
        .collect();
    extras.sort();
    extras.dedup();
    ordered.extend(extras);

    let mut total_w: f32 = 0.0;
    for rail in &ordered {
        let v = voltages.get(rail).copied();
        let a = currents.get(rail).copied();

        if let Some(volts) = v {
            out.push(SysSensor {
                name: rail.clone(),
                kind: SysSensorKind::Voltage,
                value: volts,
            });
        }
        if let Some(amps) = a {
            out.push(SysSensor {
                name: rail.clone(),
                kind: SysSensorKind::Current,
                value: amps,
            });
        }
        if let (Some(volts), Some(amps)) = (v, a) {
            let watts = volts * amps;
            if watts > 0.0001 {
                out.push(SysSensor {
                    name: rail.clone(),
                    kind: SysSensorKind::Power,
                    value: watts,
                });
                total_w += watts;
            }
        }
    }

    if total_w > 0.0 { Some(total_w) } else { None }
}

/// Parse one line of `vcgencmd pmic_read_adc` output.
/// Returns (rail_name_with_suffix, value) e.g. ("3V3_SYS_A", 0.06050766).
fn parse_pmic_line(line: &str) -> Option<(String, f32)> {
    // Format: "<NAME> <kind>(<N>)=<value><unit>"
    // Split on '=' to grab the value; first whitespace-separated token is the
    // rail name (with _A or _V suffix).
    let (lhs, rhs) = line.split_once('=')?;
    let name = lhs.split_whitespace().next()?.to_string();
    // rhs ends with 'A' or 'V' (the unit char). Trim it.
    let value_str = rhs.trim();
    let value_str = value_str
        .strip_suffix('A')
        .or_else(|| value_str.strip_suffix('V'))
        .unwrap_or(value_str);
    let value: f32 = value_str.parse().ok()?;
    Some((name, value))
}

// ─────────────────────────────────────────────────────────────────────────
// hwmon scan
// ─────────────────────────────────────────────────────────────────────────

/// Walk /sys/class/hwmon/hwmon* and push everything useful into `out`.
///
/// hwmon naming convention:
///   tempN_input    → millidegrees C
///   inN_input      → millivolts
///   currN_input    → milliamperes
///   powerN_input   → microwatts
///   <prefix>N_label → human-readable label for that channel
fn scan_hwmon(out: &mut Vec<SysSensor>) {
    let Ok(dir) = fs::read_dir("/sys/class/hwmon") else {
        return;
    };
    for entry in dir.flatten() {
        let path = entry.path();
        let chip_name = read_string_file(&path.join("name")).unwrap_or_else(|| "hwmon".into());
        scan_hwmon_chip(&path, &chip_name, out);
    }
}

fn scan_hwmon_chip(path: &Path, chip_name: &str, out: &mut Vec<SysSensor>) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    let names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().to_str().map(String::from)).collect();

    for name in &names {
        let Some(stripped) = name.strip_suffix("_input") else {
            continue;
        };
        let (prefix, channel) = split_prefix_channel(stripped);

        let (kind, scale) = match prefix {
            "temp" => (SysSensorKind::Temperature, 1.0 / 1000.0),
            "in" => (SysSensorKind::Voltage, 1.0 / 1000.0),
            "curr" => (SysSensorKind::Current, 1.0 / 1000.0),
            "power" => (SysSensorKind::Power, 1.0 / 1_000_000.0),
            _ => continue,
        };

        let value = match read_int_file(&path.join(name)) {
            Some(v) => v as f32 * scale,
            None => continue,
        };

        // Pair with `<prefix><N>_label` if present, else build "<chip> <prefix><N>".
        let label_file = format!("{}{}_label", prefix, channel);
        let label = if names.iter().any(|n| n == &label_file) {
            read_string_file(&path.join(&label_file)).unwrap_or_else(|| chip_name.into())
        } else {
            format!("{} {}{}", chip_name, prefix, channel)
        };

        out.push(SysSensor { name: label, kind, value });
    }
}

fn split_prefix_channel(s: &str) -> (&str, &str) {
    let split_at = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
    s.split_at(split_at)
}

// ─────────────────────────────────────────────────────────────────────────
// RAPL (Intel/AMD x86)
// ─────────────────────────────────────────────────────────────────────────

fn read_rapl_uj() -> Option<u64> {
    let s = fs::read_to_string("/sys/class/powercap/intel-rapl:0/energy_uj").ok()?;
    s.trim().parse().ok()
}

// ─────────────────────────────────────────────────────────────────────────
// power_supply / batteries
// ─────────────────────────────────────────────────────────────────────────

fn scan_power_supplies() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/sys/class/power_supply") else {
        return out;
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if let Some(t) = read_string_file(&path.join("type")) {
            if t == "Battery" {
                out.push(path);
            }
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────
// NVMe disk temperatures
// ─────────────────────────────────────────────────────────────────────────

fn scan_nvme_temps(out: &mut Vec<SysSensor>) {
    let Ok(dir) = fs::read_dir("/sys/class/nvme") else {
        return;
    };
    for entry in dir.flatten() {
        let nvme_name = entry.file_name().to_string_lossy().into_owned();
        let candidates = [
            entry.path().join("hwmon0/temp1_input"),
            entry.path().join("hwmon1/temp1_input"),
            entry.path().join("device/hwmon0/temp1_input"),
        ];
        for c in &candidates {
            if let Some(v) = read_int_file(c) {
                out.push(SysSensor {
                    name: format!("NVMe {}", nvme_name),
                    kind: SysSensorKind::Temperature,
                    value: v as f32 / 1000.0,
                });
                break;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Generic thermal zones (fallback for ARM SoCs without hwmon temp entries)
// ─────────────────────────────────────────────────────────────────────────

/// Best-effort primary host temperature in °C, for the U-STATUS info responder. Scans the kernel
/// thermal zones and prefers a CPU/SoC/package zone, falling back to the hottest reading. Returns
/// `None` where no thermal zones exist (e.g. a macOS dev host).
pub fn cpu_temp_c() -> Option<f32> {
    let dir = fs::read_dir("/sys/class/thermal").ok()?;
    let mut readings: Vec<(String, f32)> = Vec::new();
    for entry in dir.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("thermal_zone") {
            continue;
        }
        let path = entry.path();
        if let Some(millideg) = read_int_file(&path.join("temp")) {
            let kind = read_string_file(&path.join("type")).unwrap_or_default().to_lowercase();
            readings.push((kind, millideg as f32 / 1000.0));
        }
    }
    readings
        .iter()
        .find(|(k, _)| k.contains("cpu") || k.contains("soc") || k.contains("pkg") || k.contains("x86"))
        .map(|(_, t)| *t)
        .or_else(|| {
            readings
                .iter()
                .map(|(_, t)| *t)
                .fold(None, |m, t| Some(m.map_or(t, |x: f32| x.max(t))))
        })
}

/// Best-effort primary (outbound) host IPv4 address, for the U-STATUS info responder. Uses the
/// connect-a-UDP-socket trick: no packet is sent, the kernel just resolves which local interface
/// would route to a public address — which is the hotspot/LAN address the operator wants. Returns
/// `None` when there is no usable route.
pub fn primary_ip() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_unspecified() || ip.is_loopback() {
        return None;
    }
    Some(ip.to_string())
}

fn scan_thermal_zones(out: &mut Vec<SysSensor>) {
    let Ok(dir) = fs::read_dir("/sys/class/thermal") else {
        return;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("thermal_zone") {
            continue;
        }
        let path = entry.path();
        let zone_type = read_string_file(&path.join("type")).unwrap_or_else(|| name_str.to_string());
        if let Some(millideg) = read_int_file(&path.join("temp")) {
            out.push(SysSensor {
                name: zone_type,
                kind: SysSensorKind::Temperature,
                value: millideg as f32 / 1000.0,
            });
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// CPU name, clock and throttling (System page)
// ─────────────────────────────────────────────────────────────────────────

/// Arm core names by the `CPU part` number of `/proc/cpuinfo` (implementer 0x41, Arm Ltd.).
fn arm_core(part: &str) -> Option<&'static str> {
    Some(match part.to_ascii_lowercase().as_str() {
        "0xb76" => "ARM1176",
        "0xc07" => "Cortex-A7",
        "0xd03" => "Cortex-A53",
        "0xd04" => "Cortex-A35",
        "0xd05" => "Cortex-A55",
        "0xd07" => "Cortex-A57",
        "0xd08" => "Cortex-A72",
        "0xd09" => "Cortex-A73",
        "0xd0a" => "Cortex-A75",
        "0xd0b" => "Cortex-A76",
        "0xd0d" => "Cortex-A77",
        _ => return None,
    })
}

/// A readable CPU name from `/proc/cpuinfo`. A PC has `model name`; a 64-bit Raspberry Pi
/// OS has neither that nor `Hardware`, only the board (`Model`) and the core number
/// (`CPU part`). `max_khz` is the highest clock (`cpuinfo_max_freq`), when known. A core the
/// table does not know is named by `lscpu` (asked only then, see [`lscpu_model_name`]).
pub fn cpu_model(cpuinfo: &str, max_khz: Option<u64>, lscpu: impl FnOnce() -> Option<String>) -> String {
    let field = |key: &str| {
        cpuinfo.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim().eq_ignore_ascii_case(key) && !v.trim().is_empty()).then(|| v.trim().to_string())
        })
    };
    if let Some(m) = field("model name") {
        return m;
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = field("Model").or_else(|| field("Hardware")) {
        parts.push(m);
    }
    if let Some(core) = field("CPU part").as_deref().and_then(arm_core).map(str::to_string).or_else(lscpu) {
        parts.push(core);
    }
    if let Some(khz) = max_khz.filter(|k| *k > 0) {
        parts.push(if khz >= 1_000_000 { format!("{} GHz", (khz as f64 / 1_000_000.0 * 10.0).round() / 10.0) } else { format!("{} MHz", khz / 1000) });
    }
    if parts.is_empty() { "unknown".to_string() } else { parts.join(" · ") }
}

/// `Model name` of `lscpu` (`LC_ALL=C`), which decodes Arm implementer and part numbers into a
/// core name. Asked once per process and kept; `None` when lscpu is missing or has no name.
pub fn lscpu_model_name() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let out = Command::new("lscpu").env("LC_ALL", "C").output().ok()?;
        if !out.status.success() {
            return None;
        }
        parse_lscpu_model_name(&String::from_utf8_lossy(&out.stdout))
    })
    .clone()
}

fn parse_lscpu_model_name(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        let v = v.trim();
        (k.trim() == "Model name" && !v.is_empty() && v != "-").then(|| v.to_string())
    })
}

/// Clock of CPU 0 in kHz: (now, highest), from cpufreq.
pub fn cpu_clock_khz() -> (Option<u64>, Option<u64>) {
    let base = Path::new("/sys/devices/system/cpu/cpu0/cpufreq");
    let get = |f: &str| read_int_file(&base.join(f)).and_then(|v| u64::try_from(v).ok());
    (get("scaling_cur_freq"), get("cpuinfo_max_freq"))
}

/// The bits of `vcgencmd get_throttled` (Raspberry Pi firmware): under-voltage, clock capped,
/// throttled and soft temperature limit, each now (bits 0 to 3) and since boot (16 to 19).
pub fn throttled() -> Option<u32> {
    let out = Command::new("vcgencmd").arg("get_throttled").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_throttled(&String::from_utf8_lossy(&out.stdout))
}

fn parse_throttled(text: &str) -> Option<u32> {
    let v = text.trim().strip_prefix("throttled=")?;
    u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()
}

/// Voltages a Raspberry Pi without PMIC (Pi 4 and older) reports through `vcgencmd measure_volts`.
fn read_pi_volts(out: &mut Vec<SysSensor>) {
    for (id, name) in [("core", "Core voltage"), ("sdram_c", "SDRAM controller voltage"), ("sdram_i", "SDRAM I/O voltage"), ("sdram_p", "SDRAM PHY voltage")] {
        let Ok(o) = Command::new("vcgencmd").args(["measure_volts", id]).output() else { return };
        if !o.status.success() {
            continue;
        }
        if let Some(v) = parse_volts(&String::from_utf8_lossy(&o.stdout)) {
            out.push(SysSensor { name: name.into(), kind: SysSensorKind::Voltage, value: v });
        }
    }
}

fn parse_volts(text: &str) -> Option<f32> {
    text.trim().strip_prefix("volt=")?.trim_end_matches('V').parse().ok()
}

fn probe_pi_volts() -> bool {
    Command::new("vcgencmd").args(["measure_volts", "core"]).output().map(|o| o.status.success() && parse_volts(&String::from_utf8_lossy(&o.stdout)).is_some()).unwrap_or(false)
}

// ─────────────────────────────────────────────────────────────────────────
// File-reading helpers
// ─────────────────────────────────────────────────────────────────────────

fn read_string_file(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_int_file(path: &Path) -> Option<i64> {
    read_string_file(path)?.parse().ok()
}

#[cfg(test)]
mod cpu_tests {
    use super::*;

    /// A 64-bit Raspberry Pi OS on a Pi 4 has no `model name` line (the System page said "unknown").
    #[test]
    fn the_cpu_of_a_64_bit_pi_is_named_from_board_and_core() {
        let pi4 = "processor\t: 0\nBogoMIPS\t: 108.00\nCPU implementer\t: 0x41\nCPU part\t: 0xd08\nCPU revision\t: 3\n\nRevision\t: c03114\nModel\t\t: Raspberry Pi 4 Model B Rev 1.4\n";
        let no_lscpu = || -> Option<String> { panic!("lscpu asked for a known core") };
        assert_eq!(cpu_model(pi4, Some(1_800_000), no_lscpu), "Raspberry Pi 4 Model B Rev 1.4 · Cortex-A72 · 1.8 GHz");
        let pi5 = "CPU part\t: 0xd0b\nModel\t\t: Raspberry Pi 5 Model B Rev 1.0\n";
        assert_eq!(cpu_model(pi5, Some(2_400_000), no_lscpu), "Raspberry Pi 5 Model B Rev 1.0 · Cortex-A76 · 2.4 GHz");
        assert_eq!(cpu_model("model name\t: Intel(R) Core(TM) i5-8250U CPU @ 1.60GHz\n", Some(3_400_000), no_lscpu), "Intel(R) Core(TM) i5-8250U CPU @ 1.60GHz");
        assert_eq!(cpu_model("Hardware\t: BCM2835\nCPU part\t: 0xd03\n", Some(600_000), no_lscpu), "BCM2835 · Cortex-A53 · 600 MHz");
        assert_eq!(cpu_model("", None, || None), "unknown");
    }

    /// A core the table does not know (here an Arm Neoverse-N1 server) is named by lscpu,
    /// as PR #120 does for ARM64 hosts without `model name`.
    #[test]
    fn an_unknown_arm_core_is_named_by_lscpu() {
        let n1 = "processor\t: 0\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n";
        assert_eq!(cpu_model(n1, Some(3_000_000), || Some("Neoverse-N1".into())), "Neoverse-N1 · 3 GHz");
        assert_eq!(cpu_model(n1, None, || None), "unknown");
        let lscpu = "Architecture:             aarch64\n  CPU op-mode(s):         32-bit, 64-bit\nVendor ID:                ARM\n  Model name:             Cortex-A72\n    Model:                3\n";
        assert_eq!(parse_lscpu_model_name(lscpu).as_deref(), Some("Cortex-A72"));
        assert_eq!(parse_lscpu_model_name("Vendor ID: ARM\nModel name: -\n"), None);
        assert_eq!(parse_lscpu_model_name(""), None);
    }

    #[test]
    fn firmware_answers_are_read() {
        assert_eq!(parse_throttled("throttled=0x50005\n"), Some(0x50005));
        assert_eq!(parse_throttled("throttled=0x0"), Some(0));
        assert_eq!(parse_throttled("error"), None);
        assert_eq!(parse_volts("volt=0.8500V\n"), Some(0.85));
        assert_eq!(parse_volts("volt=1.1000V"), Some(1.1));
    }
}
