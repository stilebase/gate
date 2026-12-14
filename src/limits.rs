//! How many requests the gate serves at once, how many connections it keeps, and the open-files limit they need.
//!
//! Each request in flight holds memory and files (its connection, the site's, the call to Stilebase's). Without a cap,
//! a flood would either use up the files (calls fail, and requests go around the gate) or the memory (the gate is
//! killed, paid requests in flight with it). So the gate caps the requests in flight, sized to its memory: past the
//! cap a request waits for one to finish. Connections are capped apart, at four times the requests: an idle kept-alive
//! connection (a proxy's pool) costs little and never holds a request's place, so a proxy's idle pool can never keep
//! its own requests out. Then the gate raises its soft open-files limit to what both need (as nginx's
//! `worker_rlimit_nofile` does), never above the hard limit; when the hard limit holds fewer, the caps are lowered.

use std::io;

use crate::config::Memory;

/// The memory a request in flight is given: its headers (at most [`MAX_HEADERS`]), its buffers (about 57 KB
/// measured), its sockets' kernel buffers, and its call to Stilebase (one request, one call: the calls are bounded by
/// the requests), with its share of the idle connections'.
pub const PER_REQUEST: u64 = 128 * 1024 + 64 * 1024;

/// The most a request's headers may take; a larger request is answered 431.
pub const MAX_HEADERS: usize = 64 * 1024;

/// Connections kept for each request in flight: room for a burst to three times the requests beside the proxies'
/// idle pools, so a burst never waits to be accepted.
pub const CONNECTIONS_PER_REQUEST: u64 = 4;

/// Files for each request in flight: its connections ([`CONNECTIONS_PER_REQUEST`]), the site's, the call to
/// Stilebase's, and one for a connect still finishing in a pool.
pub const FILES_PER_REQUEST: u64 = CONNECTIONS_PER_REQUEST + 3;

/// The health checks counted at once: each holds four files (its connection, the self-check's two ends, the upstream
/// check's); a health port flooded beyond them is reached by monitors only (`STILEBASE_HEALTH_LISTEN`).
pub const HEALTH_CHECKS: u64 = 64;

/// Files kept besides the requests': the listeners, logs, name lookups, key files (64), the settings and settles'
/// calls (64), and the health checks'.
pub const RESERVE_FILES: u64 = 128 + 4 * HEALTH_CHECKS;

/// The memory kept for the gate itself: its runtime, code, remembered answers.
pub const BASELINE: u64 = 32 * 1024 * 1024;

/// The cap's bounds.
pub const MIN_REQUESTS: u64 = 64;
pub const MAX_REQUESTS: u64 = 65_536;

/// Where the memory can't be read.
pub const UNKNOWN_MEMORY_REQUESTS: u64 = 1024;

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

/// The connections kept for `requests` in flight.
pub fn connections_for(requests: u64) -> u64 {
    requests * CONNECTIONS_PER_REQUEST
}

/// The listener's queue for `connections` kept: connections past them wait there, so it's at least that many (the
/// system clamps it to `net.core.somaxconn`, 4,096 on current Linux).
pub fn backlog(connections: u64) -> u32 {
    u32::try_from(connections.clamp(1024, 65_535)).unwrap_or(65_535)
}

/// The proxy's listener on `address`, with a queue of `backlog` (`tokio::net::TcpListener::bind` keeps only 128).
pub fn listen(address: std::net::SocketAddr, backlog: u32) -> io::Result<tokio::net::TcpListener> {
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    socket.listen(backlog)
}

/// The open files `requests` in flight need, with their connections.
pub fn files_for(requests: u64) -> u64 {
    requests * FILES_PER_REQUEST + RESERVE_FILES
}

/// The most requests `files` hold ([`files_for`] within them); a limit too low for [`MIN_REQUESTS`] still gets them
/// when it has room beside a light load (the gate warns about such a limit at start); never fewer than one.
pub fn requests_in(files: u64) -> u64 {
    let room = files.saturating_sub(RESERVE_FILES) / FILES_PER_REQUEST;
    let floor = if files >= 4 * MIN_REQUESTS {
        MIN_REQUESTS
    } else {
        1
    };
    room.max(floor)
}

