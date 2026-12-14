//! The gate's open-files limit: each request in flight holds up to three connections (the proxy's, the call to
//! Stilebase, the one to the site), and the usual soft limit of 1,024 runs out at a few hundred requests at once,
//! when requests go around the gate. At start the gate raises its soft limit to its hard limit, as nginx's
//! `worker_rlimit_nofile` does; the hard limit stays the system's.

use std::io;

/// Never above this: Linux refuses a soft limit above `fs.nr_open` (1,048,576 by default), and an unlimited hard
/// limit can't be the soft one.
pub const CEILING: u64 = 1 << 20;

/// Below this after raising, the gate warns: the hard limit itself is low.
pub const LOW: u64 = 4096;

/// What the soft limit should become, or None to leave it: never lowered, never above the hard limit or [`CEILING`].
pub fn target(soft: u64, hard: u64) -> Option<u64> {
    let wanted = hard.min(CEILING);
    (wanted > soft).then_some(wanted)
}

/// The limits as (soft, hard).
#[allow(clippy::unnecessary_cast)] // rlim_t is u64 on the targets built, but not by definition
pub fn current() -> io::Result<(u64, u64)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only the struct it's given, which lives for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((limit.rlim_cur as u64, limit.rlim_max as u64))
}

/// Raises the soft limit as far as [`target`] says; answers the soft limit in force afterwards (the old one when the
/// system refuses, with the error).
#[allow(clippy::unnecessary_cast)]
pub fn raise() -> (u64, Option<io::Error>) {
    let (soft, hard) = match current() {
        Ok(limits) => limits,
        Err(error) => return (0, Some(error)),
    };
    let Some(wanted) = target(soft, hard) else {
        return (soft, None);
    };
    let limit = libc::rlimit {
        rlim_cur: wanted as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: setrlimit only reads the struct it's given, which lives for the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return (soft, Some(io::Error::last_os_error()));
    }
    (wanted, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raises_to_the_hard_limit() {
        assert_eq!(target(1024, 524_288), Some(524_288));
    }

    #[test]
    fn never_above_the_ceiling() {
        assert_eq!(target(1024, u64::MAX), Some(CEILING)); // an unlimited hard limit
        assert_eq!(target(1024, 4 * CEILING), Some(CEILING));
    }

    #[test]
    fn never_lowers() {
        assert_eq!(target(65_536, 65_536), None);
        assert_eq!(target(2 * CEILING, 4 * CEILING), None); // set higher by its owner: kept
        assert_eq!(target(1024, 512), None);
    }

    #[test]
    fn raising_leaves_at_least_what_was_there() {
        let (before, hard) = current().expect("the limits");
        let (after, error) = raise();
        assert!(error.is_none() || after == before, "{error:?}");
        assert!(after >= before);
        assert!(after <= hard.max(before));
        assert_eq!(current().expect("the limits").0, after);
    }
}
