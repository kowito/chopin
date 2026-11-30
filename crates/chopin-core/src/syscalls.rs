//! Raw syscall wrappers: socket creation, `SO_REUSEPORT`, `epoll`/`kqueue`, and io_uring.
//!
//! Each worker calls [`create_listen_socket`] to create its own `SO_REUSEPORT`
//! listening socket — the OS load-balances incoming connections across workers
//! without any userspace coordination.
//!
//! This is an internal module; application code should use [`Chopin`](crate::server::Chopin)
//! or [`Server`](crate::server::Server) instead.
// src/syscalls.rs
use crate::error::ChopinResult;
use libc::{c_int, c_void, socklen_t};
use std::io;
use std::mem;
use std::ptr;

// ---- Clock ----

/// Milliseconds on a cheap monotonic clock (arbitrary origin), read once
/// per event-loop iteration: `CLOCK_MONOTONIC_COARSE` on Linux (a vDSO read
/// of the last tick, ~1–4 ms resolution), `CLOCK_MONOTONIC_RAW_APPROX` on
/// macOS (~6 ns), `CLOCK_MONOTONIC` elsewhere.
#[inline]
pub fn monotonic_ms() -> u64 {
    #[cfg(target_os = "linux")]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_COARSE;
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW_APPROX;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out-pointer; a monotonic clock cannot fail.
    unsafe { libc::clock_gettime(CLOCK, &mut ts) };
    ts.tv_sec as u64 * 1000 + ts.tv_nsec as u64 / 1_000_000
}

// ---- Socket Operations ----

/// Resolve a listen address given as host and port.
///
/// `host` may be an IPv4 or IPv6 literal (with or without the brackets of
/// the `[::1]:port` notation) or a host name, which is resolved; when a name
/// resolves to several addresses an IPv4 one is preferred (`localhost` binds
/// `127.0.0.1`).
pub fn resolve_listen_addr(host: &str, port: u16) -> io::Result<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let addrs: Vec<std::net::SocketAddr> = (host, port).to_socket_addrs()?.collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{host}: no address to listen on"),
            )
        })
}

/// Create a non-blocking TCP server socket with SO_REUSEPORT (crucial for per-core binding)
pub fn create_listen_socket(host: &str, port: u16) -> ChopinResult<c_int> {
    let addr = resolve_listen_addr(host, port)?;
    listen_socket(&addr, false)
}

/// Create a maximally-optimized TCP listener with SO_REUSEPORT.
///
/// `host` is resolved like [`resolve_listen_addr`] does.
///
/// Platform optimizations:
/// - **Both**: SO_REUSEADDR, SO_REUSEPORT, TCP_NODELAY (inherited by accepted sockets)
/// - **Linux**: SOCK_NONBLOCK (atomic), TCP_DEFER_ACCEPT, TCP_FASTOPEN
/// - **macOS**: SO_NOSIGPIPE, TCP_FASTOPEN
pub fn create_listen_socket_reuseport(host: &str, port: u16) -> ChopinResult<c_int> {
    let addr = resolve_listen_addr(host, port)?;
    create_listen_socket_reuseport_addr(&addr)
}

/// [`create_listen_socket_reuseport`] for an already resolved address.
pub fn create_listen_socket_reuseport_addr(addr: &std::net::SocketAddr) -> ChopinResult<c_int> {
    listen_socket(addr, true)
}

/// Close-on-exec, non-blocking listener bound to `addr` with SO_REUSEPORT;
/// `tuned` adds the latency options listed on
/// [`create_listen_socket_reuseport`].
fn listen_socket(addr: &std::net::SocketAddr, tuned: bool) -> ChopinResult<c_int> {
    let domain = if addr.is_ipv6() {
        libc::AF_INET6
    } else {
        libc::AF_INET
    };
    let one: c_int = 1;
    let setopt = |fd: c_int, level: c_int, name: c_int, val: &c_int| unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            val as *const c_int as *const c_void,
            mem::size_of::<c_int>() as socklen_t,
        )
    };
    let fail = |fd: c_int| -> ChopinResult<c_int> {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        Err(err.into())
    };

    // 1. Non-blocking, close-on-exec socket (atomically where supported).
    #[cfg(target_os = "linux")]
    let fd = unsafe {
        libc::socket(
            domain,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    #[cfg(not(target_os = "linux"))]
    if set_nonblocking_cloexec(fd).is_err() {
        return fail(fd);
    }

    // 2. SO_REUSEADDR + SO_REUSEPORT for per-worker binding
    if tuned {
        setopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, &one);
    }
    if setopt(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, &one) < 0 {
        return fail(fd);
    }

    if tuned {
        // 3. TCP_NODELAY on listener — inherited by accepted sockets
        setopt(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, &one);
        #[cfg(target_os = "linux")]
        {
            // TCP_DEFER_ACCEPT — kernel holds connection until data arrives (reduces idle accept wakeups)
            setopt(fd, libc::IPPROTO_TCP, libc::TCP_DEFER_ACCEPT, &1);
            // TCP_FASTOPEN — enable TFO with a queue of 256 pending connections
            setopt(fd, libc::IPPROTO_TCP, libc::TCP_FASTOPEN, &256);
        }
        #[cfg(target_os = "macos")]
        {
            // SO_NOSIGPIPE — prevent SIGPIPE on broken connections (macOS has no MSG_NOSIGNAL)
            setopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, &one);
            // TCP_FASTOPEN (macOS uses connectx-style TFO, value 0x105)
            const TCP_FASTOPEN_MACOS: c_int = 0x105;
            setopt(fd, libc::IPPROTO_TCP, TCP_FASTOPEN_MACOS, &one);
        }
    }

    // 4. Bind (closes `fd` on failure)
    bind_addr(fd, addr)?;

    // 5. Listen with an aggressive backlog (capped by the kernel's somaxconn)
    #[cfg(target_os = "linux")]
    let backlog = if tuned { 8192 } else { libc::SOMAXCONN };
    #[cfg(not(target_os = "linux"))]
    let backlog = libc::SOMAXCONN;
    if unsafe { libc::listen(fd, backlog) } < 0 {
        return fail(fd);
    }
    Ok(fd)
}

/// `O_NONBLOCK` + `FD_CLOEXEC` for platforms without `SOCK_NONBLOCK` /
/// `SOCK_CLOEXEC` / `accept4`.
#[cfg(not(target_os = "linux"))]
fn set_nonblocking_cloexec(fd: c_int) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec(fd)
    }
}

/// Set `FD_CLOEXEC` on `fd`.
#[allow(dead_code)]
fn set_cloexec(fd: c_int) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD, 0);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The local port a socket is bound to (to learn the port picked for `:0`).
pub fn local_port(fd: c_int) -> io::Result<u16> {
    unsafe {
        let mut storage: libc::sockaddr_storage = mem::zeroed();
        let mut len = mem::size_of::<libc::sockaddr_storage>() as socklen_t;
        if libc::getsockname(fd, &mut storage as *mut _ as *mut libc::sockaddr, &mut len) < 0 {
            return Err(io::Error::last_os_error());
        }
        match storage.ss_family as c_int {
            libc::AF_INET => {
                let sin = &*(&storage as *const _ as *const libc::sockaddr_in);
                Ok(u16::from_be(sin.sin_port))
            }
            libc::AF_INET6 => {
                let sin6 = &*(&storage as *const _ as *const libc::sockaddr_in6);
                Ok(u16::from_be(sin6.sin6_port))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an inet socket",
            )),
        }
    }
}

