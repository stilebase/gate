//! The gate's open-files limit, set at start to what its memory holds.
//!
//! Each request in flight holds files (the proxy's connection, the site's, the call to Stilebase's, and idle ones in
//! the pools) and some memory. The open-files limit is the gate's ceiling: past it, new connections and calls fail, and requests pass
//! or go around the gate (SPEC.md section 12), as they did on 0.1.1. Under the usual 1,024 that came after a few
//! hundred requests; without a limit, a flood would use up the memory and the gate would be killed with every request
//! in flight, paid ones included. So the gate sets its soft limit to what its memory holds: it never makes a request
//! wait and is never killed for its memory, and more gates are the answer to more traffic (README, "Running more than
//! one gate").

use std::io;

use crate::config::Memory;

/// The memory a request in flight is given: its buffers (about 57 KB measured), its sockets' kernel buffers, and its
/// call to Stilebase.
pub const PER_REQUEST: u64 = 192 * 1024;

/// Files a request in flight takes: its connection, the site's, the call to Stilebase's, and as many again kept idle
/// in the pools (the site's, Stilebase's, the proxy's kept-alive connections; 3 alone ran out at 1,000 at once of
/// 1,877, measured). Idle sockets take little memory.
pub const FILES_PER_REQUEST: u64 = 6;

/// The health checks' connections at once (`health.rs` admits 256), each with its self-check's two ends.
pub const HEALTH_FILES: u64 = 3 * 256;

/// Files kept besides the requests': the listeners, logs, name lookups, key files (64), the settings' and settles'
/// calls (64), and the health checks'.
pub const RESERVE_FILES: u64 = 128 + HEALTH_FILES;

/// The memory kept for the gate itself: its runtime, code, remembered answers.
pub const BASELINE: u64 = 32 * 1024 * 1024;

/// The ceiling's bounds, in requests at once.
pub const MIN_REQUESTS: u64 = 256;
pub const MAX_REQUESTS: u64 = 65_536;

/// Where the memory can't be read.
pub const UNKNOWN_MEMORY_REQUESTS: u64 = 4096;

/// Requests at once for this much memory: what's left after the gate's own ([`BASELINE`]) and the paid answers'
/// budget (`hold_budget`, counted up to half of what's left), at [`PER_REQUEST`] each. With no memory limit the host
/// is shared with the site, so only a quarter of it counts.
pub fn requests_for(memory: Memory, hold_budget: u64) -> u64 {
    let available = match (memory.limit, memory.host) {
        (Some(_), _) => memory.usable(),
        (None, host) => host.map(|bytes| bytes / 4),
    };
    available.map_or(UNKNOWN_MEMORY_REQUESTS, |bytes| {
        let bytes = bytes.saturating_sub(BASELINE);
        let left = bytes - hold_budget.min(bytes / 2);
        (left / PER_REQUEST).clamp(MIN_REQUESTS, MAX_REQUESTS)
    })
}

/// The open files `requests` at once need.
pub fn files_for(requests: u64) -> u64 {
    requests * FILES_PER_REQUEST + RESERVE_FILES
}

/// The requests at once `files` hold.
pub fn requests_in(files: u64) -> u64 {
    files.saturating_sub(RESERVE_FILES) / FILES_PER_REQUEST
}

/// The soft limit for `wanted` files under `hard`: exactly what's wanted (lowered too, from a system's higher
/// default: above it a flood would use up the memory), never above the hard limit.
pub fn target(hard: u64, wanted: u64) -> u64 {
    wanted.min(hard)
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

/// What [`set`] did.
#[derive(Debug)]
pub struct Ceiling {
    /// The soft open-files limit in force.
    pub files: u64,
    /// The requests at once it holds.
    pub requests: u64,
    /// The requests at once the memory would hold.
    pub wanted: u64,
    /// Why the limit couldn't be read or set.
    pub error: Option<io::Error>,
}

/// Sets the soft open-files limit to what `wanted` requests at once need, within the hard limit.
#[allow(clippy::unnecessary_cast)]
pub fn set(wanted: u64) -> Ceiling {
    let (soft, hard) = match current() {
        Ok(limits) => limits,
        Err(error) => {
            return Ceiling {
                files: 1024,
                requests: requests_in(1024),
                wanted,
                error: Some(error),
            }
        }
    };
    let files = target(hard, files_for(wanted));
    if files == soft {
        return Ceiling {
            files,
            requests: requests_in(files),
            wanted,
            error: None,
        };
    }
    let limit = libc::rlimit {
        rlim_cur: files as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: setrlimit only reads the struct it's given, which lives for the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
        Ceiling {
            files,
            requests: requests_in(files),
            wanted,
            error: None,
        }
    } else {
        Ceiling {
            files: soft,
            requests: requests_in(soft),
            wanted,
            error: Some(io::Error::last_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn limited(limit: u64, host: u64) -> Memory {
        Memory {
            limit: Some(limit),
            host: Some(host),
        }
    }

    #[test]
    fn requests_are_sized_to_the_memory_left_after_the_gate_and_paid_answers() {
        // 512 MiB: 480 MiB after the gate's own, 128 MiB of it for paid answers, 352 MiB at 192 KiB
        assert_eq!(requests_for(limited(512 * MIB, 64 * GIB), 128 * MIB), 1877);
        assert_eq!(requests_for(limited(4 * GIB, 64 * GIB), GIB), 16_213);
        // a limit above the host counts as the host
        assert_eq!(
            requests_for(limited(16 * GIB, 8 * GIB), 2 * GIB),
            requests_for(limited(8 * GIB, 8 * GIB), 2 * GIB)
        );
    }

    #[test]
    fn without_a_limit_only_a_quarter_of_the_host_counts() {
        let small = Memory {
            limit: None,
            host: Some(2 * GIB),
        };
        assert_eq!(requests_for(small, 128 * MIB), 1877);
        assert_eq!(
            requests_for(Memory::default(), GIB),
            UNKNOWN_MEMORY_REQUESTS
        );
    }

    #[test]
    fn the_ceiling_stays_within_its_bounds() {
        assert_eq!(requests_for(limited(64 * MIB, GIB), 16 * MIB), MIN_REQUESTS);
        assert_eq!(requests_for(limited(1 << 40, 1 << 40), GIB), MAX_REQUESTS);
    }

    #[test]
    fn files_and_requests_agree() {
        assert_eq!(RESERVE_FILES, 896);
        assert_eq!(files_for(1877), 12_158);
        assert_eq!(requests_in(files_for(1877)), 1877);
        assert_eq!(requests_in(1024), 21); // the usual 1,024: warned about at start
        assert_eq!(requests_in(10), 0);
    }

    #[test]
    fn the_soft_limit_is_what_the_memory_holds_within_the_hard_limit() {
        assert_eq!(target(1_048_576, 12_158), 12_158); // a system's high default lowered
        assert_eq!(target(4096, 12_158), 4096);
    }

    #[test]
    fn setting_leaves_the_soft_limit_where_it_says() {
        let ceiling = set(1877);
        let (soft, _) = current().expect("the limits");
        assert_eq!(ceiling.files, soft);
        assert_eq!(ceiling.requests, requests_in(soft));
    }
}
