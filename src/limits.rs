//! The gate's ceiling: its open-files limit, set at start to what its memory holds (docs/plans/0.1.3.md).
//!
//! Each request in flight holds files (the proxy's connection, the site's, the call to Stilebase's, and idle ones in
//! the pools) and memory, bounded by the buffers below. The open-files limit is the ceiling: past it, new connections
//! and calls fail, and requests pass or go around the gate (SPEC.md section 12), as they did on 0.1.1 past a few
//! hundred. It never makes a request wait; more gates are the answer to more traffic (README, "Running more than one
//! gate").
//!
//! The rule: **with a memory limit, the ceiling is the memory's**, the soft limit set to it (lowered too: a runtime's
//! own high default, containerd's 1,048,576, would let a flood past the memory and get the gate killed with every
//! request in flight). **Without one, the gate only raises.** `STILEBASE_OPEN_FILES` overrides both.

use std::io;

use crate::config::Memory;

/// The most each side of a request holds in the gate's HTTP buffers (hyper's `max_buf_size`, about 400 KiB by
/// default): a slow reader's answer queued, a request's headers read. Measured (ci/setups/measure.sh), the defaults
/// made a request held for a slow reader take 0.5 to 1.5 MB; headers past it are answered 431. Real visitors' stay
/// far below, and the fronts refuse more themselves: nginx 32 KB by default, CloudFront about 20 KB, an ALB 64 KB,
/// the Caddy example 48 KiB (so a 431 of the gate's never meets Caddy, which can lose it to a reset and send the
/// request around).
pub const BUFFER: usize = 64 * 1024;

/// The kernel's buffers on the gate's own sockets, each way (`SO_SNDBUF`, `SO_RCVBUF`): the proxy's connection's (what it sends a slow reader)
/// and the site's (what it receives ahead of one). Left to the kernel, a slow reader's grew to megabytes, charged to
/// the gate's memory (about 460 KiB a request measured, ci/setups/measure.sh). Only on connections to near addresses
/// (loopback, private: the proxy in front, the site behind, on the same host or network), where it costs little speed:
/// the kernel doubles it, 64 KiB at 1 ms is 64 MB/s a connection. A peer across the internet (a CDN straight in front,
/// a remote site) keeps the kernel's own, which a capped window would slow to a few MB/s; such a setup can take more
/// memory a request than [`PER_REQUEST`] counts (README).
pub const SOCKET_BUFFER: usize = 32 * 1024;

/// What the site's answer may queue in the gate's HTTP buffers (its headers among it): a site's own headers are small.
pub const SITE_BUFFER: usize = 64 * 1024;

/// A near address: loopback, private, link-local, unique-local.
pub fn near(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => near(v4.into()),
            None => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        },
    }
}

/// Caps a socket's kernel buffers when its peer is [`near`].
pub fn cap_near_socket(socket: &impl std::os::fd::AsRawFd, peer: std::net::IpAddr) {
    if near(peer) {
        cap_socket_buffers(socket);
    }
}