/// Bind a socket to an address (shared between platforms).
fn bind_addr(fd: c_int, addr: &std::net::SocketAddr) -> ChopinResult<()> {
    unsafe {
        match addr {
            std::net::SocketAddr::V4(a) => {
                #[cfg(target_os = "macos")]
                let sin = libc::sockaddr_in {
                    sin_len: mem::size_of::<libc::sockaddr_in>() as u8,
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: a.port().to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes(a.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                #[cfg(target_os = "linux")]
                let sin = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: a.port().to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes(a.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                if libc::bind(
                    fd,
                    &sin as *const _ as *const libc::sockaddr,
                    mem::size_of_val(&sin) as socklen_t,
                ) < 0
                {
                    let err = io::Error::last_os_error();
                    libc::close(fd);
                    return Err(err.into());
                }
            }
            std::net::SocketAddr::V6(a) => {
                #[cfg(target_os = "macos")]
                let sin6 = libc::sockaddr_in6 {
                    sin6_len: mem::size_of::<libc::sockaddr_in6>() as u8,
                    sin6_family: libc::AF_INET6 as libc::sa_family_t,
                    sin6_port: a.port().to_be(),
                    sin6_flowinfo: a.flowinfo(),
                    sin6_addr: libc::in6_addr {
                        s6_addr: a.ip().octets(),
                    },
                    sin6_scope_id: a.scope_id(),
                };
                #[cfg(target_os = "linux")]
                let sin6 = libc::sockaddr_in6 {
                    sin6_family: libc::AF_INET6 as libc::sa_family_t,
                    sin6_port: a.port().to_be(),
                    sin6_flowinfo: a.flowinfo(),
                    sin6_addr: libc::in6_addr {
                        s6_addr: a.ip().octets(),
                    },
                    sin6_scope_id: a.scope_id(),
                };
                if libc::bind(
                    fd,
                    &sin6 as *const _ as *const libc::sockaddr,
                    mem::size_of_val(&sin6) as socklen_t,
                ) < 0
                {
                    let err = io::Error::last_os_error();
                    libc::close(fd);
                    return Err(err.into());
                }
            }
        }
        Ok(())
    }
}

/// What to do after `accept` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptError {
    /// The connection died while queued (`ECONNABORTED`, `EPROTO`, ...):
    /// skip it and keep accepting.
    Skip,
    /// Out of file descriptors or kernel memory (`EMFILE`, `ENFILE`,
    /// `ENOBUFS`, `ENOMEM`): stop for now and retry shortly — the backlog is
    /// not drained, and under edge-triggering no new event will say so.
    Exhausted,
    /// Anything else (e.g. the listener was closed): stop accepting.
    Fatal,
}

/// Classify an `accept` errno (see [`AcceptError`]).
pub fn classify_accept_error(errno: i32) -> AcceptError {
    match errno {
        libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM => AcceptError::Exhausted,
        // Errors of the queued connection itself (Linux passes pending network
        // errors of the new socket on through accept()).
        libc::ECONNABORTED
        | libc::EPROTO
        | libc::EPERM
        | libc::ENETDOWN
        | libc::ENOPROTOOPT
        | libc::EHOSTDOWN
        | libc::EHOSTUNREACH
        | libc::ENETUNREACH
        | libc::EOPNOTSUPP
        | libc::ETIMEDOUT => AcceptError::Skip,
        #[cfg(target_os = "linux")]
        libc::ENONET => AcceptError::Skip,
        _ => AcceptError::Fatal,
    }
}

/// Accept a connection as a non-blocking, close-on-exec socket.
///
/// `Ok(None)` when no connection is pending; `EINTR` is retried.  Errors
/// are classified with [`classify_accept_error`].
pub fn accept_connection(listen_fd: c_int) -> ChopinResult<Option<c_int>> {
    loop {
        #[cfg(target_os = "linux")]
        let fd = unsafe {
            libc::accept4(
                listen_fd,
                ptr::null_mut(),
                ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let fd = unsafe { libc::accept(listen_fd, ptr::null_mut(), ptr::null_mut()) };

        if fd < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                _ if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
                _ => Err(err.into()),
            };
        }

        #[cfg(not(target_os = "linux"))]
        {
            // No accept4: set O_NONBLOCK / FD_CLOEXEC by hand.
            if let Err(err) = set_nonblocking_cloexec(fd) {
                unsafe { libc::close(fd) };
                return Err(err.into());
            }
            // SO_NOSIGPIPE on accepted socket (macOS has no MSG_NOSIGNAL)
            #[cfg(target_os = "macos")]
            unsafe {
                let one: c_int = 1;
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    &one as *const _ as *const c_void,
                    mem::size_of_val(&one) as socklen_t,
                );
            }
        }
        // TCP_NODELAY is inherited from the listener socket
        return Ok(Some(fd));
    }
}

/// Returns the peer address of a connected socket as an IPv6-mapped 16-byte key.
///
/// IPv4 addresses are returned as IPv4-mapped IPv6 (`::ffff:a.b.c.d`).
/// IPv6 addresses fill all 16 bytes directly.
/// Returns `[0u8; 16]` on any error (UNIX sockets, already-closed fds, etc.).
pub fn get_peer_addr(fd: c_int) -> [u8; 16] {
    unsafe {
        let mut storage: libc::sockaddr_storage = std::mem::zeroed();
        let mut addrlen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        if libc::getpeername(
            fd,
            &mut storage as *mut _ as *mut libc::sockaddr,
            &mut addrlen,
        ) < 0
        {
            return [0u8; 16];
        }
        match storage.ss_family as i32 {
            libc::AF_INET => {
                let sin = &*(&storage as *const _ as *const libc::sockaddr_in);
                let raw = sin.sin_addr.s_addr.to_ne_bytes(); // host byte order on all platforms
                let mut key = [0u8; 16];
                key[10] = 0xff;
                key[11] = 0xff;
                key[12..16].copy_from_slice(&raw);
                key
            }
            libc::AF_INET6 => {
                let sin6 = &*(&storage as *const _ as *const libc::sockaddr_in6);
                sin6.sin6_addr.s6_addr
            }
            _ => [0u8; 16],
        }
    }
}

// ---- Epoll Operations (Linux Only) ----

#[cfg(target_os = "linux")]
pub use linux_epoll::*;

#[cfg(target_os = "linux")]
mod linux_epoll {
    use super::*;
    pub use libc::{EPOLLERR, EPOLLET, EPOLLHUP, EPOLLIN, EPOLLOUT, EPOLLRDHUP, epoll_event};

    pub struct Epoll {
        pub fd: c_int,
    }

    impl Epoll {
        pub fn new() -> ChopinResult<Self> {
            unsafe {
                let fd = libc::epoll_create1(libc::EPOLL_CLOEXEC);
                if fd < 0 {
                    return Err(io::Error::last_os_error().into());
                }
                Ok(Self { fd })
            }
        }

        /// Add a file descriptor to epoll. We use Edge Triggered (EPOLLET) for high performance.
        pub fn add(&self, fd: c_int, token: u64, interests: i32) -> ChopinResult<()> {
            let mut event = epoll_event {
                events: (interests | EPOLLET) as u32,
                u64: token,
            };

            unsafe {
                if libc::epoll_ctl(self.fd, libc::EPOLL_CTL_ADD, fd, &mut event) < 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
            Ok(())
        }

        pub fn modify(&self, fd: c_int, token: u64, interests: i32) -> ChopinResult<()> {
            let mut event = epoll_event {
                events: (interests | EPOLLET) as u32,
                u64: token,
            };

            unsafe {
                if libc::epoll_ctl(self.fd, libc::EPOLL_CTL_MOD, fd, &mut event) < 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
            Ok(())
        }

        pub fn delete(&self, fd: c_int) -> ChopinResult<()> {
            unsafe {
                if libc::epoll_ctl(self.fd, libc::EPOLL_CTL_DEL, fd, ptr::null_mut()) < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::ENOENT) {
                        return Err(err.into());
                    }
                }
            }
            Ok(())
        }

        pub fn wait(&self, events: &mut [epoll_event], timeout_ms: i32) -> ChopinResult<usize> {
            unsafe {
                let res = libc::epoll_wait(
                    self.fd,
                    events.as_mut_ptr(),
                    events.len() as c_int,
                    timeout_ms,
                );

                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        return Ok(0);
                    }
                    return Err(err.into());
                }

                Ok(res as usize)
            }
        }
    }

    impl Drop for Epoll {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

// ---- Epoll/Kqueue Fallback for MacOS development ----
#[cfg(target_os = "macos")]
pub use macos_epoll::*;

#[cfg(target_os = "macos")]
mod macos_epoll {
    use super::*;
    use libc::{
        EV_ADD, EV_CLEAR, EV_DELETE, EV_ENABLE, EV_EOF, EV_ERROR, EV_RECEIPT, EVFILT_READ,
        EVFILT_WRITE, kevent, kqueue, timespec,
    };
    use std::ptr;

    #[allow(non_camel_case_types)]
    #[derive(Clone, Copy)]
    pub struct epoll_event {
        pub events: u32,
        pub u64: u64,
    }

    pub const EPOLLIN: i32 = 1;
    pub const EPOLLOUT: i32 = 4;
    /// Reported (never registered) on a read event carrying `EV_EOF`: the
    /// peer has shut down its sending side.
    pub const EPOLLRDHUP: i32 = 0x2000;
    /// Reported on an event carrying `EV_ERROR`.
    pub const EPOLLERR: i32 = 8;
    /// Not produced by kqueue (present for parity with Linux).
    pub const EPOLLHUP: i32 = 0x10;
    pub const EPOLLET: i32 = 1 << 31;

    pub struct Epoll {
        pub fd: c_int,
    }

    impl Epoll {
        pub fn new() -> ChopinResult<Self> {
            unsafe {
                let fd = kqueue();
                if fd < 0 {
                    return Err(io::Error::last_os_error().into());
                }
                if let Err(e) = set_cloexec(fd) {
                    libc::close(fd);
                    return Err(e.into());
                }
                Ok(Self { fd })
            }
        }

        /// Register `fd` for the filters in `interests` (`EPOLLIN` →
        /// `EVFILT_READ`, `EPOLLOUT` → `EVFILT_WRITE`).
        pub fn add(&self, fd: c_int, token: u64, interests: i32) -> ChopinResult<()> {
            const ADD: u16 = EV_ADD | EV_ENABLE | EV_CLEAR;
            let read = if (interests & EPOLLIN) != 0 { ADD } else { 0 };
            let write = if (interests & EPOLLOUT) != 0 { ADD } else { 0 };
            self.apply(fd, token, [read, write])
        }

        /// Make the registered filters for `fd` exactly `interests`: filters
        /// in `interests` are added (or updated), the others are deleted.
        ///
        /// kqueue keeps one knote per (fd, filter), so unlike `EPOLL_CTL_MOD`
        /// adding `EVFILT_READ` alone would leave a previously registered
        /// `EVFILT_WRITE` armed — producing a stream of spurious writable
        /// events (each delivered separately from the read event).
        pub fn modify(&self, fd: c_int, token: u64, interests: i32) -> ChopinResult<()> {
            self.set_interests(fd, token, interests)
        }

        /// Remove both filters for `fd` (missing filters are not an error).
        pub fn delete(&self, fd: c_int) -> ChopinResult<()> {
            self.apply(fd, 0, [EV_DELETE, EV_DELETE])
        }

        fn set_interests(&self, fd: c_int, token: u64, interests: i32) -> ChopinResult<()> {
            const ADD: u16 = EV_ADD | EV_ENABLE | EV_CLEAR;
            let read = if (interests & EPOLLIN) != 0 {
                ADD
            } else {
                EV_DELETE
            };
            let write = if (interests & EPOLLOUT) != 0 {
                ADD
            } else {
                EV_DELETE
            };
            self.apply(fd, token, [read, write])
        }

        /// Apply `[read_action, write_action]` in one `kevent` call
        /// (an action of `0` leaves that filter untouched).
        ///
        /// `EV_RECEIPT` makes the kernel report a per-change status in the
        /// eventlist (without draining pending events), so every change is
        /// attempted and an `ENOENT` from deleting a filter that was never
        /// registered can be told apart from a real failure.
        fn apply(&self, fd: c_int, token: u64, actions: [u16; 2]) -> ChopinResult<()> {
            let filters = [EVFILT_READ, EVFILT_WRITE];
            let mut changes = [unsafe { std::mem::zeroed::<kevent>() }; 2];
            let mut n = 0;
            for i in 0..2 {
                if actions[i] == 0 {
                    continue;
                }
                changes[n] = kevent {
                    ident: fd as usize,
                    filter: filters[i],
                    flags: actions[i] | EV_RECEIPT,
                    fflags: 0,
                    data: 0,
                    udata: token as *mut c_void,
                };
                n += 1;
            }
            let mut receipts = [unsafe { std::mem::zeroed::<kevent>() }; 2];

            let res = unsafe {
                libc::kevent(
                    self.fd,
                    changes.as_ptr(),
                    n as c_int,
                    receipts.as_mut_ptr(),
                    n as c_int,
                    ptr::null(),
                )
            };
            if res < 0 {
                return Err(io::Error::last_os_error().into());
            }
            for r in &receipts[..res as usize] {
                if (r.flags & EV_ERROR) != 0 && r.data != 0 {
                    let errno = r.data as i32;
                    let is_delete = actions[(r.filter == EVFILT_WRITE) as usize] == EV_DELETE;
                    if !(is_delete && errno == libc::ENOENT) {
                        return Err(io::Error::from_raw_os_error(errno).into());
                    }
                }
            }
            Ok(())
        }

        pub fn wait(&self, events: &mut [epoll_event], timeout_ms: i32) -> ChopinResult<usize> {
            const MAX_BATCH: usize = 128; // Stack-allocated buffer for kevents
            let mut kevents = [unsafe { std::mem::zeroed::<kevent>() }; MAX_BATCH];
            let batch_size = events.len().min(MAX_BATCH);

            let ts = if timeout_ms >= 0 {
                Some(timespec {
                    tv_sec: (timeout_ms / 1000) as libc::time_t,
                    tv_nsec: ((timeout_ms % 1000) * 1_000_000) as libc::c_long,
                })
            } else {
                None
            };

            let ts_ptr = match &ts {
                Some(t) => t as *const timespec,
                None => ptr::null(),
            };

            unsafe {
                let res = libc::kevent(
                    self.fd,
                    ptr::null(),
                    0,
                    kevents.as_mut_ptr(),
                    batch_size as c_int,
                    ts_ptr,
                );

                if res < 0 {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error() == Some(libc::EINTR) {
                        return Ok(0);
                    }
                    return Err(err.into());
                }

                let n = res as usize;
                for i in 0..n {
                    let mut ep_ev = 0;
                    if kevents[i].filter == EVFILT_READ {
                        ep_ev |= EPOLLIN;
                        if (kevents[i].flags & EV_EOF) != 0 {
                            ep_ev |= EPOLLRDHUP;
                        }
                    }
                    if kevents[i].filter == EVFILT_WRITE {
                        ep_ev |= EPOLLOUT;
                    }
                    if (kevents[i].flags & EV_ERROR) != 0 {
                        ep_ev |= EPOLLERR;
                    }
                    events[i] = epoll_event {
                        events: ep_ev as u32,
                        u64: kevents[i].udata as u64,
                    };
                }

                Ok(n)
            }
        }
    }

    impl Drop for Epoll {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

pub fn read_nonblocking(fd: c_int, buf: &mut [u8]) -> ChopinResult<usize> {
    unsafe {
        let res = libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len());
        if res < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                // Propagate as error so caller can distinguish from EOF (Ok(0))
                Err(err.into())
            } else {
                Err(err.into())
            }
        } else {
            // 0 bytes read on non-blocking means EOF (connection closed by peer)
            Ok(res as usize)
        }
    }
}

