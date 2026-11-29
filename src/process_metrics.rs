//! The OTel process metrics (semantic conventions `process.*`), read from `/proc/self` at
//! collection time by observable instruments on the global meter (Logfire's provider, which
//! neon's reader is attached to). Linux only: where `/proc/self/stat` can't be read (macOS in
//! development) nothing is registered. The same file is in pasters and basegame; keep them
//! the same.

use std::sync::OnceLock;
use std::time::Instant;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{ObservableCounter, ObservableGauge, ObservableUpDownCounter};

/// `/proc/<pid>/stat` counts CPU time in clock ticks of `USER_HZ`, which Linux fixes at 100
/// for everything it reports to user space (whatever the kernel's own `HZ`).
const TICKS_PER_SECOND: f64 = 100.0;

/// What one look at `/proc/self` gives.
#[derive(Debug, Default, PartialEq)]
struct Sample {
    /// `VmRSS`, bytes.
    rss: u64,
    /// `VmSize`, bytes.
    virtual_size: u64,
    threads: u64,
    /// `utime` and `stime`, seconds.
    user_seconds: f64,
    system_seconds: f64,
}

/// `utime` and `stime` (fields 14 and 15) from `/proc/self/stat`, in seconds. The command
/// name (field 2) is in parentheses and may itself hold spaces or `)`, so fields are counted
/// from the last `)`.
fn parse_stat(stat: &str) -> Option<(f64, f64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    // after the name, field 3 (state) is the first: utime is the 12th from here
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some((
        utime as f64 / TICKS_PER_SECOND,
        stime as f64 / TICKS_PER_SECOND,
    ))
}

/// `VmRSS` and `VmSize` (in bytes) and `Threads` from `/proc/self/status`.
fn parse_status(status: &str) -> Option<(u64, u64, u64)> {
    let field = |name: &str| -> Option<u64> {
        let line = status.lines().find(|l| l.starts_with(name))?;
        let mut words = line[name.len()..].split_whitespace();
        let n: u64 = words.next()?.parse().ok()?;
        Some(match words.next() {
            Some("kB") => n * 1024,
            _ => n,
        })
    };
    Some((field("VmRSS:")?, field("VmSize:")?, field("Threads:")?))
}

fn sample() -> Option<Sample> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let (user_seconds, system_seconds) = parse_stat(&stat)?;
    let (rss, virtual_size, threads) = parse_status(&status)?;
    Some(Sample {
        rss,
        virtual_size,
        threads,
        user_seconds,
        system_seconds,
    })
}

fn open_fds() -> Option<u64> {
    Some(std::fs::read_dir("/proc/self/fd").ok()?.count() as u64)
}

/// The instruments, kept for the life of the process.
#[allow(dead_code)]
struct Handles {
    rss: ObservableUpDownCounter<i64>,
    virtual_size: ObservableUpDownCounter<i64>,
    cpu: ObservableCounter<f64>,
    threads: ObservableUpDownCounter<i64>,
    fds: ObservableUpDownCounter<i64>,
    uptime: ObservableGauge<f64>,
}

static HANDLES: OnceLock<Handles> = OnceLock::new();

/// Registers the process metrics. Call once, after Logfire is configured (before that the
/// global meter is a no-op and they'd go nowhere). Does nothing off Linux.
pub fn register() {
    if sample().is_none() || HANDLES.get().is_some() {
        return;
    }
    // close enough to the process's start: this runs during startup
    let started = Instant::now();
    let meter = opentelemetry::global::meter("process");
    let gauge = |pick: fn(&Sample) -> u64| {
        move |o: &dyn opentelemetry::metrics::AsyncInstrument<i64>| {
            if let Some(s) = sample() {
                o.observe(pick(&s) as i64, &[]);
            }
        }
    };
    let handles = Handles {
        rss: meter
            .i64_observable_up_down_counter("process.memory.usage")
            .with_unit("By")
            .with_description("The amount of physical memory in use.")
            .with_callback(gauge(|s| s.rss))
            .build(),
        virtual_size: meter
            .i64_observable_up_down_counter("process.memory.virtual")
            .with_unit("By")
            .with_description("The amount of committed virtual memory.")
            .with_callback(gauge(|s| s.virtual_size))
            .build(),
        cpu: meter
            .f64_observable_counter("process.cpu.time")
            .with_unit("s")
            .with_description("Total CPU seconds broken down by different CPU modes.")
            .with_callback(|o| {
                if let Some(s) = sample() {
                    o.observe(s.user_seconds, &[KeyValue::new("cpu.mode", "user")]);
                    o.observe(s.system_seconds, &[KeyValue::new("cpu.mode", "system")]);
                }
            })
            .build(),
        threads: meter
            .i64_observable_up_down_counter("process.thread.count")
            .with_unit("{thread}")
            .with_description("Process threads count.")
            .with_callback(gauge(|s| s.threads))
            .build(),
        fds: meter
            .i64_observable_up_down_counter("process.open_file_descriptor.count")
            .with_unit("{file_descriptor}")
            .with_description("Number of file descriptors in use by the process.")
            .with_callback(|o| {
                if let Some(n) = open_fds() {
                    o.observe(n as i64, &[]);
                }
            })
            .build(),
        uptime: meter
            .f64_observable_gauge("process.uptime")
            .with_unit("s")
            .with_description("The time the process has been running.")
            .with_callback(move |o| o.observe(started.elapsed().as_secs_f64(), &[]))
            .build(),
    };
    let _ = HANDLES.set(handles);
}

#[cfg(test)]
mod tests {
    use super::*;

    // captured from a running process (pid, comm with a space and a paren in it)
    const STAT: &str = "4242 (tokio-rt (w) 1) S 1 4242 4242 0 -1 4194560 12345 0 3 0 \
        1234 567 0 0 20 0 9 0 3141592 1073741824 8192 18446744073709551615 1 1 0 0 0 0 0 \
        4096 17922 0 0 0 17 3 0 0 0 0 0\n";
    const STATUS: &str = "Name:\tpasters\nUmask:\t0022\nState:\tS (sleeping)\nTgid:\t4242\n\
        Pid:\t4242\nVmPeak:\t 1100000 kB\nVmSize:\t 1048576 kB\nVmLck:\t       0 kB\n\
        VmHWM:\t   40000 kB\nVmRSS:\t   32768 kB\nRssAnon:\t   20000 kB\nThreads:\t9\n\
        voluntary_ctxt_switches:\t100\n";

    #[test]
    fn stat_cpu_seconds() {
        assert_eq!(parse_stat(STAT), Some((12.34, 5.67)));
    }

    #[test]
    fn status_memory_and_threads() {
        assert_eq!(
            parse_status(STATUS),
            Some((32768 * 1024, 1048576 * 1024, 9))
        );
    }

    #[test]
    fn garbage_is_none() {
        assert_eq!(parse_stat("4242 (x) S 1 2"), None);
        assert_eq!(parse_stat("no parens at all"), None);
        assert_eq!(parse_status("Name:\tx\nVmRSS:\t12 kB\n"), None);
    }

    #[test]
    fn register_is_safe_anywhere() {
        // a no-op meter in tests; on Linux it registers, elsewhere it doesn't
        register();
        register();
        assert_eq!(HANDLES.get().is_some(), sample().is_some());
    }
}
