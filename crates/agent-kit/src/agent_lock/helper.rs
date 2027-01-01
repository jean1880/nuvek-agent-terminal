use std::ffi::CString;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use agent_core::agent_lock::{Orders, CONNECT_PORTS, DNS_PORT, READY};
use landlock::{
    Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope, ABI,
};

const FAILED: u8 = 125;
const CLOSED_PORT: u16 = 1;
const X32_CALLS: u32 = 0x4000_0000;

#[cfg(target_arch = "x86_64")]
const ARCHITECTURE: Option<u32> = Some(0xC000_003E);
#[cfg(target_arch = "aarch64")]
const ARCHITECTURE: Option<u32> = Some(0xC000_00B7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const ARCHITECTURE: Option<u32> = None;

const REFUSED_CALLS: [libc::c_long; 8] = [
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_keyctl,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
];

const NUMBER_AT: u32 = 0;
const ARCHITECTURE_AT: u32 = 4;
const ARGUMENTS_AT: u32 = 16;

/// Returns a filter instruction without a jump.
fn plain(code: u32, k: u32) -> libc::sock_filter {
    jump(code, k, 0, 0)
}

/// Returns a filter instruction.
fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// Loads one 32-bit word of the call.
fn load(at: u32) -> libc::sock_filter {
    plain(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, at)
}

/// Returns the offset of an argument's low half.
fn argument(index: u32) -> u32 {
    ARGUMENTS_AT + index * 8
}

/// Returns the call filter: which sockets can be made, and calls that go round the other limits.
fn call_filter(architecture: u32) -> Vec<libc::sock_filter> {
    const EQUAL: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const AT_LEAST: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
    const ANY_BIT: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
    const AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
    const KIND_BITS: u32 = 0xf;
    let refuse = |errno: i32| {
        plain(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | errno as u32,
        )
    };
    let allow = || plain(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW);
    let refused = || refuse(libc::EPERM);
    let mut out = vec![
        load(ARCHITECTURE_AT),
        jump(EQUAL, architecture, 1, 0),
        refused(),
        load(NUMBER_AT),
        jump(AT_LEAST, X32_CALLS, 0, 1),
        refused(),
    ];
    for call in REFUSED_CALLS {
        out.push(jump(EQUAL, call as u32, 0, 1));
        out.push(refuse(libc::ENOSYS));
    }
    for (call, flags) in [
        (libc::SYS_sendto, 3),
        (libc::SYS_sendmsg, 2),
        (libc::SYS_sendmmsg, 3),
    ] {
        out.extend([
            jump(EQUAL, call as u32, 0, 4),
            load(argument(flags)),
            jump(ANY_BIT, libc::MSG_FASTOPEN as u32, 0, 1),
            refused(),
            allow(),
        ]);
    }
    out.extend([
        jump(EQUAL, libc::SYS_ioctl as u32, 0, 5),
        load(argument(1)),
        jump(EQUAL, libc::TIOCSTI as u32, 1, 0),
        jump(EQUAL, libc::TIOCLINUX as u32, 0, 1),
        refused(),
        allow(),
    ]);
    out.extend([jump(EQUAL, libc::SYS_socket as u32, 1, 0), allow()]);
    out.extend([
        load(argument(0)),
        jump(EQUAL, libc::AF_UNIX as u32, 0, 1),
        allow(),
        jump(EQUAL, libc::AF_NETLINK as u32, 0, 4),
        load(argument(2)),
        jump(EQUAL, libc::NETLINK_ROUTE as u32, 0, 1),
        allow(),
        refused(),
        jump(EQUAL, libc::AF_INET as u32, 2, 0),
        jump(EQUAL, libc::AF_INET6 as u32, 1, 0),
        refuse(libc::EAFNOSUPPORT),
        load(argument(1)),
        plain(AND, KIND_BITS),
    ]);
    for (kind, protocol) in [
        (libc::SOCK_STREAM, libc::IPPROTO_TCP),
        (libc::SOCK_DGRAM, libc::IPPROTO_UDP),
    ] {
        out.extend([
            jump(EQUAL, kind as u32, 0, 5),
            load(argument(2)),
            jump(EQUAL, 0, 1, 0),
            jump(EQUAL, protocol as u32, 0, 1),
            allow(),
            refused(),
        ]);
    }
    out.push(refused());
    out
}

/// Applies the call filter to this process.
fn filter_calls() -> Result<(), String> {
    let architecture = ARCHITECTURE.ok_or("this processor is not supported")?;
    let mut filter = call_filter(architecture);
    let program = libc::sock_fprog {
        len: filter
            .len()
            .try_into()
            .map_err(|_| "the call filter is too long")?,
        filter: filter.as_mut_ptr(),
    };
    let done = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                std::ptr::from_ref(&program),
            ) == 0
    };
    done.then_some(())
        .ok_or_else(|| format!("the call filter: {}", std::io::Error::last_os_error()))
}

