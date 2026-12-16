//! One-second device-wide GPU and process resource sampler.
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    process::Command,
    sync::mpsc::{self, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize)]
pub struct Aggregate {
    pub avg: f64,
    pub peak: f64,
    pub n: usize,
}
#[derive(Debug, Clone, Default, Serialize)]
pub struct MetricsSummary {
    pub metrics: BTreeMap<String, Aggregate>,
    pub samples: Vec<BTreeMap<String, f64>>,
}

/// Parse numerical entries from IOAccelerator's PerformanceStatistics dictionary.
pub fn parse_ioreg(text: &str) -> BTreeMap<String, i64> {
    let mut values = BTreeMap::new();
    let Some((_, tail)) = text.split_once("\"PerformanceStatistics\" = {") else {
        return values;
    };
    let Some((inner, _)) = tail.split_once('}') else {
        return values;
    };
    for item in inner.split(',') {
        if let Some((key, value)) = item.split_once('=') {
            if let Ok(n) = value.trim().parse() {
                values.insert(key.trim().trim_matches('"').to_string(), n);
            }
        }
    }
    values
}
#[cfg(target_os = "macos")]
#[link(name = "proc")]
extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::ffi::c_void) -> i32;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}
#[cfg(target_os = "macos")]
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
fn timebase() -> Option<(u32, u32)> {
    let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
    if unsafe { mach_timebase_info(&mut info) } == 0 && info.numer != 0 && info.denom != 0 {
        Some((info.numer, info.denom))
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
fn timebase() -> Option<(u32, u32)> {
    None
}

fn cpu_percent(ticks: u64, elapsed_seconds: f64, numer: u32, denom: u32) -> f64 {
    ticks as f64 * numer as f64 / denom as f64 / 1e9 / elapsed_seconds * 100.0
}

#[cfg(target_os = "macos")]
fn usage(pid: i32) -> Option<(u64, u64)> {
    let mut buf = [0u64; 64];
    if unsafe { proc_pid_rusage(pid, 0, buf.as_mut_ptr().cast()) } == 0 {
        Some((buf[2] + buf[3], buf[9]))
    } else {
        None
    }
}
#[cfg(not(target_os = "macos"))]
fn usage(_: i32) -> Option<(u64, u64)> {
    None
}

fn sample(
    server_pid: Option<u32>,
    start: Instant,
    previous: &mut BTreeMap<u32, (u64, Instant)>,
    timebase: Option<(u32, u32)>,
) -> BTreeMap<String, f64> {
    let mut row = BTreeMap::new();
    row.insert("t".into(), start.elapsed().as_secs_f64());
    if let Ok(out) = Command::new("ps").args(["-axo", "pid=,ppid="]).output() {
        let text = String::from_utf8_lossy(&out.stdout);
        let processes: Vec<(u32, u32)> = text
            .lines()
            .filter_map(|s| {
                let mut p = s.split_whitespace();
                Some((p.next()?.parse().ok()?, p.next()?.parse().ok()?))
            })
            .collect();
        let me = std::process::id();
        let now = Instant::now();
        let mut read_usage = |pid: u32| {
            usage(pid as i32).map(|(cpu, bytes)| {
                let pct = previous.insert(pid, (cpu, now)).and_then(|(old, time)| {
                    let (numer, denom) = timebase?;
                    cpu.checked_sub(old).map(|delta| {
                        cpu_percent(delta, now.duration_since(time).as_secs_f64(), numer, denom)
                    })
                });
                (pct, bytes)
            })
        };
        if let Some((cpu, bytes)) = read_usage(me) {
            if let Some(cpu) = cpu {
                row.insert("client_cpu_pct".into(), cpu);
            }
            row.insert("client_footprint_mb".into(), bytes as f64 / 1048576.0);
        }
        if let Some(root) = server_pid {
            let mut ids = HashSet::from([root]);
            loop {
                let old = ids.len();
                for (pid, parent) in &processes {
                    if ids.contains(parent) {
                        ids.insert(*pid);
                    }
                }
                if ids.len() == old {
                    break;
                }
            }
            let found: Vec<_> = processes
                .iter()
                .filter(|(pid, _)| ids.contains(pid))
                .collect();
            if !found.is_empty() {
                let usage: Vec<_> = found
                    .iter()
                    .filter_map(|(pid, _)| read_usage(*pid))
                    .collect();
                let cpu: Vec<_> = usage.iter().filter_map(|(cpu, _)| *cpu).collect();
                if !cpu.is_empty() {
                    row.insert("server_cpu_pct".into(), cpu.iter().sum());
                }
                let footprints: Vec<_> = usage.iter().map(|(_, bytes)| *bytes).collect();
                if !footprints.is_empty() {
                    row.insert(
                        "server_footprint_mb".into(),
                        footprints.iter().sum::<u64>() as f64 / 1048576.0,
                    );
                }
            }
        }
    }
    if let Ok(out) = Command::new("ioreg")
        .args(["-r", "-d", "1", "-c", "IOAccelerator", "-w0"])
        .output()
    {
        let stats = parse_ioreg(&String::from_utf8_lossy(&out.stdout));
        for (source, name, scale) in [
            ("Device Utilization %", "gpu_device_wide_util_pct", 1.0),
            (
                "Renderer Utilization %",
                "gpu_device_wide_renderer_pct",
                1.0,
            ),
            ("Tiler Utilization %", "gpu_device_wide_tiler_pct", 1.0),
            (
                "In use system memory",
                "gpu_device_wide_in_use_system_mem_mb",
                1048576.0,
            ),
        ] {
            if let Some(value) = stats.get(source) {
                row.insert(name.into(), *value as f64 / scale);
            }
        }
    }
    row
}
fn summarize(samples: Vec<BTreeMap<String, f64>>) -> MetricsSummary {
    let mut all = BTreeMap::<String, Vec<f64>>::new();
    for row in &samples {
        for (key, value) in row {
            if key != "t" {
                all.entry(key.clone()).or_default().push(*value);
            }
        }
    }
    let metrics = all
        .into_iter()
        .map(|(k, v)| {
            let n = v.len();
            let avg = v.iter().sum::<f64>() / n as f64;
            let peak = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (k, Aggregate { avg, peak, n })
        })
        .collect();
    MetricsSummary { metrics, samples }
}
pub struct Sampler {
    stop: Sender<()>,
    thread: JoinHandle<MetricsSummary>,
}
impl Sampler {
    pub fn start(server_pid: Option<u32>) -> Self {
        let (stop, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let start = Instant::now();
            let mut samples = Vec::new();
            let mut previous = BTreeMap::new();
            let timebase = timebase();
            loop {
                samples.push(sample(server_pid, start, &mut previous, timebase));
                if !matches!(
                    rx.recv_timeout(Duration::from_secs(1)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
            summarize(samples)
        });
        Self { stop, thread }
    }
    pub fn finish(self) -> MetricsSummary {
        let _ = self.stop.send(());
        self.thread.join().unwrap_or_default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_time_uses_mach_timebase() {
        // 24 million ticks at 125/3 ns per tick is one CPU second.
        assert!((cpu_percent(24_000_000, 1.0, 125, 3) - 100.0).abs() < 1e-9);
        assert!((cpu_percent(24_000_000, 2.0, 125, 3) - 50.0).abs() < 1e-9);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "starts a CPU-intensive child process for live verification"]
    fn busy_child_matches_ps() {
        use std::{
            io::{BufRead, BufReader},
            process::Stdio,
        };
        let mut parent = Command::new("sh")
            .args(["-c", "yes >/dev/null & child=$!; echo $child; wait $child"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let child: u32 = line.trim().parse().unwrap();
        let root = parent.id();
        let sampler = Sampler::start(Some(root));
        thread::sleep(Duration::from_millis(3500));
        let ps = Command::new("ps")
            .args(["-o", "pid=,ppid=,%cpu=", "-p", &format!("{root},{child}")])
            .output()
            .unwrap();
        let summary = sampler.finish();
        let _ = Command::new("kill")
            .args(["-TERM", &child.to_string()])
            .status();
        let _ = parent.wait();
        let metric = summary
            .metrics
            .get("server_cpu_pct")
            .expect("server CPU samples");
        println!(
            "mach timebase: {:?}; parent={root} child={child}",
            timebase()
        );
        println!(
            "ps -o pid,ppid,%cpu:\n{}",
            String::from_utf8_lossy(&ps.stdout)
        );
        println!(
            "server_cpu_pct avg={:.2} peak={:.2} n={}",
            metric.avg, metric.peak, metric.n
        );
        assert!(
            metric.avg > 25.0,
            "busy child must contribute to parent tree"
        );
    }

    #[test]
    fn captured_ioreg_sample() {
        let text = r#"    | |   \"PerformanceStatistics\" = {\"In use system memory (driver)\"=0,\"Alloc system memory\"=46105362432,\"Tiler Utilization %\"=20,\"Renderer Utilization %\"=20,\"Device Utilization %\"=20,\"In use system memory\"=388890624}"#.replace("\\\"","\"");
        let values = parse_ioreg(&text);
        assert_eq!(values.get("Device Utilization %"), Some(&20));
        assert_eq!(values.get("In use system memory"), Some(&388890624));
    }
}
