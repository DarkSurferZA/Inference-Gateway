//! System resource sampling for the TUI dashboard (CPU per core, RAM, GPU
//! temp/utilisation/VRAM).
//!
//! Linux: /proc/stat, /proc/meminfo, NVIDIA via nvidia-smi, AMD via sysfs.
//! Windows: kernel32!GetSystemTimes / GlobalMemoryStatusEx, plus
//! ntdll!NtQuerySystemInformation (SystemProcessorPerformanceInformation) for
//! per-core CPU when available; GPU via nvidia-smi.
//! Any unavailable source is reported as None and rendered as "n/a".

use crate::engine::run_command_capture;
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct GpuStat {
    pub name: String,
    pub temp_c: Option<f64>,
    pub util_pct: Option<f64>,
    pub vram_used_mib: Option<f64>,
    pub vram_total_mib: Option<f64>,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub cpu_available: bool,
    pub cpu_total_pct: f64,
    pub cores: Vec<f64>,
    pub mem_total_mib: u64,
    pub mem_avail_mib: u64,
    pub gpus: Vec<GpuStat>,
}

pub struct Sampler {
    prev_cpu: CpuPrev,
    last_gpu_probe: Option<Instant>,
    gpu_cache: Vec<GpuStat>,
    gpu_next_probe_allowed: Instant,
}

impl Sampler {
    pub fn new() -> Sampler {
        Sampler {
            prev_cpu: CpuPrev::first(),
            last_gpu_probe: None,
            gpu_cache: Vec::new(),
            gpu_next_probe_allowed: Instant::now(),
        }
    }

