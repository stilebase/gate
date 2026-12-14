//! How many connections the gate serves at once, and the open-files limit they need.
//!
//! Each connection in flight holds up to three files (the proxy's, the call to Stilebase, the one to the site) and
//! some memory. Without a cap, a flood would either use up the files (calls fail, and requests go around the gate)
//! or the memory (the gate is killed, paid requests in flight with it). So the gate caps connections at once, as
//! nginx's `worker_connections` does, sized to its memory: past the cap new connections wait to be accepted. Then it
//! raises its soft open-files limit to what the cap needs (as nginx's `worker_rlimit_nofile` does), never above the
//! hard limit; when the hard limit holds fewer, the cap is lowered to fit.

use std::io;

use crate::config::Memory;

/// The memory a connection is given: its headers (at most [`MAX_HEADERS`]), a request's buffers (about 57 KB measured)
/// and its sockets' kernel buffers.
pub const PER_CONNECTION: u64 = 128 * 1024;

/// The most a request's headers may take; a larger request is answered 431.
pub const MAX_HEADERS: usize = 64 * 1024;

/// Files a connection holds at most.
pub const FILES_PER_CONNECTION: u64 = 3;

/// Files kept for everything else: the listeners, logs, name lookups, key files; the health port's and the calls to
/// Stilebase's are counted apart ([`reserve_files`]).
pub const RESERVE_FILES: u64 = 64;

/// The health checks' usual connections at once, each with its self-check's (the health port serves up to 256; a port
/// flooded beyond the usual is reached by monitors only, `STILEBASE_HEALTH_LISTEN`).
pub const HEALTH_FILES: u64 = 2 * 64 + 1;

/// The memory kept for the gate itself: its runtime, code, remembered answers.
pub const BASELINE: u64 = 32 * 1024 * 1024;

/// The memory a call to Stilebase under way is given (its TLS connection and answer).
pub const PER_CALL: u64 = 64 * 1024;

/// The files kept besides the connections' own, for `connections` of them: [`RESERVE_FILES`], [`HEALTH_FILES`], and
/// two for each call to Stilebase (under way, and idle in the pool), of which there are never more than connections
/// (a decision is a connection's request; settings and settling are few).
pub fn reserve_files(max_calls: u64, connections: u64) -> u64 {
    RESERVE_FILES + HEALTH_FILES + 2 * max_calls.min(connections)
}

/// The cap's bounds.
pub const MIN_CONNECTIONS: u64 = 64;
pub const MAX_CONNECTIONS: u64 = 65_536;

/// Where the memory can't be read.
pub const UNKNOWN_MEMORY_CONNECTIONS: u64 = 1024;

/// Connections at once for this much memory: what's left after the gate's own ([`BASELINE`]), its calls to
/// Stilebase's (`max_calls` at [`PER_CALL`]) and the paid answers' budget (`hold_budget`, counted up to half of
/// what's left), at [`PER_CONNECTION`] each. With no memory limit the host is shared with the site, so only a
/// quarter of it counts.
pub fn connections_for(memory: Memory, hold_budget: u64, max_calls: u64) -> u64 {
    let available = match (memory.limit, memory.host) {
        (Some(_), _) => memory.usable(),
        (None, host) => host.map(|bytes| bytes / 4),
    };
    available.map_or(UNKNOWN_MEMORY_CONNECTIONS, |bytes| {
        let bytes = bytes.saturating_sub(BASELINE + max_calls * PER_CALL);
        let left = bytes - hold_budget.min(bytes / 2);
        (left / PER_CONNECTION).clamp(MIN_CONNECTIONS, MAX_CONNECTIONS)
    })
}

/// The listener's queue for `connections` served at once: connections past the cap wait there, so it's at least the
/// cap (the system clamps it to `net.core.somaxconn`, 4,096 on current Linux).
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

/// The open files `connections` need, with `max_calls` calls to Stilebase.
pub fn files_for(connections: u64, max_calls: u64) -> u64 {
    connections * FILES_PER_CONNECTION + reserve_files(max_calls, connections)
}