/// Applies the Landlock layer: network ports, and no socket or signal to the outside.
fn limit_reach() -> Result<(), String> {
    let build = || -> Result<RulesetStatus, landlock::RulesetError> {
        let mut rules = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessNet::from_all(ABI::V4))?
            .scope(Scope::from_all(ABI::V6))?
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(AccessFs::ResolveUnix)?
            .handle_access(AccessNet::ConnectSendUdp)?
            .create()?
            .add_rule(NetPort::new(0, AccessNet::BindTcp))?
            .add_rule(NetPort::new(DNS_PORT, AccessNet::ConnectSendUdp))?;
        for port in CONNECT_PORTS {
            rules = rules.add_rule(NetPort::new(port, AccessNet::ConnectTcp))?;
        }
        Ok(rules.restrict_self()?.ruleset)
    };
    match build() {
        Ok(RulesetStatus::NotEnforced) => {
            Err("this kernel's Landlock does not enforce the limits".to_owned())
        }
        Ok(_) => Ok(()),
        Err(e) => Err(format!("this kernel's Landlock is too old: {e}")),
    }
}

/// Returns whether a path is missing, or is read and found empty.
fn holds_nothing(path: &Path) -> bool {
    let empty = match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::read_dir(path).map(|mut all| all.next().is_none()),
        Ok(meta) if meta.is_file() => std::fs::read(path).map(|bytes| bytes.is_empty()),
        Ok(_) => Ok(false),
        Err(e) => Err(e),
    };
    empty.unwrap_or_else(|e| e.kind() == ErrorKind::NotFound)
}

/// Checks the folders: each writable one is the one checked outside, the rest is closed.
fn check_folders(orders: &Orders) -> Result<(), String> {
    for folder in &orders.folders {
        let same = std::fs::symlink_metadata(&folder.path).is_ok_and(|meta| {
            meta.is_dir() && meta.dev() == folder.device && meta.ino() == folder.inode
        });
        if !same {
            return Err(format!("{} changed while the lock was set up", folder.path));
        }
    }
    let table = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|e| format!("the lock's own folders could not be read: {e}"))?;
    if let Some(path) = orders.unexpected_writable(&table) {
        return Err(format!("{path} is writable in the lock"));
    }
    for path in &orders.hidden {
        if !holds_nothing(Path::new(path)) {
            return Err(format!("{path} is not hidden in the lock"));
        }
    }
    for path in ["/", "/usr", "/etc"] {
        let probe = Path::new(path).join(".agent-terminal-lock-check");
        if std::fs::create_dir(&probe).is_ok() {
            return Err(format!("{path} can be written in the lock"));
        }
    }
    Ok(())
}

/// Checks that connections the limits do not allow are refused by the system.
fn check_reach() -> Result<(), String> {
    let closed = SocketAddr::from((Ipv4Addr::LOCALHOST, CLOSED_PORT));
    let tried = TcpStream::connect_timeout(&closed, Duration::from_secs(1));
    if !tried.is_err_and(|e| e.kind() == ErrorKind::PermissionDenied) {
        return Err("a connection to another port is not refused".to_owned());
    }
    let other = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_MPTCP) };
    if other >= 0 {
        unsafe { libc::close(other) };
        return Err("another kind of connection is not refused".to_owned());
    }
    Ok(())
}

/// Returns whether a command names a program the system can start.
fn can_start(program: &str) -> bool {
    let runs = |path: &Path| {
        path.is_file()
            && CString::new(path.as_os_str().as_encoded_bytes())
                .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) } == 0)
    };
    if program.contains('/') {
        return runs(Path::new(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| runs(&dir.join(program))))
}

/// Finishes the lock around this process and checks it.
fn finish(orders: &Orders) -> Result<(), String> {
    if unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) } != 0 {
        return Err("open files could not be closed".to_owned());
    }
    check_folders(orders)?;
    limit_reach()?;
    filter_calls()?;
    check_reach()?;
    if !can_start(&orders.command[0]) {
        return Err(format!("{} cannot be started in it", orders.command[0]));
    }
    Ok(())
}

