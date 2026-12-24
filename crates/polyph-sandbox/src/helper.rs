//! The helper that runs inside the sandbox (`polyph-sandbox-exec`, also
//! reachable as `polyph __sandbox`). Modes:
//!
//! - `forward --sock S --port P -- cmd...`: inside a private network
//!   namespace, listen on 127.0.0.1:P and forward to the daemon's proxy at
//!   Unix socket S, then run `cmd` and exit with its status.
//! - `landlock --proxy-port P --write DIR... --hide PATH... -- cmd...`:
//!   restrict this process with Landlock (writes only to DIRs, no reads of
//!   PATHs, TCP connects only to port P, and, from Landlock ABI 6, no abstract Unix sockets or signals
//!   outside the sandbox) and a seccomp filter (no Unix sockets but
//!   connected pairs, no network sockets but TCP, see [`apply_seccomp`]), then run `cmd`; the
//!   restriction is inherited by everything it spawns.
//! - `lowil --write DIR... -- cmd...` (Windows): label DIRs low integrity
//!   and run `cmd` at low integrity level, so it can write only there.
//! - `probe write PATH | read PATH | connect HOST:PORT | udp HOST:PORT | proxy HOST:PORT | unix PATH |
//!   socketpair [stream|seqpacket|dgram|raw] | landlock | landlock-net |
//!   seccomp`: self-test
//!   probes; exit 0 when the action succeeded, 3 when blocked. `unix @NAME`
//!   is an abstract socket.
//!
//! `forward` and `landlock` run `cmd` without the variables in
//! [`crate::IPC_ENV`], which point at the person's session bus, agents and
//! display servers (SEC-14).

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub const BLOCKED: i32 = 3;

pub fn main_with_args(args: Vec<String>) -> i32 {
    let mode = args.first().map(String::as_str).unwrap_or_default();
    let rest = args.get(1..).unwrap_or_default().to_vec();
    match mode {
        "forward" => forward(rest),
        "landlock" => landlock(rest),
        "lowil" => lowil(rest),
        "probe" => probe(rest),
        _ => {
            eprintln!("usage: polyph-sandbox-exec forward|landlock|lowil|probe ...");
            2
        }
    }
}

fn split_cmd(args: &[String]) -> (Vec<String>, Vec<String>) {
    match args.iter().position(|a| a == "--") {
        Some(i) => (args[..i].to_vec(), args[i + 1..].to_vec()),
        None => (args.to_vec(), vec![]),
    }
}

fn opt(flags: &[String], name: &str) -> Option<String> {
    flags.iter().position(|a| a == name).and_then(|i| flags.get(i + 1)).cloned()
}

/// Marks every descriptor above 2 close-on-exec (SEC-14): a descriptor the
/// daemon or its parent left inheritable (a socket, a credential file) must
/// not reach the command. The helper's own stay usable until it starts the
/// command; std opens all of them close-on-exec anyway. Bubblewrap passes
/// such descriptors on to the helper, so `forward` does this too.
#[cfg(unix)]
#[allow(unsafe_code)]
fn close_inherited_fds() {
    #[cfg(target_os = "linux")]
    // SAFETY: close_range with CLOSE_RANGE_CLOEXEC only sets a flag; nothing
    // is closed under code that owns a descriptor.
    if unsafe { libc::syscall(libc::SYS_close_range, 3_u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) } == 0 {
        return;
    }
    // Kernels before 5.11, and macOS: each open descriptor in turn.
    let dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    let fds: Vec<libc::c_int> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).filter(|fd| *fd > 2).collect())
        .unwrap_or_default();
    for fd in fds {
        // SAFETY: F_SETFD only sets a flag; a descriptor closed meanwhile
        // (the directory listing's own) gives EBADF, which is fine.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}

#[cfg(not(unix))]
fn close_inherited_fds() {}

/// Detach from the controlling terminal so an agent cannot inject input
/// (TIOCSTI) into the person's session (SEC-14/KAO-106).
#[cfg(unix)]
#[allow(unsafe_code)]
fn detach_session() {
    // SAFETY: setsid(2) has no preconditions that Rust can violate here.
    unsafe { libc::setsid() };
}

#[cfg(not(unix))]
fn detach_session() {}
fn run_child(cmd: &[String]) -> i32 {
    let Some(prog) = cmd.first() else {
        eprintln!("no command given");
        return 2;
    };
    let mut c = std::process::Command::new(prog);
    c.args(&cmd[1..]);
    for k in crate::IPC_ENV {
        c.env_remove(k);
    }
    match c.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cannot run {prog}: {e}");
            127
        }
    }
}