/// The most connections `files` hold ([`files_for`] within them); a limit too low for [`MIN_CONNECTIONS`] still gets
/// them when it has room beside a light load (the gate warns about such a limit at start); never fewer than one.
pub fn connections_in(files: u64, max_calls: u64) -> u64 {
    let fixed = RESERVE_FILES + HEALTH_FILES;
    // while calls can outnumber connections, each connection costs its own files and two for its call
    let room = files.saturating_sub(fixed) / (FILES_PER_CONNECTION + 2);
    let room = if room > max_calls {
        files.saturating_sub(fixed + 2 * max_calls) / FILES_PER_CONNECTION
    } else {
        room
    };
    let floor = if files >= 4 * MIN_CONNECTIONS {
        MIN_CONNECTIONS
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
    /// Connections served at once: what was wanted, or fewer when the files hold fewer.
    pub connections: u64,
    /// Why the limit couldn't be read or raised.
    pub error: Option<io::Error>,
}

/// Raises the soft open-files limit for `wanted` connections and `max_calls` calls, and answers the connections the
/// limit then holds.
#[allow(clippy::unnecessary_cast)]
pub fn prepare(wanted: u64, max_calls: u64) -> Prepared {
    let (soft, hard) = match current() {
        Ok(limits) => limits,
        // unknown: assume the usual 1,024
        Err(error) => {
            return Prepared {
                files: 1024,
                connections: wanted.min(connections_in(1024, max_calls)),
                error: Some(error),
            }
        }
    };
    let mut files = soft;
    let mut error = None;
    if let Some(raised) = target(soft, hard, files_for(wanted, max_calls)) {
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
        connections: wanted.min(connections_in(files, max_calls)),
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

    const CALLS: u64 = 256; // the default: 48 MiB for the gate itself and its calls

    #[test]
    fn connections_are_sized_to_the_memory_left_after_the_gate_and_paid_answers() {
        // 512 MiB: 464 MiB after the gate's own, 128 MiB of it for paid answers, 336 MiB at 128 KiB
        assert_eq!(
            connections_for(limited(512 * MIB, 64 * GIB), 128 * MIB, CALLS),
            2688
        );
        assert_eq!(
            connections_for(limited(4 * GIB, 64 * GIB), GIB, CALLS),
            24_192
        );
        // fewer calls, less kept for them
        assert_eq!(
            connections_for(limited(512 * MIB, 64 * GIB), 128 * MIB, 0),
            2816
        );
    }

    #[test]
    fn a_limit_above_the_host_counts_as_the_host() {
        assert_eq!(
            connections_for(limited(16 * GIB, 8 * GIB), 2 * GIB, CALLS),
            connections_for(limited(8 * GIB, 8 * GIB), 2 * GIB, CALLS)
        );
    }

    #[test]
    fn without_a_limit_only_a_quarter_of_the_host_counts() {
        let shared = Memory {
            limit: None,
            host: Some(64 * GIB),
        };
        assert_eq!(connections_for(shared, 4 * GIB, CALLS), MAX_CONNECTIONS);
        let small = Memory {
            limit: None,
            host: Some(2 * GIB),
        };
        assert_eq!(connections_for(small, 128 * MIB, CALLS), 2688);
        // the default budget, a quarter of the host's: counted up to half of what's left
        assert_eq!(connections_for(small, 512 * MIB, CALLS), 1856);
    }

    #[test]
    fn the_cap_stays_within_its_bounds() {
        assert_eq!(
            connections_for(limited(128 * MIB, GIB), 32 * MIB, CALLS),
            384
        );
        assert_eq!(
            connections_for(limited(64 * MIB, GIB), 16 * MIB, CALLS),
            MIN_CONNECTIONS
        );
        assert_eq!(connections_for(limited(GIB, GIB), 2 * GIB, CALLS), 3904); // a budget above the memory
        assert_eq!(
            connections_for(limited(1 << 40, 1 << 40), GIB, CALLS),
            MAX_CONNECTIONS
        );
        assert_eq!(
            connections_for(Memory::default(), GIB, CALLS),
            UNKNOWN_MEMORY_CONNECTIONS
        );
    }

    #[test]
    fn the_queue_holds_at_least_the_cap() {
        assert_eq!(backlog(64), 1024);
        assert_eq!(backlog(2688), 2688);
        assert_eq!(backlog(1 << 20), 65_535);
    }

    #[tokio::test]
    async fn the_listener_takes_connections() {
        let listener = listen("127.0.0.1:0".parse().unwrap(), backlog(2688)).unwrap();
        let address = listener.local_addr().unwrap();
        let (_client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        assert!(accepted.is_ok());
    }

    #[test]
    fn files_and_connections_agree() {
        assert_eq!(reserve_files(CALLS, 2688), 705);
        assert_eq!(reserve_files(CALLS, 100), 393); // calls never outnumber connections
        assert_eq!(files_for(2688, CALLS), 8769);
        assert_eq!(connections_in(files_for(2688, CALLS), CALLS), 2688);
        // the usual 1,024 still holds 166, more than the floor
        assert_eq!(connections_in(1024, CALLS), 166);
        assert!(files_for(166, CALLS) <= 1024 && files_for(167, CALLS) > 1024);
        assert_eq!(connections_in(4096, CALLS), 1130);
        assert!(files_for(1130, CALLS) <= 4096 && files_for(1131, CALLS) > 4096);
        assert_eq!(connections_in(300, CALLS), MIN_CONNECTIONS); // too low: the floor, warned about at start
        assert_eq!(connections_in(10, CALLS), 1);
    }

    #[test]
    fn the_soft_limit_is_raised_to_what_is_wanted_never_lowered_never_above_hard() {
        assert_eq!(target(1024, 524_288, 9280), Some(9280));
        assert_eq!(target(1024, 4096, 9280), Some(4096));
        assert_eq!(target(1_048_576, 1_048_576, 9280), None); // set higher by its owner: kept, the cap bounds use
        assert_eq!(target(1024, 512, 9280), None);
    }

    #[test]
    fn preparing_never_promises_more_connections_than_the_files_hold() {
        let (before, _) = current().expect("the limits");
        let prepared = prepare(3072, CALLS);
        let (after, _) = current().expect("the limits");
        assert!(after >= before);
        assert_eq!(prepared.files, after);
        assert!(prepared.connections <= 3072);
        assert!(prepared.connections <= connections_in(after, CALLS));
    }
}
