//! Opt-in Linux host resources. All reads run outside the RF stack and are bounded.
//! CPU counters and memory semantics: Linux Documentation/filesystems/proc.rst.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use tetra_config::bluestation::SharedConfig;

use crate::net_telemetry::{TelemetryEvent, TelemetrySink};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const REQUEST_POLL: Duration = Duration::from_millis(200);
const MAX_PROC_BYTES: usize = 512 * 1024;
const MAX_MODEL_BYTES: usize = 256;

/// One lightweight station-wide sampler, idle until reports are enabled.
/// It is independent of potentially slow sysfs/firmware commands in SysHealth.
pub fn spawn_sys_resources(sink: TelemetrySink, cfg: SharedConfig) {
    thread::spawn(move || {
        let mut sampler = ResourceSampler::default();
        let mut last_generation = None;
        let mut last_sample: Option<Instant> = None;
        loop {
            if !cfg.config().telemetry.as_ref().is_some_and(|t| t.report_system_resources) {
                if last_sample.take().is_some() {
                    sampler = ResourceSampler::default();
                    last_generation = None;
                }
                thread::sleep(REQUEST_POLL);
                continue;
            }
            let generation = sink.radio_snapshot_generation();
            let now = Instant::now();
            if should_sample(last_generation, last_sample, generation, now) {
                // Capture generation before all reads. A reconnect during a read invalidates
                // this report; the worker drops it and the next pass services the new request.
                last_generation = Some(generation);
                last_sample = Some(now);
                let stat = read_bounded(Path::new("/proc/stat"), MAX_PROC_BYTES);
                let meminfo = read_bounded(Path::new("/proc/meminfo"), MAX_PROC_BYTES);
                let model = read_board_model(&[
                    Path::new("/proc/device-tree/model"),
                    Path::new("/sys/firmware/devicetree/base/model"),
                ]);
                let installed = read_installed_memory(
                    model.as_deref(),
                    &[
                        Path::new("/proc/device-tree/system/linux,revision"),
                        Path::new("/sys/firmware/devicetree/base/system/linux,revision"),
                    ],
                );
                sink.send(sampler.sample(generation, stat.as_deref(), meminfo.as_deref(), model, installed));
            }
            thread::sleep(REQUEST_POLL);
        }
    });
}

fn should_sample(last_generation: Option<u64>, last_sample: Option<Instant>, generation: u64, now: Instant) -> bool {
    last_generation != Some(generation) || last_sample.is_none_or(|at| now.saturating_duration_since(at) >= SAMPLE_INTERVAL)
}

fn read_bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

#[derive(Clone, Debug)]
struct CpuReading {
    // user, nice, system, idle, iowait, irq, softirq, steal. guest and guest_nice
    // are already accounted in user/nice; summing them again would double-count.
    counters: [u64; 8],
    online: Vec<u16>,
}

fn parse_cpu(bytes: &[u8]) -> Option<CpuReading> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut counters = None;
    let mut online = BTreeSet::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else {
            continue;
        };
        if name == "cpu" {
            if counters.is_some() {
                return None;
            }
            let values = fields.take(8).map(str::parse::<u64>).collect::<Result<Vec<_>, _>>().ok()?;
            if values.len() < 4 {
                return None;
            }
            let mut current = [0; 8];
            current[..values.len()].copy_from_slice(&values);
            counters = Some(current);
        } else if let Some(index) = name.strip_prefix("cpu") {
            if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) {
                let index = index.parse::<u16>().ok()?;
                if !online.insert(index) {
                    return None;
                }
            }
        }
    }
    if online.is_empty() || online.len() > u16::MAX as usize {
        return None;
    }
    Some(CpuReading {
        counters: counters?,
        online: online.into_iter().collect(),
    })
}

fn cpu_busy(previous: &CpuReading, current: &CpuReading) -> Option<f32> {
    if previous.online != current.online {
        return None;
    }
    let mut delta = [0; 8];
    for (i, value) in delta.iter_mut().enumerate() {
        // Kernel counters can reset; iowait can also decrease. Do not clamp a
        // negative delta into an apparently valid 0% sample.
        *value = current.counters[i].checked_sub(previous.counters[i])?;
    }
    let total: u128 = delta.iter().map(|&value| value as u128).sum();
    if total == 0 {
        return None;
    }
    let idle = delta[3] as u128 + delta[4] as u128;
    Some(((total - idle) as f64 * 100.0 / total as f64) as f32)
}