pub fn write_nonblocking(fd: c_int, buf: &[u8]) -> ChopinResult<usize> {
    unsafe {
        let res = libc::write(fd, buf.as_ptr() as *const c_void, buf.len());
        if res < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                Ok(0)
            } else {
                Err(err.into())
            }
        } else {
            Ok(res as usize)
        }
    }
}

// ---- File Operations for Zero-Copy Serving ----

/// Open a file in read-only mode (close-on-exec), returning its file descriptor.
pub fn open_file_readonly(path: &str) -> io::Result<c_int> {
    let c_path =
        std::ffi::CString::new(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    unsafe {
        let fd = libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }
}

/// Get the size in bytes of an open file descriptor using `fstat`.
pub fn file_size(fd: c_int) -> io::Result<u64> {
    unsafe {
        let mut stat: libc::stat = mem::zeroed();
        if libc::fstat(fd, &mut stat) < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(stat.st_size as u64)
        }
    }
}

/// Zero-copy sendfile: transfer data directly from a file descriptor to a socket
/// entirely within the kernel. Returns the number of bytes transferred, or 0 for
/// `EAGAIN`/`EWOULDBLOCK` (socket buffer full — wait for EPOLLOUT).
///
/// Returns `UnexpectedEof` when the file ends before `count` bytes were sent
/// (e.g. truncated after its length was taken): the response can never be
/// completed, and reporting it as "would block" would park the connection
/// waiting for a writable event that never comes.
///
/// # Safety
/// Both `socket_fd` and `file_fd` must be valid open file descriptors.
#[cfg(target_os = "linux")]
pub fn sendfile_nonblocking(
    socket_fd: c_int,
    file_fd: c_int,
    offset: &mut u64,
    count: u64,
) -> ChopinResult<usize> {
    unsafe {
        let mut off = *offset as libc::off_t;
        let res = libc::sendfile(socket_fd, file_fd, &mut off, count as libc::size_t);
        if res < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                Ok(0)
            } else {
                Err(err.into())
            }
        } else if res == 0 && count > 0 {
            Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())
        } else {
            *offset = off as u64;
            Ok(res as usize)
        }
    }
}

