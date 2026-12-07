//! Live system collectors — the real MangoHud data path.
//!
//! Sources (all sysfs/procfs, no unsafe, no external tools):
//!   CPU usage   /proc/stat delta over ~100 ms
//!   CPU power   /sys/class/powercap/intel-rapl:*/energy_uj delta (W)
//!   CPU freq    /sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq
//!   CPU temp    hwmon `coretemp`/`k10temp`/`zenpower`, else thermal zones
//!   RAM/swap    /proc/meminfo
//!   GPU         /sys/class/drm/cardN/device — gpu_busy_percent (amdgpu),
//!               mem_info_vram_*, hwmon temp1/power1/fan1, pp_dpm_sclk
//!
//! `collect()` returns one [`Sample`]; `watch()` repeats it on an
//! interval for the overlay loop.

use crate::{CpuMetrics, GpuMetrics, RamMetrics};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One sampling instant of system metrics.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub gpu: GpuMetrics,
    pub cpu: CpuMetrics,
    pub ram: RamMetrics,
}

fn read_file(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_f64(p: &Path) -> Option<f64> {
    read_file(p)?.parse().ok()
}

// ============================================================================
// CPU
// ============================================================================

/// (busy_jiffies, total_jiffies) from /proc/stat aggregate line.
fn cpu_jiffies() -> Option<(u64, u64)> {
    let text = read_file(Path::new("/proc/stat"))?;
    let line = text.lines().next()?;
    if !line.starts_with("cpu ") {
        return None;
    }
    let nums: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0); // idle + iowait
    let total: u64 = nums.iter().sum();
    Some((total - idle, total))
}

/// RAPL energy counter in microjoules (package domain preferred).
fn rapl_energy_uj() -> Option<u64> {
    let base = Path::new("/sys/class/powercap");
    let rd = fs::read_dir(base).ok()?;
    let mut best: Option<(u64, u64)> = None; // (name_sort_key, energy)
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("intel-rapl:") {
            continue;
        }
        // prefer :0 (package) over :1 (core) etc. — take lowest index
        let idx: u64 = name.rsplit(':').next()?.parse().ok()?;
        let energy = read_f64(&e.path().join("energy_uj"))? as u64;
        if best.map(|(i, _)| idx < i).unwrap_or(true) {
            best = Some((idx, energy));
        }
    }
    best.map(|(_, e)| e)
}

fn cpu_frequency_mhz() -> f64 {
    // cpufreq in kHz -> MHz
    if let Some(khz) = read_f64(Path::new(
        "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq",
    )) {
        return khz / 1000.0;
    }
    // fallback: first cpu MHz from /proc/cpuinfo
    if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("cpu MHz") {
                if let Ok(v) = rest.trim_start_matches(':').trim().parse::<f64>() {
                    return v;
                }
            }
        }
    }
    0.0
}

/// Hottest CPU temperature in °C via hwmon thermal drivers, else
/// /sys/class/thermal zones.
fn cpu_temperature_c() -> f64 {
    let mut best = f64::NEG_INFINITY;
    // hwmon: look for known CPU thermal drivers
    if let Ok(rd) = fs::read_dir("/sys/class/hwmon") {
        for e in rd.flatten() {
            let dir = e.path();
            let name = read_file(&dir.join("name")).unwrap_or_default();
            if !matches!(
                name.as_str(),
                "coretemp" | "k10temp" | "zenpower" | "cpu_thermal"
            ) {
                continue;
            }
            for f in ["temp1_input", "temp2_input"] {
                if let Some(mc) = read_f64(&dir.join(f)) {
                    best = best.max(mc / 1000.0);
                }
            }
        }
    }
    if best.is_finite() {
        return best;
    }
    // thermal zones fallback — take the max across zones
    if let Ok(rd) = fs::read_dir("/sys/class/thermal") {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("thermal_zone") {
                continue;
            }
            if let Some(mc) = read_f64(&e.path().join("temp")) {
                best = best.max(mc / 1000.0);
            }
        }
    }
    if best.is_finite() {
        best
    } else {
        0.0
    }
}

// ============================================================================
// RAM
// ============================================================================