fn parse_memory(bytes: &[u8]) -> (Option<u64>, Option<u64>) {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (None, None);
    };
    fn field(text: &str, name: &str) -> Option<u64> {
        let mut matching = text.lines().filter_map(|line| line.split_once(':')).filter(|(key, _)| *key == name);
        let (_, value) = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        let mut parts = value.split_whitespace();
        let kb = parts.next()?.parse::<u64>().ok()?;
        if parts.next()? != "kB" || parts.next().is_some() {
            return None;
        }
        kb.checked_mul(1024)
    }
    let total = field(text, "MemTotal").filter(|&value| value > 0);
    let available = total.and_then(|total| field(text, "MemAvailable").filter(|&value| value <= total));
    (total, available)
}

fn parse_board_model(bytes: &[u8]) -> Option<String> {
    if bytes.len() > MAX_MODEL_BYTES {
        return None;
    }
    let value = std::str::from_utf8(bytes).ok()?.trim_end_matches('\0');
    if value.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let value = value.trim_matches(' ');
    if value.len() > 128
        || !value.starts_with("Raspberry Pi ")
        || value.len() <= "Raspberry Pi ".len()
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b" .()+-/".contains(&byte))
    {
        return None;
    }
    Some(value.to_string())
}

fn read_board_model(paths: &[&Path]) -> Option<String> {
    paths
        .iter()
        .find_map(|path| parse_board_model(&read_bounded(path, MAX_MODEL_BYTES)?))
}

/// Decode the documented memory field, without exporting revision or reading serial.
/// Raspberry Pi documentation: new flag bit 23 and memory-size bits 20..22.
fn parse_installed_memory(bytes: &[u8], model: Option<&str>) -> Option<u64> {
    parse_board_model(model?.as_bytes())?;
    let raw: [u8; 4] = bytes.try_into().ok()?;
    let revision = u32::from_be_bytes(raw);
    const MIB: u64 = 1024 * 1024;
    if revision & (1 << 23) != 0 {
        let code = (revision >> 20) & 7;
        // Code 7 means Other, not 32 GiB; its separate firmware parameter is not read here.
        (code <= 6).then(|| (256 * MIB) << code)
    } else {
        // Only unambiguous legacy entries in the official table. 0x0015 lists
        // both 256/512 MB; unrecognised or flagged legacy values stay unknown.
        match revision {
            0x0002..=0x0009 | 0x0012 => Some(256 * MIB),
            0x000d..=0x0011 | 0x0013..=0x0014 => Some(512 * MIB),
            _ => None,
        }
    }
}

fn read_installed_memory(model: Option<&str>, paths: &[&Path]) -> Option<u64> {
    parse_board_model(model?.as_bytes())?;
    paths.iter().find_map(|path| parse_installed_memory(&read_bounded(path, 4)?, model))
}

#[derive(Default)]
struct ResourceSampler {
    previous_cpu: Option<CpuReading>,
    generation: Option<u64>,
}

impl ResourceSampler {
    fn sample(
        &mut self,
        generation: u64,
        stat: Option<&[u8]>,
        meminfo: Option<&[u8]>,
        model: Option<String>,
        memory_installed_bytes: Option<u64>,
    ) -> TelemetryEvent {
        if self.generation != Some(generation) {
            self.previous_cpu = None;
            self.generation = Some(generation);
        }
        let current = stat.and_then(parse_cpu);
        let cpu_busy_percent = self
            .previous_cpu
            .as_ref()
            .zip(current.as_ref())
            .and_then(|(previous, current)| cpu_busy(previous, current));
        let cpu_logical_cores = current.as_ref().map(|value| value.online.len() as u16);
        self.previous_cpu = current;
        let (memory_total_bytes, memory_available_bytes) = meminfo.map(parse_memory).unwrap_or((None, None));
        TelemetryEvent::SysResourceSnapshot {
            generation,
            cpu_logical_cores,
            cpu_busy_percent,
            memory_total_bytes,
            memory_available_bytes,
            board_model: model,
            memory_installed_bytes,
        }
    }
}

#[cfg(test)]
#[path = "resource_tests.rs"]
mod tests;