fn lowil(args: Vec<String>) -> i32 {
    let (flags, cmd) = split_cmd(&args);
    let writable: Vec<std::path::PathBuf> = flags
        .iter()
        .enumerate()
        .filter(|(_, f)| *f == "--write")
        .filter_map(|(i, _)| flags.get(i + 1).map(std::path::PathBuf::from))
        .collect();
    #[cfg(windows)]
    {
        match crate::lowil::run(&writable, &cmd) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("sandbox: {e}");
                126
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (writable, cmd);
        eprintln!("lowil works only on Windows");
        2
    }
}

#[cfg(unix)]
fn forward(args: Vec<String>) -> i32 {
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    close_inherited_fds();
    let (flags, cmd) = split_cmd(&args);
    let (Some(sock), Some(port)) = (opt(&flags, "--sock"), opt(&flags, "--port").and_then(|p| p.parse::<u16>().ok()))
    else {
        eprintln!("forward needs --sock and --port");
        return 2;
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on 127.0.0.1:{port}: {e}");
            return 2;
        }
    };
    std::thread::spawn(move || {
        for c in listener.incoming().flatten() {
            let sock = sock.clone();
            std::thread::spawn(move || {
                let Ok(u) = UnixStream::connect(&sock) else { return };
                let (Ok(mut c2), Ok(mut u2)) = (c.try_clone(), u.try_clone()) else { return };
                let mut c = c;
                let mut u = u;
                let t = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c2, &mut u2);
                    let _ = u2.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut u, &mut c);
                let _ = c.shutdown(std::net::Shutdown::Write);
                let _ = t.join();
            });
        }
    });
    detach_session();
    if let Err(e) = apply_seccomp(false) {
        eprintln!("sandbox: {e}; refusing to run without the seccomp filter");
        return BLOCKED;
    }
    run_child(&cmd)
}

#[cfg(not(unix))]
fn forward(_args: Vec<String>) -> i32 {
    eprintln!("forward mode needs Unix sockets");
    2
}

/// What to grant reads on so that everything but `hidden` is readable.
/// Landlock can only allow, so a folder holding a hidden path is replaced by
/// what is in it, level by level. Links are left out: what they point to is
/// granted where it lies, unless it is hidden. Anything created later in such
/// a folder itself (not deeper) cannot be read.
#[cfg(target_os = "linux")]
fn readable(dir: &std::path::Path, hidden: &[std::path::PathBuf], out: &mut Vec<std::path::PathBuf>) {
    if hidden.iter().any(|h| dir.starts_with(h)) {
        return;
    }
    if !hidden.iter().any(|h| h.starts_with(dir)) {
        out.push(dir.to_path_buf());
        return;
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !e.file_type().is_ok_and(|t| t.is_symlink()) {
            readable(&e.path(), hidden, out);
        }
    }
}

/// Restricts this process with Landlock. With `proxy_port`, it is an error
/// when the kernel cannot limit TCP (before Linux 6.7, SEC-15).
#[cfg(target_os = "linux")]
fn apply_landlock(writable: &[String], hidden: &[String], proxy_port: Option<u16>) -> Result<bool, String> {
    use landlock::{
        ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus, Scope,
    };
    let abi = ABI::V5;
    // Landlock ABI 6 (Linux 6.12): no connecting to abstract Unix sockets
    // and no signals outside the sandbox. Older kernels skip this (best
    // effort); the seccomp filter refuses Unix sockets there too.
    let mut rs = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .and_then(|r| r.scope(Scope::from_all(ABI::V6)))
        .map_err(|e| e.to_string())?;
    if proxy_port.is_some() {
        rs = rs
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessNet::ConnectTcp | AccessNet::BindTcp)
            .map_err(|e| format!("this kernel cannot limit the network (Linux 6.7 or later is needed): {e}"))?
            .set_compatibility(CompatLevel::BestEffort);
    }
    let mut created = rs.create().map_err(|e| e.to_string())?;
    let hidden: Vec<std::path::PathBuf> =
        hidden.iter().filter_map(|h| std::path::Path::new(h).canonicalize().ok()).collect();
    let mut read = vec![];
    readable(std::path::Path::new("/"), &hidden, &mut read);
    // Names stay listable everywhere, as in the folders split up above.
    let root = PathFd::new("/").map_err(|e| e.to_string())?;
    created = created.add_rule(PathBeneath::new(root, AccessFs::ReadDir)).map_err(|e| e.to_string())?;
    let rules = read
        .iter()
        .map(|p| (p.as_path(), AccessFs::from_read(abi)))
        .chain(writable.iter().map(String::as_str).chain(["/dev"]).map(|w| (w.as_ref(), AccessFs::from_all(abi))));
    for (path, access) in rules {
        // Gone meanwhile, or not ours to open: not granted.
        let Ok(fd) = PathFd::new(path) else { continue };
        let access = if path.is_dir() { access } else { access & AccessFs::from_file(abi) };
        created = created.add_rule(PathBeneath::new(fd, access)).map_err(|e| e.to_string())?;
    }
    if let Some(p) = proxy_port {
        created = created.add_rule(NetPort::new(p, AccessNet::ConnectTcp)).map_err(|e| e.to_string())?;
    }
    let status = created.restrict_self().map_err(|e| e.to_string())?;
    Ok(!matches!(status.ruleset, RulesetStatus::NotEnforced))
}