/// Zero-copy sendfile for macOS. macOS `sendfile` has a different signature:
/// `sendfile(fd, s, offset, &mut len, hdtr, flags)` where `fd` is the file
/// and `s` is the socket. `len` is in/out: pass desired count, get actual sent.
/// Same return contract as the Linux version (including `UnexpectedEof`).
#[cfg(target_os = "macos")]
pub fn sendfile_nonblocking(
    socket_fd: c_int,
    file_fd: c_int,
    offset: &mut u64,
    count: u64,
) -> ChopinResult<usize> {
    unsafe {
        let mut len = count as libc::off_t;
        let res = libc::sendfile(
            file_fd,
            socket_fd,
            *offset as libc::off_t,
            &mut len,
            ptr::null_mut(),
            0,
        );
        let sent = len as usize;
        if res < 0 {
            let err = io::Error::last_os_error();
            // macOS sendfile may return -1 with EAGAIN but still transfer some bytes
            if err.kind() == io::ErrorKind::WouldBlock {
                *offset += sent as u64;
                Ok(sent)
            } else {
                // Even on error, advance offset by whatever was sent
                *offset += sent as u64;
                if sent > 0 { Ok(sent) } else { Err(err.into()) }
            }
        } else if sent == 0 && count > 0 {
            // Success with nothing sent: the file is shorter than promised.
            Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())
        } else {
            *offset += sent as u64;
            Ok(sent)
        }
    }
}

/// Vectored write: write multiple buffers in a single syscall (scatter-gather I/O)
pub fn writev_nonblocking(fd: c_int, bufs: &[&[u8]]) -> ChopinResult<usize> {
    if bufs.is_empty() {
        return Ok(0);
    }

    // Build iovec array on stack (max 8 segments)
    let mut iovecs: [libc::iovec; 8] = unsafe { std::mem::zeroed() };
    let iov_count = bufs.len().min(8);

    for i in 0..iov_count {
        iovecs[i] = libc::iovec {
            iov_base: bufs[i].as_ptr() as *mut c_void,
            iov_len: bufs[i].len(),
        };
    }

    unsafe {
        let res = libc::writev(fd, iovecs.as_ptr(), iov_count as c_int);
        if res < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                Ok(0)
            } else {
                Err(err.into())
            }
        } else {
            Ok(res as usize)
        }
    }
}

// ---- io_uring Backend (Linux only, feature-gated) ----