/// Runs the helper inside the lock: finishes it, checks it, then becomes the agent.
pub fn main(args: impl IntoIterator<Item = String>) -> u8 {
    use std::os::unix::process::CommandExt;
    let orders = match Orders::parse(args).and_then(|orders| finish(&orders).map(|()| orders)) {
        Ok(orders) => orders,
        Err(why) => {
            eprintln!("{why}");
            return FAILED;
        }
    };
    if orders.check {
        println!("{READY}");
        return 0;
    }
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
    let error = std::process::Command::new(&orders.command[0])
        .args(&orders.command[1..])
        .exec();
    eprintln!("{} did not start: {error}", orders.command[0]);
    FAILED
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the filter on one call and returns its answer.
    fn answer(architecture: u32, call: libc::c_long, arguments: [u64; 6]) -> u32 {
        let program = call_filter(ARCHITECTURE.expect("supported"));
        let word = |at: u32| match at {
            NUMBER_AT => call as u32,
            ARCHITECTURE_AT => architecture,
            at => arguments[((at - ARGUMENTS_AT) / 8) as usize] as u32,
        };
        let (mut at, mut value) = (0usize, 0u32);
        loop {
            let step = program[at];
            at += 1;
            let code = u32::from(step.code);
            let goes = match code {
                c if c == libc::BPF_LD | libc::BPF_W | libc::BPF_ABS => {
                    value = word(step.k);
                    continue;
                }
                c if c == libc::BPF_ALU | libc::BPF_AND | libc::BPF_K => {
                    value &= step.k;
                    continue;
                }
                c if c == libc::BPF_RET | libc::BPF_K => return step.k,
                c if c == libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K => value == step.k,
                c if c == libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K => value >= step.k,
                c if c == libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K => value & step.k != 0,
                other => panic!("unknown instruction {other}"),
            };
            at += usize::from(if goes { step.jt } else { step.jf });
        }
    }

    fn socket(family: i32, kind: i32, protocol: i32) -> u32 {
        answer(
            ARCHITECTURE.expect("supported"),
            libc::SYS_socket,
            [family as u64, kind as u64, protocol as u64, 0, 0, 0],
        )
    }

    #[test]
    fn only_an_empty_or_missing_path_counts_as_hidden() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tmp");
        let at = |name: &str| tmp.path().join(name);
        std::fs::write(at("empty"), "").expect("file");
        std::fs::write(at("full"), "x").expect("file");
        std::fs::write(at("closed"), "x").expect("file");
        std::fs::set_permissions(at("closed"), std::fs::Permissions::from_mode(0o000))
            .expect("chmod");
        std::fs::create_dir(at("folder")).expect("dir");
        for (name, hidden) in [
            ("missing", true),
            ("empty", true),
            ("folder", true),
            ("full", false),
            ("closed", false),
        ] {
            assert_eq!(holds_nothing(&at(name)), hidden, "{name}");
        }
        assert!(!holds_nothing(tmp.path()), "a folder with files");
        assert!(!holds_nothing(Path::new("/dev/null")), "a device");
    }

    #[test]
    fn only_plain_tcp_udp_local_and_route_sockets_are_made() {
        let cloexec = libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        for (family, kind, protocol) in [
            (libc::AF_UNIX, libc::SOCK_STREAM, 0),
            (libc::AF_INET, libc::SOCK_STREAM | cloexec, 0),
            (libc::AF_INET6, libc::SOCK_STREAM, libc::IPPROTO_TCP),
            (libc::AF_INET, libc::SOCK_DGRAM | cloexec, libc::IPPROTO_UDP),
            (libc::AF_INET6, libc::SOCK_DGRAM, 0),
            (libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE),
        ] {
            let got = socket(family, kind, protocol);
            assert_eq!(got, libc::SECCOMP_RET_ALLOW, "{family} {kind} {protocol}");
        }
        for (family, kind, protocol) in [
            (libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_MPTCP),
            (libc::AF_INET, libc::SOCK_STREAM, libc::IPPROTO_SCTP),
            (libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_ICMP),
            (libc::AF_INET, libc::SOCK_RAW, 0),
            (libc::AF_NETLINK, libc::SOCK_RAW, libc::NETLINK_ROUTE + 4),
            (libc::AF_VSOCK, libc::SOCK_STREAM, 0),
            (libc::AF_PACKET, libc::SOCK_RAW, 0),
        ] {
            let got = socket(family, kind, protocol);
            assert_ne!(got, libc::SECCOMP_RET_ALLOW, "{family} {kind} {protocol}");
        }
    }

    #[test]
    fn calls_that_go_round_the_limits_are_refused_and_others_are_not() {
        let own = ARCHITECTURE.expect("supported");
        let open = libc::MSG_FASTOPEN as u64;
        for (call, flags) in [
            (libc::SYS_sendto, 3),
            (libc::SYS_sendmsg, 2),
            (libc::SYS_sendmmsg, 3),
        ] {
            let mut arguments = [0; 6];
            assert_eq!(answer(own, call, arguments), libc::SECCOMP_RET_ALLOW);
            arguments[flags] = open | 0x4000;
            assert_ne!(answer(own, call, arguments), libc::SECCOMP_RET_ALLOW);
        }
        for (request, allowed) in [
            (libc::TIOCSTI as u64, false),
            (libc::TIOCSTI as u64 | 1 << 32, false),
            (libc::TIOCLINUX as u64, false),
            (libc::TCGETS as u64, true),
        ] {
            let got = answer(own, libc::SYS_ioctl, [0, request, 0, 0, 0, 0]);
            assert_eq!(got == libc::SECCOMP_RET_ALLOW, allowed, "{request:#x}");
        }
        for call in REFUSED_CALLS {
            assert_ne!(answer(own, call, [0; 6]), libc::SECCOMP_RET_ALLOW);
        }
        for call in [
            libc::SYS_read,
            libc::SYS_clone3,
            libc::SYS_connect,
            libc::SYS_execve,
        ] {
            assert_eq!(answer(own, call, [0; 6]), libc::SECCOMP_RET_ALLOW);
            assert_ne!(answer(0x4000_0003, call, [0; 6]), libc::SECCOMP_RET_ALLOW);
        }
        assert_ne!(
            answer(own, i64::from(X32_CALLS) + 41, [0; 6]),
            libc::SECCOMP_RET_ALLOW
        );
    }
}