fn ram_metrics() -> RamMetrics {
    let mut m = RamMetrics::default();
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        let get = |key: &str| -> f64 {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|r| r.trim_start_matches(':').split_whitespace().next())
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0)
                / 1024.0 // kB -> MB
        };
        m.total_mb = get("MemTotal:");
        let avail = get("MemAvailable:");
        m.used_mb = (m.total_mb - avail).max(0.0);
        m.swap_total_mb = get("SwapTotal:");
        let swap_free = get("SwapFree:");
        m.swap_used_mb = (m.swap_total_mb - swap_free).max(0.0);
    }
    m
}

// ============================================================================
// GPU — /sys/class/drm/cardN/device
// ============================================================================

/// A hwmon directory with the sensors we care about.
struct Hwmon {
    dir: PathBuf,
}

impl Hwmon {
    fn temp_c(&self) -> f64 {
        for i in 1..=3 {
            if let Some(mc) = read_f64(&self.dir.join(format!("temp{i}_input"))) {
                // temp*_input is millidegrees C
                return mc / 1000.0;
            }
        }
        0.0
    }
    fn power_w(&self) -> f64 {
        // power*_average is microwatts
        for i in 1..=2 {
            if let Some(uw) = read_f64(&self.dir.join(format!("power{i}_average"))) {
                return uw / 1_000_000.0;
            }
        }
        0.0
    }
    fn fan_percent(&self) -> f64 {
        for i in 1..=2 {
            if let Some(rpm) = read_f64(&self.dir.join(format!("fan{i}_input"))) {
                // report raw RPM as percent-ish only if we had max; clamp 0..100
                return rpm.min(100.0);
            }
        }
        0.0
    }
}

fn find_hwmon(device: &Path) -> Option<Hwmon> {
    let hwmon_dir = device.join("hwmon");
    let rd = fs::read_dir(&hwmon_dir).ok()?;
    let mut candidates: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    candidates.sort();
    for c in &candidates {
        // prefer a hwmon exposing temp
        if c.join("temp1_input").exists() {
            return Some(Hwmon { dir: c.clone() });
        }
    }
    candidates.first().cloned().map(|dir| Hwmon { dir })
}

/// GPU device dirs under /sys/class/drm (cardN, not cardN-*/connectors).
fn gpu_devices() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/class/drm") {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !(name.starts_with("card") && name[4..].chars().all(|c| c.is_ascii_digit())) {
                continue;
            }
            let dev = e.path().join("device");
            if dev.is_dir() {
                out.push(dev);
            }
        }
    }
    out.sort();
    out
}

fn gpu_metrics_for(device: &Path) -> GpuMetrics {
    // amdgpu busy percent
    let usage_percent = read_f64(&device.join("gpu_busy_percent")).unwrap_or(0.0);
    // VRAM (i915 + amdgpu both expose mem_info_vram_*)
    let total_b = read_f64(&device.join("mem_info_vram_total")).unwrap_or(0.0);
    let used_b = read_f64(&device.join("mem_info_vram_used")).unwrap_or(0.0);
    let memory_total_mb = total_b / (1024.0 * 1024.0);
    let memory_used_mb = used_b / (1024.0 * 1024.0);
    // hwmon sensors
    let (mut temperature_c, mut power_w, mut fan_percent) = (0.0, 0.0, 0.0);
    if let Some(hw) = find_hwmon(device) {
        temperature_c = hw.temp_c();
        power_w = hw.power_w();
        fan_percent = hw.fan_percent();
    }
    // current sclk from pp_dpm_sclk (line marked with *)
    let mut clock_mhz = 0.0;
    if let Ok(text) = fs::read_to_string(device.join("pp_dpm_sclk")) {
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('*') {
                // "* 0: 400Mhz ..." -> token 2 is "400Mhz"
                if let Some(mhz) = t
                    .split_whitespace()
                    .nth(2)
                    .and_then(|s| s.trim_end_matches("Mhz").parse::<f64>().ok())
                {
                    clock_mhz = mhz;
                }
                break;
            }
        }
    }
    GpuMetrics {
        usage_percent,
        memory_used_mb,
        memory_total_mb,
        temperature_c,
        power_w,
        clock_mhz,
        fan_percent,
        vram_clock_mhz: 0.0,
    }
}