#[cfg(all(target_os = "linux", feature = "io-uring"))]
pub mod uring {
    use libc::{c_int, c_long, c_uint, c_void};
    use std::io;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};

    // ---- io_uring syscall numbers (the same on every architecture) ----
    const SYS_IO_URING_SETUP: c_long = 425;
    const SYS_IO_URING_ENTER: c_long = 426;
    const SYS_IO_URING_REGISTER: c_long = 427;

    // ---- io_uring setup flags ----
    pub const IORING_SETUP_SQPOLL: u32 = 1 << 1;
    pub const IORING_SETUP_COOP_TASKRUN: u32 = 1 << 8;
    pub const IORING_SETUP_SINGLE_ISSUER: u32 = 1 << 12;

    // ---- io_uring enter flags ----
    const IORING_ENTER_GETEVENTS: c_uint = 1;
    const IORING_ENTER_SQ_WAKEUP: c_uint = 1 << 1;
    const IORING_ENTER_SQ_WAIT: c_uint = 1 << 2;

    // ---- io_uring op codes ----
    pub const IORING_OP_NOP: u8 = 0;
    pub const IORING_OP_READV: u8 = 1;
    pub const IORING_OP_WRITEV: u8 = 2;
    pub const IORING_OP_POLL_ADD: u8 = 6;
    pub const IORING_OP_READ_FIXED: u8 = 4;
    pub const IORING_OP_WRITE_FIXED: u8 = 5;
    pub const IORING_OP_READ: u8 = 22;
    pub const IORING_OP_WRITE: u8 = 23;
    pub const IORING_OP_ACCEPT: u8 = 13;
    pub const IORING_OP_ASYNC_CANCEL: u8 = 14;
    pub const IORING_OP_CLOSE: u8 = 19;
    pub const IORING_OP_SEND: u8 = 26;
    pub const IORING_OP_SPLICE: u8 = 30;
    pub const IORING_OP_SEND_ZC: u8 = 57;
    pub const IORING_OP_TIMEOUT: u8 = 11;

    // ---- io_uring SQE flags ----
    pub const IOSQE_FIXED_FILE: u8 = 1;
    pub const IOSQE_IO_LINK: u8 = 1 << 2;

    // ---- io_uring accept flags ----
    pub const IORING_ACCEPT_MULTISHOT: u16 = 1;

    // ---- io_uring poll flags (in `len` of a POLL_ADD SQE) ----
    pub const IORING_POLL_ADD_MULTI: u32 = 1;

    // ---- io_uring CQE flags ----
    pub const IORING_CQE_F_MORE: u32 = 1 << 1;

    // ---- io_uring SQ ring flags ----
    const IORING_SQ_NEED_WAKEUP: u32 = 1;

    // ---- io_uring register opcodes ----
    pub const IORING_REGISTER_BUFFERS: c_uint = 0;
    pub const IORING_UNREGISTER_BUFFERS: c_uint = 1;

    // ---- mmap offsets ----
    const IORING_OFF_SQ_RING: u64 = 0;
    const IORING_OFF_CQ_RING: u64 = 0x8000000;
    const IORING_OFF_SQES: u64 = 0x10000000;

    // ---- User-data encoding for operation type ----
    pub const OP_TYPE_ACCEPT: u8 = 0;
    pub const OP_TYPE_READ: u8 = 1;
    pub const OP_TYPE_WRITE: u8 = 2;
    pub const OP_TYPE_WRITEV: u8 = 3;
    pub const OP_TYPE_CLOSE: u8 = 4;
    pub const OP_TYPE_SENDFILE: u8 = 5;
    pub const OP_TYPE_SPLICE: u8 = 6;
    pub const OP_TYPE_TIMEOUT: u8 = 7;
    pub const OP_TYPE_POLL: u8 = 8;
    pub const OP_TYPE_CANCEL: u8 = 9;

    /// Sentinel connection index for accept operations
    pub const ACCEPT_CONN_IDX: u64 = 0x00FF_FFFF;

    /// Pack a completion tag: `generation << 32 | (conn_idx & 0xFF_FFFF) << 8 | op`.
    ///
    /// The slot generation lets the event loop drop completions that belong
    /// to a connection which has been closed (and its slot possibly reused)
    /// while the operation was in flight.
    #[inline(always)]
    pub fn encode_user_data(conn_idx: usize, generation: u32, op_type: u8) -> u64 {
        ((generation as u64) << 32) | (((conn_idx as u64) & 0x00FF_FFFF) << 8) | op_type as u64
    }

    /// Inverse of [`encode_user_data`]: `(conn_idx, generation, op_type)`.
    #[inline(always)]
    pub fn decode_user_data(user_data: u64) -> (usize, u32, u8) {
        let conn_idx = ((user_data >> 8) & 0x00FF_FFFF) as usize;
        let generation = (user_data >> 32) as u32;
        let op_type = (user_data & 0xFF) as u8;
        (conn_idx, generation, op_type)
    }

    // ---- Kernel ABI structures ----

    #[repr(C)]
    pub struct io_uring_sqe {
        pub opcode: u8,
        pub flags: u8,
        pub ioprio: u16,
        pub fd: i32,
        pub off_or_addr2: u64,   // union: off, addr2
        pub addr_or_splice: u64, // union: addr, splice_off_in
        pub len: u32,
        pub op_flags: u32, // union: rw_flags, fsync_flags, poll_events, etc.
        pub user_data: u64,
        pub buf_index_or_group: u16, // union: buf_index, buf_group
        pub personality: u16,
        pub splice_fd_in_or_file_index: i32, // union
        pub addr3: u64,
        pub __pad2: [u64; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct io_uring_cqe {
        pub user_data: u64,
        pub res: i32,
        pub flags: u32,
    }

    #[repr(C)]
    struct io_sqring_offsets {
        head: u32,
        tail: u32,
        ring_mask: u32,
        ring_entries: u32,
        flags: u32,
        dropped: u32,
        array: u32,
        resv1: u32,
        user_addr: u64,
    }

    #[repr(C)]
    struct io_cqring_offsets {
        head: u32,
        tail: u32,
        ring_mask: u32,
        ring_entries: u32,
        overflow: u32,
        cqes: u32,
        flags: u32,
        resv1: u32,
        user_addr: u64,
    }

    #[repr(C)]
    struct io_uring_params {
        sq_entries: u32,
        cq_entries: u32,
        flags: u32,
        sq_thread_cpu: u32,
        sq_thread_idle: u32,
        features: u32,
        wq_fd: u32,
        resv: [u32; 3],
        sq_off: io_sqring_offsets,
        cq_off: io_cqring_offsets,
    }

    /// Raw io_uring ring managing mmap'd SQ and CQ ring buffers.
    /// All operations are zero-allocation and operate on shared memory with the kernel.
    pub struct UringRing {
        ring_fd: c_int,

        // SQ ring pointers (mmap'd, shared with kernel)
        sq_ring_ptr: *mut u8,
        sq_ring_size: usize,
        sq_head: *const AtomicU32,
        sq_tail: *mut AtomicU32,
        sq_mask: u32,
        sq_flags: *const AtomicU32,
        sq_array: *mut u32,
        /// Tail of the SQEs handed out by [`get_sqe`](Self::get_sqe).  It is
        /// published to the kernel (`sq_tail`) only when submitting, so the
        /// kernel — an SQPOLL thread in particular — never sees an SQE before
        /// the caller has filled it in.
        sqe_tail: u32,
        /// The ring was set up with `IORING_SETUP_SQPOLL`: a kernel thread
        /// consumes submissions, `io_uring_enter` is only needed to wake it.
        sqpoll: bool,

        // SQE array (separate mmap)
        sqes_ptr: *mut io_uring_sqe,
        sqes_size: usize,
        sq_entries: u32,

        // CQ ring pointers (mmap'd alongside SQ ring or separate)
        cq_ring_ptr: *mut u8,
        cq_ring_size: usize,
        cq_head: *mut AtomicU32,
        cq_tail: *const AtomicU32,
        cq_mask: u32,
        cq_cqes: *const io_uring_cqe,
        cq_overflow: *const AtomicU32,
    }

    // SAFETY: UringRing is used single-threaded per worker (shared-nothing model).
    // The mmap'd memory is only accessed by the owning thread and the kernel.
    unsafe impl Send for UringRing {}

    impl UringRing {
        /// Create a new io_uring instance with the specified number of entries and flags.
        ///
        /// Common flags:
        /// - `IORING_SETUP_SQPOLL`: Kernel thread polls SQ ring (zero-syscall submission)
        /// - `IORING_SETUP_SINGLE_ISSUER`: Hint that only one thread submits (performance gain)
        /// - `IORING_SETUP_COOP_TASKRUN`: Cooperative task running (reduces IPIs)
        pub fn new(entries: u32, flags: u32) -> io::Result<Self> {
            let mut params: io_uring_params = unsafe { std::mem::zeroed() };
            params.flags = flags;

            // For SQPOLL: kernel thread sleeps after 1000ms idle, then needs wakeup
            if (flags & IORING_SETUP_SQPOLL) != 0 {
                params.sq_thread_idle = 1000;
            }

            let ring_fd = unsafe {
                libc::syscall(SYS_IO_URING_SETUP, entries, &mut params as *mut _) as c_int
            };
            if ring_fd < 0 {
                return Err(io::Error::last_os_error());
            }

            let sq_entries = params.sq_entries;
            let cq_entries = params.cq_entries;

            // mmap SQ ring
            let sq_ring_size =
                params.sq_off.array as usize + (sq_entries as usize) * std::mem::size_of::<u32>();
            let sq_ring_ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    sq_ring_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_POPULATE,
                    ring_fd,
                    IORING_OFF_SQ_RING as libc::off_t,
                ) as *mut u8
            };
            if sq_ring_ptr == libc::MAP_FAILED as *mut u8 {
                unsafe {
                    libc::close(ring_fd);
                }
                return Err(io::Error::last_os_error());
            }

            // mmap CQ ring
            let cq_ring_size = params.cq_off.cqes as usize
                + (cq_entries as usize) * std::mem::size_of::<io_uring_cqe>();
            let cq_ring_ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    cq_ring_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_POPULATE,
                    ring_fd,
                    IORING_OFF_CQ_RING as libc::off_t,
                ) as *mut u8
            };
            if cq_ring_ptr == libc::MAP_FAILED as *mut u8 {
                unsafe {
                    libc::munmap(sq_ring_ptr as *mut c_void, sq_ring_size);
                    libc::close(ring_fd);
                }
                return Err(io::Error::last_os_error());
            }

            // mmap SQE array
            let sqes_size = (sq_entries as usize) * std::mem::size_of::<io_uring_sqe>();
            let sqes_ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    sqes_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_POPULATE,
                    ring_fd,
                    IORING_OFF_SQES as libc::off_t,
                ) as *mut io_uring_sqe
            };
            if sqes_ptr == libc::MAP_FAILED as *mut io_uring_sqe {
                unsafe {
                    libc::munmap(cq_ring_ptr as *mut c_void, cq_ring_size);
                    libc::munmap(sq_ring_ptr as *mut c_void, sq_ring_size);
                    libc::close(ring_fd);
                }
                return Err(io::Error::last_os_error());
            }

            // Extract ring pointers from offsets
            let sq_head =
                unsafe { sq_ring_ptr.add(params.sq_off.head as usize) as *const AtomicU32 };
            let sq_tail = unsafe { sq_ring_ptr.add(params.sq_off.tail as usize) as *mut AtomicU32 };
            let sq_mask_val =
                unsafe { *(sq_ring_ptr.add(params.sq_off.ring_mask as usize) as *const u32) };
            let sq_flags =
                unsafe { sq_ring_ptr.add(params.sq_off.flags as usize) as *const AtomicU32 };
            let sq_array = unsafe { sq_ring_ptr.add(params.sq_off.array as usize) as *mut u32 };

            let cq_head = unsafe { cq_ring_ptr.add(params.cq_off.head as usize) as *mut AtomicU32 };
            let cq_tail =
                unsafe { cq_ring_ptr.add(params.cq_off.tail as usize) as *const AtomicU32 };
            let cq_mask_val =
                unsafe { *(cq_ring_ptr.add(params.cq_off.ring_mask as usize) as *const u32) };
            let cq_cqes =
                unsafe { cq_ring_ptr.add(params.cq_off.cqes as usize) as *const io_uring_cqe };
            let cq_overflow =
                unsafe { cq_ring_ptr.add(params.cq_off.overflow as usize) as *const AtomicU32 };

            Ok(Self {
                ring_fd,
                sq_ring_ptr,
                sq_ring_size,
                sq_head,
                sq_tail,
                sq_mask: sq_mask_val,
                sq_flags,
                sq_array,
                sqe_tail: unsafe { (*sq_tail).load(Ordering::Relaxed) },
                sqpoll: (flags & IORING_SETUP_SQPOLL) != 0,
                sqes_ptr,
                sqes_size,
                sq_entries,
                cq_ring_ptr,
                cq_ring_size,
                cq_head,
                cq_tail,
                cq_mask: cq_mask_val,
                cq_cqes,
                cq_overflow,
            })
        }

        /// Free SQE slots: entries neither handed out nor consumed yet.
        #[inline(always)]
        fn sq_space(&self) -> u32 {
            let head = unsafe { (*self.sq_head).load(Ordering::Acquire) };
            self.sq_entries - self.sqe_tail.wrapping_sub(head)
        }

        /// Get the next available SQE slot (zeroed).  When the SQ ring is
        /// full, what is queued is submitted first to make room; `None` only
        /// if that fails.
        #[inline(always)]
        pub fn get_sqe(&mut self) -> Option<&mut io_uring_sqe> {
            if self.sq_space() == 0 {
                self.make_room();
                if self.sq_space() == 0 {
                    return None;
                }
            }
            let idx = self.sqe_tail & self.sq_mask;
            // Write the SQE index into the SQ array
            unsafe {
                *self.sq_array.add(idx as usize) = idx;
            }
            let sqe = unsafe { &mut *self.sqes_ptr.add(idx as usize) };
            // Zero-init the SQE
            unsafe {
                ptr::write_bytes(sqe as *mut io_uring_sqe, 0, 1);
            }
            self.sqe_tail = self.sqe_tail.wrapping_add(1);
            Some(sqe)
        }

        #[cold]
        fn make_room(&self) {
            if self.sqpoll {
                self.publish_sqes();
                let _ = self.enter(0, 0, IORING_ENTER_SQ_WAIT | self.sq_wakeup_flag());
            } else {
                let _ = self.submit();
            }
        }

        /// Make every SQE handed out so far visible to the kernel.
        #[inline(always)]
        fn publish_sqes(&self) {
            unsafe {
                (*self.sq_tail).store(self.sqe_tail, Ordering::Release);
            }
        }

        /// SQEs published or handed out but not consumed by the kernel yet.
        #[inline(always)]
        fn unsubmitted(&self) -> u32 {
            let head = unsafe { (*self.sq_head).load(Ordering::Acquire) };
            self.sqe_tail.wrapping_sub(head)
        }

        /// `IORING_ENTER_SQ_WAKEUP` when the SQPOLL thread has gone to sleep.
        #[inline(always)]
        fn sq_wakeup_flag(&self) -> c_uint {
            if !self.sqpoll {
                return 0;
            }
            // Order the tail store before reading the flags (as liburing).
            std::sync::atomic::fence(Ordering::SeqCst);
            let flags = unsafe { (*self.sq_flags).load(Ordering::Relaxed) };
            if (flags & IORING_SQ_NEED_WAKEUP) != 0 {
                IORING_ENTER_SQ_WAKEUP
            } else {
                0
            }
        }

        /// `io_uring_enter`.  `EINTR`, and `EAGAIN` / `EBUSY` (out of
        /// resources, or completions must be reaped first), are reported as
        /// nothing done: the caller reaps completions and tries again.
        #[inline]
        fn enter(&self, to_submit: u32, min_complete: u32, flags: c_uint) -> io::Result<usize> {
            let ret = unsafe {
                libc::syscall(
                    SYS_IO_URING_ENTER,
                    self.ring_fd,
                    to_submit,
                    min_complete,
                    flags,
                    ptr::null::<c_void>(),
                    0usize, // sigset size
                ) as c_int
            };
            if ret < 0 {
                let err = io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::EINTR | libc::EAGAIN | libc::EBUSY) => Ok(0),
                    _ => Err(err),
                };
            }
            Ok(ret as usize)
        }

        /// Submit all pending SQEs to the kernel. Returns number of SQEs submitted.
        /// In SQPOLL mode no syscall is needed unless the polling thread has
        /// to be woken up.
        #[inline]
        pub fn submit(&self) -> io::Result<usize> {
            self.publish_sqes();
            let to_submit = self.unsubmitted();
            if self.sqpoll {
                let wakeup = self.sq_wakeup_flag();
                if wakeup != 0 {
                    self.enter(0, 0, wakeup)?;
                }
                return Ok(to_submit as usize);
            }
            if to_submit == 0 {
                return Ok(0);
            }
            self.enter(to_submit, 0, 0)
        }

        /// Submit all pending SQEs and wait for at least `min_complete` CQEs.
        /// This is the primary blocking call in the event loop.
        #[inline]
        pub fn submit_and_wait(&self, min_complete: u32) -> io::Result<usize> {
            self.publish_sqes();
            let to_submit = if self.sqpoll { 0 } else { self.unsubmitted() };
            self.enter(
                to_submit,
                min_complete,
                IORING_ENTER_GETEVENTS | self.sq_wakeup_flag(),
            )
        }

        /// Non-blocking peek at the next CQE. Returns None if no completions available.
        #[inline(always)]
        pub fn peek_cqe(&self) -> Option<io_uring_cqe> {
            let head = unsafe { (*self.cq_head).load(Ordering::Acquire) };
            let tail = unsafe { (*self.cq_tail).load(Ordering::Acquire) };
            if head == tail {
                return None;
            }
            let idx = head & self.cq_mask;
            let cqe = unsafe { *self.cq_cqes.add(idx as usize) };
            Some(cqe)
        }

        /// Advance the CQ head by `count` entries after processing CQEs.
        #[inline(always)]
        pub fn advance_cq(&self, count: u32) {
            let head = unsafe { (*self.cq_head).load(Ordering::Relaxed) };
            unsafe { (*self.cq_head).store(head.wrapping_add(count), Ordering::Release) };
        }

        /// Check for CQ overflow (kernel dropped CQEs).
        #[inline]
        pub fn cq_overflow(&self) -> u32 {
            unsafe { (*self.cq_overflow).load(Ordering::Relaxed) }
        }

        /// Register pre-allocated buffers with the ring for OP_READ_FIXED/OP_WRITE_FIXED.
        pub fn register_buffers(&self, iovecs: &[libc::iovec]) -> io::Result<()> {
            let ret = unsafe {
                libc::syscall(
                    SYS_IO_URING_REGISTER,
                    self.ring_fd,
                    IORING_REGISTER_BUFFERS,
                    iovecs.as_ptr(),
                    iovecs.len() as c_uint,
                ) as c_int
            };
            if ret < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Get the ring file descriptor (for probing features).
        pub fn fd(&self) -> c_int {
            self.ring_fd
        }
    }

    impl Drop for UringRing {
        fn drop(&mut self) {
            unsafe {
                libc::munmap(self.sqes_ptr as *mut c_void, self.sqes_size);
                libc::munmap(self.cq_ring_ptr as *mut c_void, self.cq_ring_size);
                libc::munmap(self.sq_ring_ptr as *mut c_void, self.sq_ring_size);
                libc::close(self.ring_fd);
            }
        }
    }

    // ---- SQE Preparation Helpers ----
    // All inline, zero-allocation, write directly into SQE memory.

    /// Prepare an accept SQE. The accepted fd is returned in the CQE res field.
    #[inline(always)]
    pub fn prep_accept(sqe: &mut io_uring_sqe, listen_fd: i32, user_data: u64) {
        sqe.opcode = IORING_OP_ACCEPT;
        sqe.fd = listen_fd;
        sqe.user_data = user_data;
        // addr=NULL, addrlen=NULL → don't care about peer address
    }

    /// Prepare a multi-shot accept SQE (kernel ≥5.19).
    /// Generates one CQE per accepted connection without re-submission.
    /// CQE will have IORING_CQE_F_MORE flag set if more accepts will follow.
    #[inline(always)]
    pub fn prep_accept_multishot(sqe: &mut io_uring_sqe, listen_fd: i32, user_data: u64) {
        sqe.opcode = IORING_OP_ACCEPT;
        sqe.fd = listen_fd;
        sqe.user_data = user_data;
        sqe.ioprio = IORING_ACCEPT_MULTISHOT;
        // accept4() flags: accepted sockets are non-blocking and close-on-exec.
        sqe.op_flags = (libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC) as u32;
    }

    /// `struct __kernel_timespec` (64-bit fields on every architecture).
    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub struct KernelTimespec {
        pub tv_sec: i64,
        pub tv_nsec: i64,
    }

    /// Prepare a relative timeout SQE: it completes (with `-ETIME`) once
    /// `*ts` has elapsed.  The kernel reads `*ts` when it consumes the SQE,
    /// which may be after this call returns (SQPOLL), so it must stay valid
    /// and unchanged until the timeout completes.
    #[inline(always)]
    pub fn prep_timeout(sqe: &mut io_uring_sqe, ts: *const KernelTimespec, user_data: u64) {
        sqe.opcode = IORING_OP_TIMEOUT;
        sqe.fd = -1;
        sqe.addr_or_splice = ts as u64;
        sqe.len = 1;
        sqe.off_or_addr2 = 0; // completion count: 0 = pure timeout
        sqe.op_flags = 0; // relative
        sqe.user_data = user_data;
    }

    /// Prepare a multishot poll SQE: a completion (flagged
    /// `IORING_CQE_F_MORE` while the poll stays armed) each time `fd` is
    /// woken up with one of `events` — edge-like, unlike a one-shot poll,
    /// which completes at once while any of the events (or `POLLRDHUP`,
    /// which io_uring always adds) is pending.
    #[inline(always)]
    pub fn prep_poll_multishot(sqe: &mut io_uring_sqe, fd: i32, events: u32, user_data: u64) {
        sqe.opcode = IORING_OP_POLL_ADD;
        sqe.fd = fd;
        // `poll32_events`; the kernel swaps its 16-bit halves on big endian.
        sqe.op_flags = if cfg!(target_endian = "big") {
            events.rotate_left(16)
        } else {
            events
        };
        sqe.len = IORING_POLL_ADD_MULTI;
        sqe.user_data = user_data;
    }

    /// Prepare a cancellation of the request whose user data is `target`.
    /// The cancelled request completes (with `-ECANCELED`, unless it was
    /// already completing); the cancel itself completes separately.
    #[inline(always)]
    pub fn prep_cancel(sqe: &mut io_uring_sqe, target: u64, user_data: u64) {
        sqe.opcode = IORING_OP_ASYNC_CANCEL;
        sqe.fd = -1;
        sqe.addr_or_splice = target;
        sqe.user_data = user_data;
    }

    /// `true` when `fd` is writable right now (`poll(2)`, no waiting).
    pub fn is_writable(fd: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, 0) == 1 && (pfd.revents & libc::POLLOUT) != 0 }
    }

    /// `true` when the socket `fd` has received bytes that have not been read.
    pub fn has_unread_input(fd: i32) -> bool {
        let mut n: c_int = 0;
        unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) == 0 && n > 0 }
    }

    /// Prepare a read SQE. Reads into the buffer at `buf_ptr` up to `len` bytes.
    #[inline(always)]
    pub fn prep_read(sqe: &mut io_uring_sqe, fd: i32, buf_ptr: *mut u8, len: u32, user_data: u64) {
        sqe.opcode = IORING_OP_READ;
        sqe.fd = fd;
        sqe.addr_or_splice = buf_ptr as u64;
        sqe.len = len;
        sqe.user_data = user_data;
    }

    /// Prepare a read from a pre-registered buffer (A.4: fixed buffers).
    /// `buf_index` is the index into the array passed to `register_buffers()`.
    #[inline(always)]
    pub fn prep_read_fixed(
        sqe: &mut io_uring_sqe,
        fd: i32,
        buf_ptr: *mut u8,
        len: u32,
        offset: u64,
        buf_index: u16,
        user_data: u64,
    ) {
        sqe.opcode = IORING_OP_READ_FIXED;
        sqe.fd = fd;
        sqe.addr_or_splice = buf_ptr as u64;
        sqe.len = len;
        sqe.off_or_addr2 = offset;
        sqe.buf_index_or_group = buf_index;
        sqe.user_data = user_data;
    }

    /// Prepare a write SQE.
    #[inline(always)]
    pub fn prep_write(
        sqe: &mut io_uring_sqe,
        fd: i32,
        buf_ptr: *const u8,
        len: u32,
        user_data: u64,
    ) {
        sqe.opcode = IORING_OP_WRITE;
        sqe.fd = fd;
        sqe.addr_or_splice = buf_ptr as u64;
        sqe.len = len;
        sqe.user_data = user_data;
    }

    /// Prepare a write from a pre-registered buffer (A.4: fixed buffers).
    #[inline(always)]
    pub fn prep_write_fixed(
        sqe: &mut io_uring_sqe,
        fd: i32,
        buf_ptr: *const u8,
        len: u32,
        offset: u64,
        buf_index: u16,
        user_data: u64,
    ) {
        sqe.opcode = IORING_OP_WRITE_FIXED;
        sqe.fd = fd;
        sqe.addr_or_splice = buf_ptr as u64;
        sqe.len = len;
        sqe.off_or_addr2 = offset;
        sqe.buf_index_or_group = buf_index;
        sqe.user_data = user_data;
    }

    /// Prepare a writev SQE (scatter-gather write).
    #[inline(always)]
    pub fn prep_writev(
        sqe: &mut io_uring_sqe,
        fd: i32,
        iovecs: *const libc::iovec,
        iov_count: u32,
        user_data: u64,
    ) {
        sqe.opcode = IORING_OP_WRITEV;
        sqe.fd = fd;
        sqe.addr_or_splice = iovecs as u64;
        sqe.len = iov_count;
        sqe.user_data = user_data;
    }

    /// Prepare a close SQE (async close — avoids blocking).
    #[inline(always)]
    pub fn prep_close(sqe: &mut io_uring_sqe, fd: i32, user_data: u64) {
        sqe.opcode = IORING_OP_CLOSE;
        sqe.fd = fd;
        sqe.user_data = user_data;
    }

    /// Prepare a NOP SQE (useful for testing / wakeup).
    #[inline(always)]
    pub fn prep_nop(sqe: &mut io_uring_sqe, user_data: u64) {
        sqe.opcode = IORING_OP_NOP;
        sqe.user_data = user_data;
    }

    /// Prepare a splice SQE (A.5: zero-copy sendfile via io_uring).
    /// Splices `len` bytes from `fd_in` (at `off_in`) into `fd_out`.
    /// Use `-1` for `off_in` to read from the current file position.
    #[inline(always)]
    pub fn prep_splice(
        sqe: &mut io_uring_sqe,
        fd_in: i32,
        off_in: i64,
        fd_out: i32,
        off_out: i64,
        len: u32,
        user_data: u64,
    ) {
        sqe.opcode = IORING_OP_SPLICE;
        sqe.fd = fd_out;
        sqe.addr_or_splice = off_in as u64; // splice_off_in
        sqe.len = len;
        sqe.off_or_addr2 = off_out as u64;
        sqe.splice_fd_in_or_file_index = fd_in;
        sqe.user_data = user_data;
    }
}
