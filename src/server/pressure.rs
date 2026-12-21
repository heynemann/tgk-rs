//! OS pressure counters, sampled on the 2 s tick and turned into per-run stall shares.
//!
//! Linux: PSI cumulative stall totals (`/proc/pressure/*`) and the OOM-kill counter
//! (`/proc/vmstat`). macOS: the kernel memory-pressure level. Anything the platform
//! lacks stays `None`, meaning unknown rather than "no pressure".

/// Cumulative counters at one instant. All totals only grow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pressure {
    pub cpu_some_us: Option<u64>,
    pub mem_some_us: Option<u64>,
    pub mem_full_us: Option<u64>,
    pub io_full_us: Option<u64>,
    pub oom_kills: Option<u64>,
    /// macOS `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warning, 4 critical.
    pub mem_level: Option<u8>,
}

/// Percent of wall time stalled over an interval, plus OOM kills in it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stalls {
    pub cpu_some: Option<f64>,
    pub mem_some: Option<f64>,
    pub mem_full: Option<f64>,
    pub io_full: Option<f64>,
    pub oom_kills: Option<u64>,
}

impl Pressure {
    pub fn read() -> Self {
        let (cpu_some_us, _) = os::psi("cpu");
        let (mem_some_us, mem_full_us) = os::psi("memory");
        let (_, io_full_us) = os::psi("io");
        Pressure {
            cpu_some_us,
            mem_some_us,
            mem_full_us,
            io_full_us,
            oom_kills: os::oom_kills(),
            mem_level: os::mem_level(),
        }
    }

    /// Stalls between `start` and `self`, which were sampled `elapsed_ms` apart.
    pub fn since(&self, start: &Pressure, elapsed_ms: u64) -> Stalls {
        let pct = |end: Option<u64>, begin: Option<u64>| {
            let stalled_us = end?.checked_sub(begin?)?;
            (elapsed_ms > 0).then(|| ratio(stalled_us, elapsed_ms.saturating_mul(10)))
        };
        Stalls {
            cpu_some: pct(self.cpu_some_us, start.cpu_some_us),
            mem_some: pct(self.mem_some_us, start.mem_some_us),
            mem_full: pct(self.mem_full_us, start.mem_full_us),
            io_full: pct(self.io_full_us, start.io_full_us),
            oom_kills: self
                .oom_kills
                .zip(start.oom_kills)
                .and_then(|(end, begin)| end.checked_sub(begin)),
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "stall times stay far below 2^52 µs"
)]
fn ratio(part: u64, whole: u64) -> f64 {
    part as f64 / whole as f64
}

#[cfg(target_os = "linux")]
mod os {
    pub fn psi(resource: &str) -> (Option<u64>, Option<u64>) {
        std::fs::read_to_string(format!("/proc/pressure/{resource}"))
            .map_or((None, None), |text| parse_psi(&text))
    }

    pub fn oom_kills() -> Option<u64> {
        let text = std::fs::read_to_string("/proc/vmstat").ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("oom_kill "))
            .and_then(|n| n.trim().parse().ok())
    }

    pub fn mem_level() -> Option<u8> {
        None
    }

    /// `some …total=N` and `full …total=N` from a PSI file.
    pub fn parse_psi(text: &str) -> (Option<u64>, Option<u64>) {
        let total = |kind: &str| {
            text.lines()
                .find(|l| l.starts_with(kind))?
                .split_whitespace()
                .find_map(|f| f.strip_prefix("total="))?
                .parse()
                .ok()
        };
        (total("some "), total("full "))
    }
}

#[cfg(target_os = "macos")]
mod os {
    pub fn psi(_resource: &str) -> (Option<u64>, Option<u64>) {
        (None, None)
    }

    pub fn oom_kills() -> Option<u64> {
        None
    }

    pub fn mem_level() -> Option<u8> {
        let mut level: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>();
        // SAFETY: the name is NUL-terminated and `level`/`len` are valid for writes of
        // `len` bytes, the size the kernel reports for this integer sysctl.
        let r = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&raw mut level).cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if r == 0 {
            u8::try_from(level).ok()
        } else {
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod os {
    pub fn psi(_resource: &str) -> (Option<u64>, Option<u64>) {
        (None, None)
    }

    pub fn oom_kills() -> Option<u64> {
        None
    }

    pub fn mem_level() -> Option<u8> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::Pressure;

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_psi_totals_with_and_without_full_line() {
        let mem = "some avg10=0.00 avg60=0.12 avg300=0.05 total=123456\n\
                   full avg10=0.00 avg60=0.01 avg300=0.00 total=789\n";
        assert_eq!(super::os::parse_psi(mem), (Some(123_456), Some(789)));
        let old_cpu = "some avg10=1.00 avg60=0.50 avg300=0.10 total=42\n";
        assert_eq!(super::os::parse_psi(old_cpu), (Some(42), None));
    }

    #[test]
    fn stall_share_is_percent_of_elapsed_and_unknown_stays_unknown() {
        let start = Pressure {
            mem_full_us: Some(1_000_000),
            oom_kills: Some(3),
            ..Pressure::default()
        };
        let end = Pressure {
            mem_full_us: Some(1_500_000),
            oom_kills: Some(4),
            ..Pressure::default()
        };
        let s = end.since(&start, 5_000);
        assert_eq!(s.mem_full, Some(10.0));
        assert_eq!(s.oom_kills, Some(1));
        assert_eq!(s.cpu_some, None);
        assert_eq!(end.since(&start, 0).mem_full, None);
    }
}