/// A seccomp filter for sandboxed modes (SEC-14/KAO-106). It keeps an agent
/// from host IPC and terminal injection: `socket(AF_UNIX)` and
/// `socketpair(AF_UNIX)` of any type but `SOCK_STREAM` and `SOCK_SEQPACKET`
/// fail with `EACCES`, `io_uring_setup` (which can create sockets without
/// `socket`) with `ENOSYS`, and `ioctl` requests `TIOCSTI`/`TIOCLINUX` fail
/// with `EPERM`. Seccomp cannot read the address a socket connects to, so
/// this refuses every Unix socket, not only those outside: connected stream
/// and seqpacket pairs (`socketpair`, which pipes between processes use)
/// still work.
///
/// With `tcp_only`, for Landlock, which limits only TCP connections: sockets
/// for any other network protocol (UDP, raw, MPTCP, vsock and so on) fail with
/// `EACCES`, and so does sending data with `MSG_FASTOPEN`, which connects
/// without `connect`. Netlink stays, which programs use to list interfaces.
///
/// Other architectures' system calls (32-bit `int 0x80`) end the
/// process.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
pub fn apply_seccomp(tcp_only: bool) -> Result<(), String> {
    use std::collections::BTreeMap;

    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
        TargetArch,
    };
    let e = |e: seccompiler::BackendError| e.to_string();
    let unix = || SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, libc::AF_UNIX as u64);
    // A Unix pair of any type but stream and seqpacket: Linux turns
    // `SOCK_RAW` into a datagram socket, which can `sendto` any datagram
    // socket by path (journald, `/dev/log`, `$NOTIFY_SOCKET`). The type is
    // the low four bits (`SOCK_TYPE_MASK`); the rest are flags.
    let mut pairs = vec![];
    for ty in (0..=0xf_u64).filter(|t| ![libc::SOCK_STREAM as u64, libc::SOCK_SEQPACKET as u64].contains(t)) {
        let kind = SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::MaskedEq(0xf), ty).map_err(e)?;
        pairs.push(SeccompRule::new(vec![unix().map_err(e)?, kind]).map_err(e)?);
    }
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(e)?;
    let build = |rules: Vec<(i64, Vec<SeccompRule>)>, errno: i32| -> Result<BpfProgram, String> {
        let mut map: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        for (nr, r) in rules {
            // x32 calls (x86_64 numbers with bit 30 set) are checked too.
            if cfg!(target_arch = "x86_64") {
                map.insert(nr | 0x4000_0000, r.clone());
            }
            map.insert(nr, r);
        }
        let f = SeccompFilter::new(map, SeccompAction::Allow, SeccompAction::Errno(errno as u32), arch).map_err(e)?;
        f.try_into().map_err(|x: seccompiler::BackendError| x.to_string())
    };
    let mut socket = vec![SeccompRule::new(vec![unix().map_err(e)?]).map_err(e)?];
    let mut calls = vec![];
    if tcp_only {
        let arg = |n: u8, op: SeccompCmpOp, v: i32| {
            SeccompCondition::new(n, SeccompCmpArgLen::Dword, op, v as u64).map_err(e)
        };
        let ne = SeccompCmpOp::Ne;
        // Neither IP nor netlink (Unix sockets have their own rule).
        let families = [libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK, libc::AF_UNIX];
        let other = families.iter().map(|f| arg(0, ne.clone(), *f)).collect::<Result<Vec<_>, _>>()?;
        socket.push(SeccompRule::new(other).map_err(e)?);
        for family in [libc::AF_INET, libc::AF_INET6] {
            for ty in (0..=0xf).filter(|t| *t != libc::SOCK_STREAM) {
                let kind = arg(1, SeccompCmpOp::MaskedEq(0xf), ty)?;
                socket.push(SeccompRule::new(vec![arg(0, SeccompCmpOp::Eq, family)?, kind]).map_err(e)?);
            }
            // Streams that are not TCP: MPTCP, SCTP.
            let stream =
                vec![arg(0, SeccompCmpOp::Eq, family)?, arg(2, ne.clone(), 0)?, arg(2, ne.clone(), libc::IPPROTO_TCP)?];
            socket.push(SeccompRule::new(stream).map_err(e)?);
        }
        let fast = libc::MSG_FASTOPEN;
        for (nr, flags) in [(libc::SYS_sendto, 3), (libc::SYS_sendmsg, 2), (libc::SYS_sendmmsg, 3)] {
            let rule = SeccompRule::new(vec![arg(flags, SeccompCmpOp::MaskedEq(fast as u64), fast)?]).map_err(e)?;
            calls.push((nr, vec![rule]));
        }
    }
    calls.extend([(libc::SYS_socket, socket), (libc::SYS_socketpair, pairs)]);
    let sockets = build(calls, libc::EACCES)?;
    let uring = build(vec![(libc::SYS_io_uring_setup, vec![])], libc::ENOSYS)?;
    // TIOCSTI (0x5412) types into the controlling terminal; TIOCLINUX (0x541C)
    // can paste/select in the console. Deny only these requests.
    #[allow(clippy::unnecessary_cast)]
    let tiocsti_req = libc::TIOCSTI as u64;
    let tiocsti = SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, tiocsti_req).map_err(e)?;
    #[allow(clippy::unnecessary_cast)]
    let tioclinux_req = libc::TIOCLINUX as u64;
    let tioclinux = SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, tioclinux_req).map_err(e)?;
    let ioctls = build(
        vec![(
            libc::SYS_ioctl,
            vec![SeccompRule::new(vec![tiocsti]).map_err(e)?, SeccompRule::new(vec![tioclinux]).map_err(e)?],
        )],
        libc::EPERM,
    )?;
    for p in [&sockets, &uring, &ioctls] {
        seccompiler::apply_filter(p).map_err(|x| x.to_string())?;
    }
    Ok(())
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64"))))]
pub fn apply_seccomp(_tcp_only: bool) -> Result<(), String> {
    Err("no seccomp filter for this platform".into())
}