/// Caps a socket's kernel buffers at [`SOCKET_BUFFER`] each way. Best effort: a socket left as it was still works.
pub fn cap_socket_buffers(socket: &impl std::os::fd::AsRawFd) {
    let size = SOCKET_BUFFER as libc::c_int;
    for option in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: setsockopt only reads the int it's given, which lives for the call; the descriptor is the socket's.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&size as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

/// The memory a request in flight may take, at worst: a 1 MB page never read with 60 KiB of headers measured 589 KiB
/// (ci/setups/measure.sh, the buffers above capped), a page alone 340 KiB, a WebSocket 67 KiB; with a margin.
pub const PER_REQUEST: u64 = 640 * 1024;

/// Files a request in flight takes: its connection, the site's, the call to Stilebase's, and as many again kept idle
/// in the pools (the site's, Stilebase's, the proxy's kept-alive connections). A WebSocket takes two and a tenth of
/// the memory, so WebSockets fit within the same files (three a request) at well under its memory.
pub const FILES_PER_REQUEST: u64 = 6;

/// The health checks' connections at once (`health.rs` admits 256), each with its self-check's two ends.
pub const HEALTH_FILES: u64 = 3 * 256;

/// Files kept besides the requests': the listeners, logs, name lookups, key files (64), the settings' and settles'
/// calls (64), and the health checks'.
pub const RESERVE_FILES: u64 = 128 + HEALTH_FILES;

/// The memory kept for the gate itself: its runtime, code, remembered answers.
pub const BASELINE: u64 = 32 * 1024 * 1024;

/// The ceiling's bounds, in requests at once; below [`SMALL_REQUESTS`] the gate warns that its memory is small.
pub const MIN_REQUESTS: u64 = 64;
pub const SMALL_REQUESTS: u64 = 256;
pub const MAX_REQUESTS: u64 = 65_536;

/// Where the memory can't be read.
pub const UNKNOWN_MEMORY_REQUESTS: u64 = 1024;

/// Requests at once for this much memory: what's left after the gate's own ([`BASELINE`]) and the paid answers' hold
/// budget, at [`PER_REQUEST`] each (at least [`MIN_REQUESTS`]). With a limit the whole budget is counted (held answers
/// take exactly what it counts); without one only a quarter of the host counts (it's shared with the site), and the
/// budget within it at most half (its default is a quarter of the host, the share itself).
pub fn requests_for(memory: Memory, hold_budget: u64) -> u64 {
    let (available, budget) = match memory.limit {
        Some(_) => match memory.usable() {
            Some(bytes) => (bytes, hold_budget),
            None => return UNKNOWN_MEMORY_REQUESTS,
        },
        None => match memory.host {
            Some(host) => (host / 4, hold_budget.min(host / 8)),
            None => return UNKNOWN_MEMORY_REQUESTS,
        },
    };
    let left = available.saturating_sub(BASELINE).saturating_sub(budget);
    (left / PER_REQUEST).clamp(MIN_REQUESTS, MAX_REQUESTS)
}

/// The open files `requests` at once need.
pub fn files_for(requests: u64) -> u64 {
    requests * FILES_PER_REQUEST + RESERVE_FILES
}

/// The requests at once `files` hold.
pub fn requests_in(files: u64) -> u64 {
    files.saturating_sub(RESERVE_FILES) / FILES_PER_REQUEST
}

/// The soft limit, within `hard`: `chosen` (`STILEBASE_OPEN_FILES`) as it is; with a memory limit (`limited`) exactly
/// what's `wanted`; without one raised to it, never lowered.
pub fn target(soft: u64, hard: u64, wanted: u64, limited: bool, chosen: Option<u64>) -> u64 {
    match chosen {
        Some(files) => files.min(hard),
        None if limited => wanted.min(hard),
        None => soft.max(wanted.min(hard)),
    }
}

/// The process (or the system) is out of open files: the gate's ceiling, never a fault of what was asked.
pub fn out_of_files(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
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
    /// The soft limit it lowered, below the hard one: set by someone (a runtime's own default is its hard limit).
    pub lowered: Option<u64>,
}

/// Sets the soft open-files limit for `wanted` requests at once by the rule above ([`target`]).
#[allow(clippy::unnecessary_cast)]
pub fn set(wanted: u64, limited: bool, chosen: Option<u64>) -> Ceiling {
    let (soft, hard) = match current() {
        Ok(limits) => limits,
        Err(error) => {
            return Ceiling {
                files: 1024,
                requests: requests_in(1024),
                wanted,
                error: Some(error),
                lowered: None,
            }
        }
    };
    let set_by_someone = |files: u64| (files < soft && soft < hard).then_some(soft);
    let files = target(soft, hard, files_for(wanted), limited, chosen);
    if files == soft {
        return Ceiling {
            files,
            requests: requests_in(files),
            wanted,
            error: None,
            lowered: None,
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
            lowered: set_by_someone(files),
        }
    } else {
        Ceiling {
            files: soft,
            requests: requests_in(soft),
            wanted,
            error: Some(io::Error::last_os_error()),
            lowered: None,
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
    fn requests_are_sized_to_the_memory_left_after_the_gate_and_the_hold_budget() {
        // 512 MiB: 480 MiB after the gate's own, 128 MiB for paid answers, 352 MiB at 640 KiB
        assert_eq!(requests_for(limited(512 * MIB, 64 * GIB), 128 * MIB), 563);
        assert_eq!(requests_for(limited(GIB, 64 * GIB), 256 * MIB), 1177);
        // a limit above the host counts as the host
        assert_eq!(
            requests_for(limited(16 * GIB, 8 * GIB), 2 * GIB),
            requests_for(limited(8 * GIB, 8 * GIB), 2 * GIB)
        );
    }

    #[test]
    fn without_a_limit_a_quarter_of_the_host_counts_with_the_default_budget_within_it() {
        // the default budget without a limit is a quarter of the host (config::default_hold_budget)
        let host = Memory {
            limit: None,
            host: Some(64 * GIB),
        };
        assert_eq!(requests_for(host, 16 * GIB), 13_056); // 16 GiB counted, half of it for the budget
        let small = Memory {
            limit: None,
            host: Some(2 * GIB),
        };
        assert_eq!(requests_for(small, 512 * MIB), 358);
        assert_eq!(
            requests_for(Memory::default(), GIB),
            UNKNOWN_MEMORY_REQUESTS
        );
    }

    #[test]
    fn the_ceiling_stays_within_its_bounds() {
        assert_eq!(requests_for(limited(64 * MIB, GIB), 16 * MIB), MIN_REQUESTS);
        assert_eq!(
            requests_for(limited(512 * MIB, 64 * GIB), 480 * MIB),
            MIN_REQUESTS
        );
        assert_eq!(requests_for(limited(1 << 40, 1 << 40), GIB), MAX_REQUESTS);
    }

    #[test]
    fn files_and_requests_agree() {
        assert_eq!(RESERVE_FILES, 896);
        assert_eq!(files_for(563), 4274);
        assert_eq!(requests_in(files_for(563)), 563);
        assert_eq!(requests_in(1024), 21); // the usual 1,024: warned about at start
        assert_eq!(requests_in(10), 0);
    }

    #[test]
    fn with_a_memory_limit_the_soft_limit_is_the_memorys_lowered_too() {
        // containerd's own 1,048,576 lowered: above it a flood would get the gate killed
        assert_eq!(target(1_048_576, 1_048_576, 4274, true, None), 4274);
        assert_eq!(target(1024, 1_048_576, 4274, true, None), 4274);
        assert_eq!(target(1024, 2048, 4274, true, None), 2048);
    }

    #[test]
    fn without_a_memory_limit_the_soft_limit_is_only_raised() {
        assert_eq!(target(1024, 1_048_576, 4274, false, None), 4274);
        assert_eq!(target(1_048_576, 1_048_576, 4274, false, None), 1_048_576);
        assert_eq!(target(1024, 2048, 4274, false, None), 2048);
    }

    #[test]
    fn an_owners_open_files_setting_wins_within_the_hard_limit() {
        assert_eq!(target(1024, 1_048_576, 4274, true, Some(65_536)), 65_536);
        assert_eq!(target(1_048_576, 1_048_576, 4274, true, Some(2000)), 2000);
        assert_eq!(target(1024, 4096, 4274, false, Some(65_536)), 4096);
    }

    #[test]
    fn only_near_peers_get_capped_buffers() {
        for near_ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.20.0.5",
            "192.168.1.1",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(near(near_ip.parse().unwrap()), "{near_ip}");
        }
        for far in ["1.1.1.1", "13.32.0.1", "2600:9000::1", "::ffff:8.8.8.8"] {
            assert!(!near(far.parse().unwrap()), "{far}");
        }
    }

    #[test]
    fn running_out_of_files_is_told_apart() {
        assert!(out_of_files(&io::Error::from_raw_os_error(libc::EMFILE)));
        assert!(out_of_files(&io::Error::from_raw_os_error(libc::ENFILE)));
        assert!(!out_of_files(&io::Error::from_raw_os_error(libc::EACCES)));
    }

    #[test]
    fn setting_leaves_the_soft_limit_where_it_says() {
        let ceiling = set(563, false, None);
        let (soft, _) = current().expect("the limits");
        assert_eq!(ceiling.files, soft);
        assert_eq!(ceiling.requests, requests_in(soft));
    }
}
