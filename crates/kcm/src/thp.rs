//! Transparent huge pages are off for this process.
//!
//! glibc backs a malloc arena heap with a 2 MiB huge page once it grows past a 2 MiB boundary, and
//! `Pss_Anon` then counts the whole page although the arena holds a few hundred KiB. A
//! single-threaded KCM ends up with the main heap plus the blocking-pool arena, so THP inflated
//! the idle footprint by 2-4 MiB (`AnonHugePages` 4096 of 6076 kB measured) and made it bimodal.

//!
//! This is only a memory optimisation, so failure (EPERM under seccomp, EINVAL on old kernels) is
//! returned for the caller to log once the tracing subscriber exists; it must never abort startup.

#[cfg(target_os = "linux")]
pub fn disable() -> Result<(), std::io::Error> {
    extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }
    const PR_SET_THP_DISABLE: i32 = 41;
    // SAFETY: prctl(PR_SET_THP_DISABLE) takes four integer arguments and touches no memory.
    let rc = unsafe { prctl(PR_SET_THP_DISABLE, 1usize, 0usize, 0usize, 0usize) };
    outcome(rc, std::io::Error::last_os_error())
}

#[cfg(not(target_os = "linux"))]
pub fn disable() -> Result<(), std::io::Error> {
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn outcome(rc: i32, err: std::io::Error) -> Result<(), std::io::Error> {
    if rc == 0 {
        Ok(())
    } else {
        Err(err)
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::outcome;

    /// A kernel or sandbox that refuses the prctl must yield an error to log, not a panic that
    /// stops the control plane from starting over a memory optimisation.
    #[test]
    fn prctl_failure_is_reported_not_panicked() {
        let err = outcome(-1, std::io::Error::from_raw_os_error(1)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(1));
        assert!(outcome(0, std::io::Error::from_raw_os_error(1)).is_ok());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    fn thp_enabled() -> Option<bool> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|l| l.starts_with("THP_enabled:"))?;
        Some(line.split_whitespace().nth(1)? == "1")
    }

    /// Huge-page-backed arenas add 2 MiB each to `Pss_Anon`, the number the 8 MiB KCM budget is
    /// stated in, so the process must opt out before the allocator grows.
    #[test]
    fn disable_turns_thp_off_for_the_process() {
        super::disable().expect("prctl(PR_SET_THP_DISABLE)");
        assert!(
            !thp_enabled().expect("THP_enabled in /proc/self/status (Linux >= 5.0)"),
            "THP still enabled after thp::disable()"
        );
    }
}