#[cfg(not(target_os = "linux"))]
fn apply_landlock(_writable: &[String], _hidden: &[String], _proxy_port: Option<u16>) -> Result<bool, String> {
    Err("Landlock exists only on Linux".into())
}

fn landlock(args: Vec<String>) -> i32 {
    let (flags, cmd) = split_cmd(&args);
    let all = |name: &str| -> Vec<String> {
        flags.as_chunks::<2>().0.iter().filter(|w| w[0] == name).map(|w| w[1].clone()).collect()
    };
    let port = opt(&flags, "--proxy-port").and_then(|p| p.parse().ok());
    close_inherited_fds();
    detach_session();
    match apply_landlock(&all("--write"), &all("--hide"), port) {
        Ok(true) => {
            if let Err(e) = apply_seccomp(true) {
                eprintln!(
                    "sandbox: no seccomp filter ({e}); the agent can still reach host IPC (the session bus, \
                     ssh-agent, docker.sock) over Unix sockets, and the network over UDP"
                );
            }
            run_child(&cmd)
        }
        Ok(false) => {
            eprintln!("this kernel does not enforce Landlock; refusing to run unsandboxed");
            BLOCKED
        }
        Err(e) => {
            eprintln!("Landlock setup failed: {e}");
            BLOCKED
        }
    }
}

fn probe(args: Vec<String>) -> i32 {
    let what = args.first().map(String::as_str).unwrap_or_default();
    let target = args.get(1).cloned().unwrap_or_default();
    let ok = match what {
        "write" => std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&target)
            .and_then(|mut f| f.write_all(b"probe"))
            .is_ok(),
        "read" => std::fs::read(&target).is_ok(),
        "udp" => udp_answered(&target),
        #[cfg(target_os = "linux")]
        "fastopen" => fast_open(&target),
        "connect" => TcpStream::connect_timeout(
            &match target.parse() {
                Ok(a) => a,
                Err(_) => return 2,
            },
            Duration::from_secs(3),
        )
        .is_ok(),
        "proxy" => proxy_connect(&target),
        "unix" => unix_connect(&target),
        "socketpair" => match target.as_str() {
            "" | "stream" => socket_pair(),
            kind => unix_pair(kind),
        },
        "landlock" => apply_landlock(&[], &[], None).unwrap_or(false),
        "landlock-net" => apply_landlock(&[], &[], Some(1)).unwrap_or(false),
        // The filter applies and refuses a Unix socket and datagram pairs
        // (`SOCK_RAW` pairs are datagram pairs) afterwards; stream and
        // seqpacket pairs still work.
        "seccomp" => {
            apply_seccomp(false).is_ok()
                && unix_socket_refused()
                && socket_pair()
                && unix_pair("seqpacket")
                && !unix_pair("dgram")
                && !unix_pair("raw")
        }
        _ => return 2,
    };
    if ok { 0 } else { BLOCKED }
}