    pub fn sample(&mut self) -> Snapshot {
        let (cpu_available, total, cores) = cpu_percent(&mut self.prev_cpu);
        let (mem_total, mem_avail) = memory();
        // GPU probes shell out to nvidia-smi: at most every 2 s, and a failed
        // probe is not retried for 30 s.
        let due = self.last_gpu_probe.map(|t| t.elapsed() >= Duration::from_secs(2)).unwrap_or(true);
        if due && Instant::now() >= self.gpu_next_probe_allowed {
            match gpu_stats() {
                Some(g) => {
                    self.gpu_cache = g;
                    self.last_gpu_probe = Some(Instant::now());
                }
                None => {
                    self.last_gpu_probe = Some(Instant::now());
                    self.gpu_next_probe_allowed = Instant::now() + Duration::from_secs(30);
                }
            }
        }
        Snapshot {
            cpu_available,
            cpu_total_pct: total,
            cores,
            mem_total_mib: mem_total,
            mem_avail_mib: mem_avail,
            gpus: self.gpu_cache.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// NVIDIA (both platforms) via nvidia-smi; AMD on Linux via sysfs
// ---------------------------------------------------------------------------

fn gpu_stats() -> Option<Vec<GpuStat>> {
    let argv = vec![
        "nvidia-smi".to_string(),
        "--query-gpu=name,temperature.gpu,utilization.gpu,memory.used,memory.total".to_string(),
        "--format=csv,noheader,nounits".to_string(),
    ];
    if let Ok((_code, out, _err)) = run_command_capture(&argv, Duration::from_secs(3)) {
        let mut gpus = Vec::new();
        for line in out.lines() {
            let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
            if parts.len() < 5 {
                continue;
            }
            let num = |i: usize| parts.get(i).and_then(|s| s.parse::<f64>().ok());
            gpus.push(GpuStat {
                name: parts[0].to_string(),
                temp_c: num(1),
                util_pct: num(2),
                vram_used_mib: num(3),
                vram_total_mib: num(4),
            });
        }
        if !gpus.is_empty() {
            return Some(gpus);
        }
    }
    gpu_stats_fallback()
}

// ---------------------------------------------------------------------------
// Linux implementation
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn gpu_stats_fallback() -> Option<Vec<GpuStat>> {
    use std::fs;
    let drm = std::path::Path::new("/sys/class/drm");
    let rd = fs::read_dir(drm).ok()?;
    let mut gpus = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev = drm.join(&name).join("device");
        let read_trim = |p: &std::path::Path| fs::read_to_string(p).ok().map(|s| s.trim().to_string());
        let Some(busy) = read_trim(&dev.join("gpu_busy_percent")) else { continue };
        let Ok(busy) = busy.parse::<f64>() else { continue };
        let vram_used = read_trim(&dev.join("mem_info_vram_used")).and_then(|s| s.parse::<f64>().ok());
        let vram_total = read_trim(&dev.join("mem_info_vram_total")).and_then(|s| s.parse::<f64>().ok());
        // Temperature: prefer the sensor labelled "edge" under device/hwmon.
        let mut temp = None;
        if let Ok(hwmons) = fs::read_dir(dev.join("hwmon")) {
            for h in hwmons.flatten() {
                if let Ok(inputs) = fs::read_dir(h.path()) {
                    for inp in inputs.flatten() {
                        let f = inp.file_name().to_string_lossy().to_string();
                        if !f.starts_with("temp") || !f.ends_with("_input") {
                            continue;
                        }
                        let label = fs::read_to_string(
                            inp.path().with_file_name(f.replace("_input", "_label")),
                        )
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                        if let Ok(v) = fs::read_to_string(inp.path()) {
                            if let Ok(v) = v.trim().parse::<f64>() {
                                let v = v / 1000.0;
                                if label == "edge" {
                                    temp = Some(v);
                                    break;
                                }
                                temp.get_or_insert(v);
                            }
                        }
                    }
                }
            }
        }
        gpus.push(GpuStat {
            name: format!("AMD GPU ({})", name),
            temp_c: temp,
            util_pct: Some(busy),
            vram_used_mib: vram_used.map(|b| b / 1048576.0),
            vram_total_mib: vram_total.map(|b| b / 1048576.0),
        });
    }
    if gpus.is_empty() {
        None
    } else {
        Some(gpus)
    }
}

#[cfg(not(unix))]
fn gpu_stats_fallback() -> Option<Vec<GpuStat>> {
    // No dependency-free AMD/Intel probe path on Windows; the panel shows "n/a".
    None
}

#[cfg(unix)]
struct CpuPrev {
    totals: Vec<u64>,
    idles: Vec<u64>,
}

#[cfg(unix)]
impl CpuPrev {
    fn first() -> CpuPrev {
        let (totals, idles) = read_proc_stat();
        CpuPrev { totals, idles }
    }
}

#[cfg(unix)]
fn read_proc_stat() -> (Vec<u64>, Vec<u64>) {
    let Ok(content) = std::fs::read_to_string("/proc/stat") else {
        return (Vec::new(), Vec::new());
    };
    let mut totals = Vec::new();
    let mut idles = Vec::new();
    for line in content.lines() {
        let Some(rest) = line.strip_prefix("cpu") else { continue };
        let mut fields = rest.split_whitespace();
        let mut total = 0u64;
        let mut idle = 0u64;
        let mut any = false;
        for (i, f) in fields.by_ref().enumerate() {
            let Ok(v) = f.parse::<u64>() else { break };
            total += v;
            if i == 3 || i == 4 {
                // idle + iowait
                idle += v;
            }
            any = true;
        }
        if any {
            totals.push(total);
            idles.push(idle);
        }
    }
    (totals, idles)
}

#[cfg(unix)]
fn cpu_percent(prev: &mut CpuPrev) -> (bool, f64, Vec<f64>) {
    let (totals, idles) = read_proc_stat();
    let available = !totals.is_empty();
    let mut out = Vec::new();
    for i in 0..totals.len() {
        let (Some(pt), Some(pi), Some(t), Some(idl)) = (
            prev.totals.get(i),
            prev.idles.get(i),
            totals.get(i),
            idles.get(i),
        ) else {
            out.push(0.0);
            continue;
        };
        let dt = t.saturating_sub(*pt) as f64;
        let di = idl.saturating_sub(*pi) as f64;
        let pct = if dt > 0.0 { ((dt - di) / dt) * 100.0 } else { 0.0 };
        out.push(pct.clamp(0.0, 100.0));
    }
    prev.totals = totals;
    prev.idles = idles;
    // out[0] is the aggregate "cpu" line; out[1..] are the actual cores.
    let total = out.first().copied().unwrap_or(0.0);
    let cores = if out.len() > 1 { out[1..].to_vec() } else { Vec::new() };
    (available, total, cores)
}

// ---------------------------------------------------------------------------
// Windows implementation
// ---------------------------------------------------------------------------

#[cfg(windows)]
struct CpuPrev {
    idle: Vec<i64>,
    busy: Vec<i64>,
    total: Option<(u64, u64, u64)>,
}

#[cfg(windows)]
impl CpuPrev {
    fn first() -> CpuPrev {
        let (idle, busy) = read_cpu_times();
        CpuPrev {
            idle,
            busy,
            total: read_total_times(),
        }
    }
}

#[cfg(windows)]
#[repr(C)]
struct SystemProcessorPerformanceInformation {
    idle_time: i64,
    kernel_time: i64,
    user_time: i64,
    dpc_time: i64,
    interrupt_time: i64,
    system_calls: u64,
    interrupts: u64,
    dpcs: u64,
}

#[cfg(windows)]
#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut core::ffi::c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

/// SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION. KernelTime includes IdleTime.
#[cfg(windows)]
const SPPI: u32 = 8;

#[cfg(windows)]
fn read_cpu_times() -> (Vec<i64>, Vec<i64>) {
    let mut idle = Vec::new();
    let mut busy = Vec::new();
    let item = std::mem::size_of::<SystemProcessorPerformanceInformation>() as u32;
    let mut size: usize = 16 * item as usize;
    for _ in 0..4 {
        let mut buf = vec![0u8; size];
        let mut retlen: u32 = 0;
        let status = unsafe {
            NtQuerySystemInformation(
                SPPI,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                size as u32,
                &mut retlen,
            )
        };
        if status == 0 {
            let n = retlen as usize / item as usize;
            if n == 0 {
                return (idle, busy);
            }
            for i in 0..n {
                let off = i * item as usize;
                if off + item as usize > buf.len() {
                    break;
                }
                let e: SystemProcessorPerformanceInformation = unsafe {
                    std::ptr::read_unaligned(buf[off..].as_ptr() as *const _)
                };
                idle.push(e.idle_time);
                busy.push((e.kernel_time - e.idle_time) + e.user_time);
            }
            return (idle, busy);
        }
        // STATUS_BUFFER_TOO_SMALL / -TOO_LARGE: grow with the suggested size.
        if retlen > 0 {
            size = (retlen as usize) + item as usize * 4;
        } else {
            size *= 2;
        }
    }
    (idle, busy)
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetSystemTimes(
        lp_idle_time: *mut u64,
        lp_kernel_time: *mut u64,
        lp_user_time: *mut u64,
    ) -> i32;
}

#[cfg(windows)]
fn read_total_times() -> Option<(u64, u64, u64)> {
    let mut idle = 0u64;
    let mut kernel = 0u64;
    let mut user = 0u64;
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        None
    } else {
        Some((idle, kernel, user))
    }
}

#[cfg(windows)]
fn cpu_percent(prev: &mut CpuPrev) -> (bool, f64, Vec<f64>) {
    // Aggregate CPU always uses GetSystemTimes when available. This keeps the
    // dashboard showing CPU even where per-processor NtQuerySystemInformation
    // fails (non-admin shells, restricted policies, VMs, ...).
    let total_now = read_total_times();
    let total_available = total_now.is_some() && prev.total.is_some();
    let total = if let (
        Some((idle, kernel, user)),
        Some((prev_idle, prev_kernel, prev_user)),
    ) = (total_now, prev.total)
    {
        let d_idle = idle.saturating_sub(prev_idle);
        let d_kernel = kernel.saturating_sub(prev_kernel);
        let d_user = user.saturating_sub(prev_user);
        // GetSystemTimes: kernel time includes idle time.
        let d_total = d_kernel.saturating_add(d_user);
        let busy = d_total.saturating_sub(d_idle);
        let pct = if d_total > 0 {
            (busy as f64 / d_total as f64) * 100.0
        } else {
            0.0
        };
        pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    prev.total = total_now;

    let (idle, busy) = read_cpu_times();
    let mut out = Vec::new();
    for i in 0..idle.len() {
        let (Some(pi), Some(pb), Some(idl), Some(b)) =
            (prev.idle.get(i), prev.busy.get(i), idle.get(i), busy.get(i))
        else {
            out.push(0.0);
            continue;
        };
        let d_idle = idl.saturating_sub(*pi) as f64;
        let d_busy = b.saturating_sub(*pb) as f64;
        let d_total = d_idle + d_busy;
        let pct = if d_total > 0.0 { (d_busy / d_total) * 100.0 } else { 0.0 };
        out.push(pct.clamp(0.0, 100.0));
    }
    prev.idle = idle.clone();
    prev.busy = busy.clone();
    if idle.is_empty() {
        return (total_available, total, Vec::new());
    }
    (total_available, total, out)
}

#[cfg(windows)]
#[repr(C)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_pagefile: u64,
    avail_pagefile: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_ext_virtual: u64,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GlobalMemoryStatusEx(lp_memory_status: *mut MemoryStatusEx) -> i32;
}

#[cfg(windows)]
fn memory() -> (u64, u64) {
    let mut m = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_pagefile: 0,
        avail_pagefile: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_ext_virtual: 0,
    };
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (0, 0);
    }
    let gib = |b: u64| b / 1048576;
    (gib(m.total_phys), gib(m.avail_phys))
}

#[cfg(unix)]
fn memory() -> (u64, u64) {
    let Ok(content) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut fields = std::collections::HashMap::new();
    for line in content.lines() {
        let mut it = line.split(':');
        if let (Some(k), Some(v)) = (it.next(), it.next()) {
            let kb: u64 = v
                .split_whitespace()
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            fields.insert(k.to_string(), kb);
        }
    }
    let get = |k: &str| *fields.get(k).unwrap_or(&0);
    let mib = |kb: u64| kb / 1024;
    let avail = if fields.contains_key("MemAvailable") {
        get("MemAvailable")
    } else {
        get("MemFree") + get("Buffers") + get("Cached")
    };
    (mib(get("MemTotal")), mib(avail))
}