/// Pick the "primary" GPU: prefer a discrete card (gpu_busy_percent or
/// larger VRAM), else the first device.
fn primary_gpu() -> Option<GpuMetrics> {
    let devs = gpu_devices();
    if devs.is_empty() {
        return None;
    }
    let mut best: Option<(u64, GpuMetrics)> = None;
    for d in &devs {
        let m = gpu_metrics_for(d);
        // score: has busy% = 2, vram MB, temp present = 1
        let score = (if m.usage_percent > 0.0 || device_has_busy(d) {
            2
        } else {
            0
        }) + m.memory_total_mb as u64 / 1024
            + if m.temperature_c > 0.0 { 1 } else { 0 };
        if best.as_ref().map(|(s, _)| score > *s).unwrap_or(true) {
            best = Some((score, m));
        }
    }
    best.map(|(_, m)| m)
}

fn device_has_busy(device: &Path) -> bool {
    device.join("gpu_busy_percent").exists()
}

// ============================================================================
// PUBLIC API
// ============================================================================

/// Collect one sample. CPU usage/power use a ~100 ms jiffies/energy delta.
pub fn collect() -> Sample {
    let mut s = Sample {
        ram: ram_metrics(),
        ..Default::default()
    };

    // CPU delta over a short window (also yields RAPL power).
    let j0 = cpu_jiffies();
    let e0 = rapl_energy_uj();
    std::thread::sleep(Duration::from_millis(100));
    let j1 = cpu_jiffies();
    let e1 = rapl_energy_uj();
    if let (Some((b0, t0)), Some((b1, t1))) = (j0, j1) {
        let dt = t1.saturating_sub(t0);
        if dt > 0 {
            s.cpu.usage_percent = (b1.saturating_sub(b0)) as f64 / dt as f64 * 100.0;
        }
    }
    if let (Some(a), Some(b)) = (e0, e1) {
        if b > a {
            // microjoules over ~0.1 s -> W = dE/dt
            s.cpu.power_w = (b - a) as f64 / 1_000_000.0 / 0.1;
        }
    }
    s.cpu.frequency_mhz = cpu_frequency_mhz();
    s.cpu.temperature_c = cpu_temperature_c();

    if let Some(g) = primary_gpu() {
        s.gpu = g;
    }
    s
}

/// Collect samples forever on `interval`, invoking `f` per sample.
pub fn watch(interval: Duration, mut f: impl FnMut(&Sample)) -> ! {
    loop {
        let s = collect();
        f(&s);
        std::thread::sleep(interval);
    }
}

/// Render a sample as overlay text lines (label: value).
pub fn render(sample: &Sample) -> Vec<(String, String)> {
    vec![
        ("FPS".into(), "n/a".into()),
        ("CPU".into(), format!("{:.0}%", sample.cpu.usage_percent)),
        (
            "CPU Freq".into(),
            format!("{:.0}MHz", sample.cpu.frequency_mhz),
        ),
        (
            "CPU Temp".into(),
            format!("{:.0}°C", sample.cpu.temperature_c),
        ),
        ("CPU Power".into(), format!("{:.1}W", sample.cpu.power_w)),
        ("GPU".into(), format!("{:.0}%", sample.gpu.usage_percent)),
        (
            "GPU Temp".into(),
            format!("{:.0}°C", sample.gpu.temperature_c),
        ),
        ("GPU Power".into(), format!("{:.1}W", sample.gpu.power_w)),
        (
            "GPU Clock".into(),
            format!("{:.0}MHz", sample.gpu.clock_mhz),
        ),
        (
            "VRAM".into(),
            format!(
                "{:.0}/{:.0}MB",
                sample.gpu.memory_used_mb, sample.gpu.memory_total_mb
            ),
        ),
        ("RAM".into(), format!("{:.0}%", sample.ram.usage_percent())),
        (
            "Swap".into(),
            format!(
                "{:.0}/{:.0}MB",
                sample.ram.swap_used_mb, sample.ram.swap_total_mb
            ),
        ),
    ]
}

/// Wall-clock helper for tests/benchmarks.
#[allow(dead_code)]
fn _instant() -> Instant {
    Instant::now()
}