/// What the soft limit should become for `wanted` files, or None to leave it: never lowered, never above the hard
/// limit.
pub fn target(soft: u64, hard: u64, wanted: u64) -> Option<u64> {
    let raised = wanted.min(hard);
    (raised > soft).then_some(raised)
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

/// What [`prepare`] settled on.
#[derive(Debug)]
pub struct Prepared {
    /// The soft open-files limit in force.
    pub files: u64,
    /// Requests in flight at once: what was wanted, or fewer when the files hold fewer.
    pub requests: u64,
    /// Why the limit couldn't be read or raised.
    pub error: Option<io::Error>,
}

/// Raises the soft open-files limit for `wanted` requests in flight, and answers the requests the limit then holds.
#[allow(clippy::unnecessary_cast)]
pub fn prepare(wanted: u64) -> Prepared {
    let (soft, hard) = match current() {
        Ok(limits) => limits,
        // unknown: assume the usual 1,024
        Err(error) => {
            return Prepared {
                files: 1024,
                requests: wanted.min(requests_in(1024)),
                error: Some(error),
            }
        }
    };
    let mut files = soft;
    let mut error = None;
    if let Some(raised) = target(soft, hard, files_for(wanted)) {
        let limit = libc::rlimit {
            rlim_cur: raised as libc::rlim_t,
            rlim_max: hard as libc::rlim_t,
        };
        // SAFETY: setrlimit only reads the struct it's given, which lives for the call.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
            files = raised;
        } else {
            error = Some(io::Error::last_os_error());
        }
    }
    Prepared {
        files,
        requests: wanted.min(requests_in(files)),
        error,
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
    }

    #[test]
    fn a_limit_above_the_host_counts_as_the_host() {
        assert_eq!(
            requests_for(limited(16 * GIB, 8 * GIB), 2 * GIB),
            requests_for(limited(8 * GIB, 8 * GIB), 2 * GIB)
        );
    }

    #[test]
    fn without_a_limit_only_a_quarter_of_the_host_counts() {
        let shared = Memory {
            limit: None,
            host: Some(64 * GIB),
        };
        assert_eq!(requests_for(shared, 4 * GIB), 65_365);
        let small = Memory {
            limit: None,
            host: Some(2 * GIB),
        };
        assert_eq!(requests_for(small, 128 * MIB), 1877);
        // the default budget, a quarter of the host's: counted up to half of what's left
        assert_eq!(requests_for(small, 512 * MIB), 1280);
    }

    #[test]
    fn the_cap_stays_within_its_bounds() {
        assert_eq!(requests_for(limited(128 * MIB, GIB), 32 * MIB), 341);
        assert_eq!(requests_for(limited(48 * MIB, GIB), 16 * MIB), MIN_REQUESTS);
        assert_eq!(requests_for(limited(GIB, GIB), 2 * GIB), 2645); // a budget above the memory
        assert_eq!(requests_for(limited(1 << 40, 1 << 40), GIB), MAX_REQUESTS);
        assert_eq!(
            requests_for(Memory::default(), GIB),
            UNKNOWN_MEMORY_REQUESTS
        );
    }

    #[test]
    fn the_queue_holds_at_least_the_cap() {
        assert_eq!(backlog(64), 1024);
        assert_eq!(backlog(7508), 7508);
        assert_eq!(backlog(1 << 20), 65_535);
    }

    #[tokio::test]
    async fn the_listener_takes_connections() {
        let listener = listen("127.0.0.1:0".parse().unwrap(), backlog(1877)).unwrap();
        let address = listener.local_addr().unwrap();
        let (_client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        assert!(accepted.is_ok());
    }

    #[test]
    fn files_and_requests_agree() {
        assert_eq!(RESERVE_FILES, 384);
        assert_eq!(connections_for(1877), 7508);
        assert_eq!(files_for(1877), 13_523);
        assert_eq!(requests_in(files_for(1877)), 1877);
        // the usual 1,024 holds 91 requests and 364 connections, more than the floor
        assert_eq!(requests_in(1024), 91);
        assert!(files_for(91) <= 1024 && files_for(92) > 1024);
        assert_eq!(requests_in(300), MIN_REQUESTS); // too low: the floor, warned about at start
        assert_eq!(requests_in(10), 1);
    }

    #[test]
    fn the_soft_limit_is_raised_to_what_is_wanted_never_lowered_never_above_hard() {
        assert_eq!(target(1024, 524_288, 9769), Some(9769));
        assert_eq!(target(1024, 4096, 9769), Some(4096));
        assert_eq!(target(1_048_576, 1_048_576, 9769), None); // set higher by its owner: kept, the cap bounds use
        assert_eq!(target(1024, 512, 9769), None);
    }

    #[test]
    fn preparing_never_promises_more_requests_than_the_files_hold() {
        let (before, _) = current().expect("the limits");
        let prepared = prepare(3072);
        let (after, _) = current().expect("the limits");
        assert!(after >= before);
        assert_eq!(prepared.files, after);
        assert!(prepared.requests <= 3072);
        assert!(prepared.requests <= requests_in(after));
    }
}