/// Whether a UDP message to `target` gets an answer.
fn udp_answered(target: &str) -> bool {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| {
            s.set_read_timeout(Some(Duration::from_secs(1)))?;
            s.send_to(b"probe", target)?;
            s.recv_from(&mut [0u8; 16])
        })
        .is_ok()
}

/// Whether TCP fast open sends (and so connects) to `target` (`IPv4:PORT`).
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn fast_open(target: &str) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let Ok(to) = target.parse::<std::net::SocketAddrV4>() else { return false };
    // SAFETY: plain system call; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return false;
    }
    // SAFETY: `fd` is a new descriptor owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: to.port().to_be(),
        sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(to.ip().octets()) },
        sin_zero: [0; 8],
    };
    let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `addr` and the one-byte buffer are valid for the call.
    let sent = unsafe {
        libc::sendto(fd.as_raw_fd(), b"x".as_ptr().cast(), 1, libc::MSG_FASTOPEN, std::ptr::from_ref(&addr).cast(), len)
    };
    sent == 1
}

/// Connects to the Unix socket at `target` (`@name`: abstract, Linux only).
#[cfg(unix)]
fn unix_connect(target: &str) -> bool {
    use std::os::unix::net::UnixStream;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(name) = target.strip_prefix('@') {
        use std::os::linux::net::SocketAddrExt;
        return std::os::unix::net::SocketAddr::from_abstract_name(name)
            .and_then(|a| UnixStream::connect_addr(&a))
            .is_ok();
    }
    UnixStream::connect(target).is_ok()
}

#[cfg(not(unix))]
fn unix_connect(_target: &str) -> bool {
    false
}

/// Whether this process may not create a Unix socket.
#[cfg(unix)]
fn unix_socket_refused() -> bool {
    std::os::unix::net::UnixDatagram::unbound().is_err()
}

#[cfg(not(unix))]
fn unix_socket_refused() -> bool {
    false
}

/// A connected pair of Unix stream sockets, as pipes between processes use.
#[cfg(unix)]
fn socket_pair() -> bool {
    std::os::unix::net::UnixStream::pair()
        .and_then(|(mut a, mut b)| {
            a.write_all(b"x")?;
            let mut buf = [0u8; 1];
            b.read_exact(&mut buf)
        })
        .is_ok()
}

#[cfg(not(unix))]
fn socket_pair() -> bool {
    false
}

/// A connected pair of Unix sockets of type `kind` (`stream`, `seqpacket`,
/// `dgram` or `raw`), one byte sent through it.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn unix_pair(kind: &str) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let ty = match kind {
        "stream" => libc::SOCK_STREAM,
        "seqpacket" => libc::SOCK_SEQPACKET,
        "dgram" => libc::SOCK_DGRAM,
        "raw" => libc::SOCK_RAW,
        _ => return false,
    };
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `fds` is a valid array of two ints for the kernel to fill.
    if unsafe { libc::socketpair(libc::AF_UNIX, ty | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: socketpair succeeded, so both are new descriptors owned here.
    let (a, b) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let mut buf = [0u8; 1];
    // SAFETY: valid descriptors and one-byte buffers that outlive the calls.
    let (sent, got) = unsafe {
        (
            libc::send(a.as_raw_fd(), b"x".as_ptr().cast(), 1, 0),
            libc::recv(b.as_raw_fd(), buf.as_mut_ptr().cast(), 1, 0),
        )
    };
    sent == 1 && got == 1
}

#[cfg(not(target_os = "linux"))]
fn unix_pair(kind: &str) -> bool {
    match kind {
        "stream" => socket_pair(),
        _ => false,
    }
}

/// CONNECT through the proxy named in HTTPS_PROXY; true when it answered 200.
fn proxy_connect(target: &str) -> bool {
    let Ok(url) = std::env::var("HTTPS_PROXY") else { return false };
    let addr = url.trim_start_matches("http://").trim_end_matches('/');
    let Ok(mut s) = TcpStream::connect(addr) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    if s.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 32];
    let n = s.read(&mut buf).unwrap_or(0);
    buf[..n].starts_with(b"HTTP/1.1 200")
}
