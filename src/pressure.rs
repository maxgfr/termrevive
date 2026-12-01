//! Whether the Mac is struggling: memory pressure as the kernel grades it, and
//! the load average against the number of cores. A Mac short of memory may
//! kill processes or freeze until a forced reboot, so the agent saves as soon
//! as that starts rather than up to an interval later. Everything is read
//! through sysctl, with no process spawned: sampling every 30 s must cost next
//! to nothing, above all on a machine that is already struggling.

use std::ffi::CStr;
use std::fmt;

/// `kern.memorystatus_vm_pressure_level`, in order of gravity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Normal,
    Warn,
    Critical,
}

impl Level {
    /// The kernel reports 1, 2 or 4. Anything else reads as normal: an
    /// unknown value must not set off saves.
    fn from_kernel(v: i32) -> Level {
        match v {
            4 => Level::Critical,
            2 => Level::Warn,
            _ => Level::Normal,
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Level::Normal => "normal",
            Level::Warn => "warn",
            Level::Critical => "critical",
        })
    }
}

/// One reading.
#[derive(Debug, Clone, PartialEq)]
pub struct Load {
    pub pressure: Level,
    /// Load average over the last minute.
    pub load1: f64,
    pub ncpu: usize,
}

/// A load this many times the core count means the Mac is struggling: work
/// queues up faster than it is done.
const OVERLOAD: f64 = 2.0;

/// The current reading, or `None` when the kernel would not tell (the agent
/// then never saves on pressure).
pub fn sample() -> Option<Load> {
    let pressure = Level::from_kernel(sysctl_i32(c"kern.memorystatus_vm_pressure_level")?);
    let mut avg = [0f64; 1];
    // SAFETY: `avg` has room for the one value asked for.
    if unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) } < 1 {
        return None;
    }
    let ncpu = sysctl_i32(c"hw.ncpu")
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))?;
    Some(Load {
        pressure,
        load1: avg[0],
        ncpu,
    })
}

fn sysctl_i32(name: &CStr) -> Option<i32> {
    let mut v: i32 = 0;
    let mut len = size_of::<i32>();
    // SAFETY: `name` is NUL-terminated; `v` is a buffer of `len` bytes.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut v).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0 && len == size_of::<i32>()).then_some(v)
}

/// Why the Mac started struggling between `prev` and `now`, if it did: memory
/// pressure went up a level, or the load crossed twice the core count. Only
/// the change counts, not the state: a Mac that stays under pressure is not
/// saved on every reading. Without a previous reading (the agent just
/// started), nothing has changed yet.
pub fn struggling(prev: Option<&Load>, now: &Load) -> Option<String> {
    let prev = prev?;
    if now.pressure > prev.pressure {
        return Some(format!("memory pressure: {}", now.pressure));
    }
    let limit = OVERLOAD * now.ncpu as f64;
    (prev.load1 < limit && now.load1 >= limit)
        .then(|| format!("load {:.1} on {} cores", now.load1, now.ncpu))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(pressure: Level, load1: f64) -> Load {
        Load {
            pressure,
            load1,
            ncpu: 10,
        }
    }

    #[test]
    fn pressure_going_up_is_struggling() {
        use Level::*;
        let at = |p| load(p, 1.0);
        assert_eq!(struggling(None, &at(Critical)), None, "first reading");
        for (from, to, why) in [
            (Normal, Warn, "memory pressure: warn"),
            (Warn, Critical, "memory pressure: critical"),
            (Normal, Critical, "memory pressure: critical"),
        ] {
            assert_eq!(struggling(Some(&at(from)), &at(to)).as_deref(), Some(why));
        }
        for (from, to) in [
            (Warn, Warn),
            (Critical, Critical),
            (Critical, Warn),
            (Warn, Normal),
        ] {
            assert_eq!(struggling(Some(&at(from)), &at(to)), None, "{from} → {to}");
        }
    }

    #[test]
    fn load_crossing_twice_the_cores_is_struggling() {
        let at = |l| load(Level::Normal, l);
        assert_eq!(
            struggling(Some(&at(12.0)), &at(21.34)).as_deref(),
            Some("load 21.3 on 10 cores")
        );
        assert!(
            struggling(Some(&at(19.9)), &at(20.0)).is_some(),
            "at the limit"
        );
        assert_eq!(
            struggling(Some(&at(20.0)), &at(30.0)),
            None,
            "already above"
        );
        assert_eq!(struggling(Some(&at(25.0)), &at(12.0)), None, "going down");
        assert_eq!(struggling(None, &at(40.0)), None);
    }

    #[test]
    fn unknown_kernel_levels_read_as_normal() {
        assert_eq!(Level::from_kernel(1), Level::Normal);
        assert_eq!(Level::from_kernel(2), Level::Warn);
        assert_eq!(Level::from_kernel(4), Level::Critical);
        assert_eq!(Level::from_kernel(0), Level::Normal);
        assert_eq!(Level::from_kernel(3), Level::Normal);
    }

    #[test]
    fn this_mac_can_be_sampled() {
        let l = sample().expect("sysctl readable as a normal user");
        assert!(l.ncpu > 0);
        assert!(l.load1 >= 0.0);
    }
}
