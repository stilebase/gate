//! The gate's own limits at start: the open-files limit raised, the listener's queue, the size of a request's headers.
//!
//! Each request in flight holds up to three files (the proxy's connection, the site's, the call to Stilebase's). Under
//! the usual limit of 1,024, a few hundred requests at once use them up: calls and connections fail, and requests go
//! around the gate. So the gate raises its soft open-files limit to the hard limit at start, as nginx's
//! `worker_rlimit_nofile` does. It never makes a request wait: how many it serves at once is bounded by the proxy in
//! front (nginx's `worker_connections`, Caddy's, a load balancer's), and more gates are the answer to more traffic
//! (README, "Running more than one gate").

use std::io;

/// The most a request's headers may take; a larger request is answered 431.
pub const MAX_HEADERS: usize = 64 * 1024;

/// Below this many open files, the gate warns at start: a few thousand requests at once would use them up.
pub const LOW_FILES: u64 = 16_384;

/// The proxy listener's queue: connections the gate hasn't accepted yet wait there, never refused while the gate is
/// busy (the system clamps it to `net.core.somaxconn`, 4,096 on current Linux).
pub const BACKLOG: u32 = 4096;

/// The proxy's listener on `address`, with a queue of [`BACKLOG`] (`tokio::net::TcpListener::bind` keeps only 128).
pub fn listen(address: std::net::SocketAddr) -> io::Result<tokio::net::TcpListener> {
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    socket.listen(BACKLOG)
}

/// What the soft limit should become, or None to leave it: the hard limit, never lowered.
pub fn target(soft: u64, hard: u64) -> Option<u64> {
    (hard > soft).then_some(hard)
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

/// What [`raise`] did.
#[derive(Debug)]
pub struct Raised {
    /// The soft open-files limit in force.
    pub files: u64,
    /// Why the limit couldn't be read or raised.
    pub error: Option<io::Error>,
}

/// Raises the soft open-files limit to the hard limit.
#[allow(clippy::unnecessary_cast)]
pub fn raise() -> Raised {
    let (soft, hard) = match current() {
        Ok(limits) => limits,
        Err(error) => {
            return Raised {
                files: 1024,
                error: Some(error),
            }
        }
    };
    let Some(raised) = target(soft, hard) else {
        return Raised {
            files: soft,
            error: None,
        };
    };
    let limit = libc::rlimit {
        rlim_cur: raised as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: setrlimit only reads the struct it's given, which lives for the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } == 0 {
        Raised {
            files: raised,
            error: None,
        }
    } else {
        Raised {
            files: soft,
            error: Some(io::Error::last_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_soft_limit_is_raised_to_the_hard_limit_never_lowered() {
        assert_eq!(target(1024, 524_288), Some(524_288));
        assert_eq!(target(1_048_576, 1_048_576), None);
        assert_eq!(target(4096, 1024), None);
    }

    #[test]
    fn raising_leaves_the_soft_limit_at_the_hard_one() {
        let raised = raise();
        let (soft, hard) = current().expect("the limits");
        assert_eq!(raised.files, soft);
        // macOS caps the soft limit below an unlimited hard one; elsewhere they meet
        if raised.error.is_none() {
            assert_eq!(soft, hard);
        }
    }

    #[tokio::test]
    async fn the_listener_takes_connections() {
        let listener = listen("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = listener.local_addr().unwrap();
        let (_client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        assert!(accepted.is_ok());
    }
}
