// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! mangohud — real-time performance overlay data source for SigmaOS.
//!
//! Usage:
//!   mangohud sample [--once]         Collect one sample, print metrics
//!   mangohud watch [--interval MS]   Loop samples (default 1000 ms)
//!   mangohud gpu                     GPU metrics only
//!   mangohud cpu                     CPU metrics only
//!   mangohud ram                     RAM metrics only
//!
//! Data comes from /proc/stat, /proc/meminfo, /proc/cpuinfo,
//! /sys/class/drm/cardN/device, hwmon, powercap (RAPL), cpufreq, and
//! /sys/class/thermal — no external tools required.

use mangohud::collect::{self, Sample};
use std::process::ExitCode;
use std::time::Duration;

fn print_sample(s: &Sample) {
    for (label, value) in collect::render(s) {
        println!("{label:<10} {value}");
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("sample");

    match cmd {
        "sample" => {
            let s = collect::collect();
            print_sample(&s);
            ExitCode::SUCCESS
        }
        "watch" => {
            let ms: u64 = args
                .iter()
                .position(|a| a == "--interval")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| s.parse().ok())
                .unwrap_or(1000);
            let interval = Duration::from_millis(ms);
            let mut last: Option<Sample> = None;
            loop {
                let s = collect::collect();
                // crude screen clear
                print!("\x1b[2J\x1b[H");
                println!("mangohud — {} ms interval (ctrl-c to quit)\n", ms);
                if let Some(prev) = &last {
                    // frametime from wall delta is meaningless here; FPS
                    // comes from the game's update_frame API, not us.
                    let _ = prev;
                }
                print_sample(&s);
                last = Some(s);
                std::thread::sleep(interval);
            }
        }
        "gpu" => {
            let s = collect::collect();
            println!("usage:      {:.1}%", s.gpu.usage_percent);
            println!(
                "vram:       {:.0}/{:.0} MB",
                s.gpu.memory_used_mb, s.gpu.memory_total_mb
            );
            println!("temp:       {:.1} °C", s.gpu.temperature_c);
            println!("power:      {:.1} W", s.gpu.power_w);
            println!("clock:      {:.0} MHz", s.gpu.clock_mhz);
            println!("fan:        {:.0} %", s.gpu.fan_percent);
            ExitCode::SUCCESS
        }
        "cpu" => {
            let s = collect::collect();
            println!("usage:      {:.1}%", s.cpu.usage_percent);
            println!("freq:       {:.0} MHz", s.cpu.frequency_mhz);
            println!("temp:       {:.1} °C", s.cpu.temperature_c);
            println!("power:      {:.1} W", s.cpu.power_w);
            ExitCode::SUCCESS
        }
        "ram" => {
            let s = collect::collect();
            println!(
                "ram:        {:.0}/{:.0} MB ({:.1}%)",
                s.ram.used_mb,
                s.ram.total_mb,
                s.ram.usage_percent()
            );
            println!(
                "swap:       {:.0}/{:.0} MB",
                s.ram.swap_used_mb, s.ram.swap_total_mb
            );
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage: mangohud sample|watch|gpu|cpu|ram [--interval MS]");
            ExitCode::FAILURE
        }
    }
}
