//! Keeps `--secret` values across daemon restarts without writing them to
//! disk. They live in a memfd (memory with no path) that the daemon hands to
//! systemd's file descriptor store for its unit (`FDSTORE=1`). systemd hands
//! the same memfd to the next daemon of the unit (`LISTEN_FDS`), after a
//! `systemctl restart` or a crash, and drops it when the unit is stopped.
//! The daemon rewrites the memfd in place whenever the set of secrets
//! changes, so systemd's copy always holds the current values.
//!
//! Without systemd (`lb serve` in a terminal) there is no store and secrets
//! live and die with the daemon. `NoStore` says why a daemon has none, for
//! the `secrets_lost` error, `/health` and `lb doctor`.
//!
//! systemd keeps the store across `systemctl restart`, a crash with
//! `Restart=`, `daemon-reload` and `daemon-reexec` (checked on 245, 249,
//! 255 and 257); names in the store (`FDNAME`) need 227 or newer.

use std::collections::{BTreeMap, HashMap};

/// `--secret` values of unfinished jobs, by job id.
pub type Secrets = HashMap<String, BTreeMap<String, String>>;

/// The name the memfd has in systemd's store (`FDNAME`).
pub const FD_NAME: &str = "lb-secrets";

/// Environment variables of the systemd protocols this uses. Jobs on the
/// daemon's own machine must not inherit them.
pub const SYSTEMD_ENV: [&str; 5] = [
    "NOTIFY_SOCKET",
    "LISTEN_PID",
    "LISTEN_FDS",
    "LISTEN_FDNAMES",
    "FDSTORE",
];

/// Why a daemon has no secret store, so `--secret` values of queued jobs
/// die with it.
#[derive(Clone, Debug)]
pub struct NoStore {
    /// Why, to follow "its --secret values were not kept: ".
    pub why: String,
    /// It runs under systemd and should have one: `lb doctor` flags it.
    pub broken: bool,
}

impl NoStore {
    /// The daemon wasn't started by systemd (`lb serve` in a terminal, or
    /// an in-process daemon in tests).
    pub fn outside_systemd() -> NoStore {
        NoStore {
            why: "this daemon doesn't run under systemd, which is what keeps them across restarts (`lb init` installs its unit); a daemon run by hand keeps them in its memory only".into(),
            broken: false,
        }
    }

    fn old_unit() -> NoStore {
        NoStore {
            why: "this daemon's systemd unit has no NotifyAccess=main, so systemd can't keep them (a unit from an older lb: `lb init --keep-config` installs the current one)".into(),
            broken: true,
        }
    }
}

/// The store a daemon got, or why it has none.
pub type Keeping = Result<SecretStore, NoStore>;

/// For `/health`: `systemd` (values outlive restarts), `none` (run by hand,
/// as intended) or `unavailable` (run by systemd but without a store), and
/// a sentence saying what that means.
pub fn describe(k: &Keeping) -> (&'static str, String) {
    match k {
        Ok(_) => (
            "systemd",
            "--secret values of queued jobs outlive a daemon restart or crash, in memory in systemd's file descriptor store (not a `systemctl --user stop`)".into(),
        ),
        Err(n) => (
            if n.broken { "unavailable" } else { "none" },
            format!(
                "--secret values of queued jobs are lost when the daemon restarts (`secrets_lost`): {}",
                n.why
            ),
        ),
    }
}

/// Why a job's values were not in the store a daemon started with.
pub fn lost_reason(k: &Keeping) -> String {
    match k {
        Ok(s) if s.inherited() => "the store systemd handed back held none for this job".into(),
        Ok(_) => "systemd had no store from the last daemon: it was stopped (`systemctl --user stop`), not restarted, or it ran without the store".into(),
        Err(n) => n.why.clone(),
    }
}

/// Whether systemd started this process itself (not a shell inside some
/// unit): `SYSTEMD_EXEC_PID` (systemd 248+) is our pid, or, before that,
/// `INVOCATION_ID` is set and our parent is the service manager.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn run_by_systemd(
    exec_pid: Option<&str>,
    invocation_id: bool,
    manager_pid: Option<&str>,
    me: u32,
    parent: u32,
) -> bool {
    let num = |v: Option<&str>| v.and_then(|v| v.parse::<u32>().ok());
    if let Some(pid) = num(exec_pid) {
        return pid == me;
    }
    invocation_id && (parent == 1 || num(manager_pid) == Some(parent))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MAGIC: &[u8; 4] = b"LBS1";

/// Frame the secrets as `LBS1`, a little-endian u64 length, then JSON.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn encode(secrets: &Secrets) -> Vec<u8> {
    let json = serde_json::to_vec(secrets).unwrap_or_default();
    let mut buf = Vec::with_capacity(12 + json.len());
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&(json.len() as u64).to_le_bytes());
    buf.extend_from_slice(&json);
    buf
}

/// The secrets in `buf`, or `None` if it holds no complete frame (bytes
/// after the frame are ignored).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn decode(buf: &[u8]) -> Option<Secrets> {
    let rest = buf.strip_prefix(MAGIC)?;
    let len = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
    let json = rest.get(8..8usize.checked_add(usize::try_from(len).ok()?)?)?;
    serde_json::from_slice(json).ok()
}

/// Which inherited fd (if any) is our store, per the `sd_listen_fds`
/// protocol: fds start at 3, `LISTEN_FDNAMES` names them in order, and they
/// are ours only if `LISTEN_PID` is our pid.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn listen_fd(
    pid: Option<&str>,
    me: u32,
    fds: Option<&str>,
    names: Option<&str>,
) -> Option<(i32, usize)> {
    if pid?.parse::<u32>().ok()? != me {
        return None;
    }
    let n: usize = fds?.parse().ok()?;
    let names: Vec<&str> = names.unwrap_or("").split(':').collect();
    let i = (0..n).find(|&i| names.get(i) == Some(&FD_NAME))?;
    Some((3 + i as i32, n))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{FD_NAME, NoStore, Secrets, decode, encode, listen_fd, run_by_systemd};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::fs::FileExt;

    /// The memfd that holds the secrets.
    pub struct SecretStore {
        file: File,
        /// systemd handed it back from the last daemon.
        inherited: bool,
    }

    impl SecretStore {
        /// A new, empty store. It is close-on-exec, so jobs never inherit it.
        pub fn memfd() -> io::Result<SecretStore> {
            let fd = unsafe { libc::memfd_create(c"lb-secrets".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(SecretStore {
                file: unsafe { File::from_raw_fd(fd) },
                inherited: false,
            })
        }

        /// Another handle on the same memory, as systemd hands it to the
        /// next daemon (for tests).
        pub fn try_clone(&self) -> io::Result<SecretStore> {
            Ok(SecretStore {
                file: self.file.try_clone()?,
                inherited: true,
            })
        }

        /// It came from the last daemon (through systemd), not new.
        pub fn inherited(&self) -> bool {
            self.inherited
        }

        /// The store systemd kept from the last daemon of this unit, or a new
        /// one handed to systemd now; or why there is none.
        pub fn from_systemd() -> Result<SecretStore, NoStore> {
            let got = SecretStore::find_systemd();
            match &got {
                Ok(s) if s.inherited => {
                    tracing::info!("got the --secret store back from systemd")
                }
                Ok(_) => tracing::info!(
                    "keeping --secret values across restarts in systemd's file descriptor store"
                ),
                Err(n) if n.broken => {
                    tracing::warn!("--secret values won't survive a restart: {}", n.why)
                }
                Err(n) => tracing::info!("--secret values won't survive a restart: {}", n.why),
            }
            got
        }

        fn find_systemd() -> Result<SecretStore, NoStore> {
            let env = |k: &str| std::env::var(k).ok();
            let pid = env("LISTEN_PID");
            if let Some((fd, n)) = listen_fd(
                pid.as_deref(),
                std::process::id(),
                env("LISTEN_FDS").as_deref(),
                env("LISTEN_FDNAMES").as_deref(),
            ) {
                // Inherited fds aren't close-on-exec; keep them from jobs.
                for other in 3..3 + n as RawFd {
                    unsafe { libc::fcntl(other, libc::F_SETFD, libc::FD_CLOEXEC) };
                }
                return Ok(SecretStore {
                    file: unsafe { File::from_raw_fd(fd) },
                    inherited: true,
                });
            }
            let Some(socket) = env("NOTIFY_SOCKET") else {
                let by_systemd = run_by_systemd(
                    env("SYSTEMD_EXEC_PID").as_deref(),
                    env("INVOCATION_ID").is_some(),
                    env("MANAGERPID").as_deref(),
                    std::process::id(),
                    std::os::unix::process::parent_id(),
                );
                return Err(if by_systemd {
                    NoStore::old_unit()
                } else {
                    NoStore::outside_systemd()
                });
            };
            let broken = |why: String| NoStore { why, broken: true };
            let store = SecretStore::memfd()
                .map_err(|e| broken(format!("this daemon cannot make a memfd for them ({e})")))?;
            notify_fd_store(&socket, store.file.as_raw_fd())
                .map_err(|e| broken(format!("this daemon cannot hand them to systemd ({e})")))?;
            Ok(store)
        }

        /// What the store holds; empty if it holds nothing readable.
        pub fn load(&self) -> Secrets {
            let len = self.file.metadata().map(|m| m.len()).unwrap_or(0);
            let mut buf = vec![0; usize::try_from(len).unwrap_or(0)];
            if self.file.read_exact_at(&mut buf, 0).is_err() {
                return Secrets::new();
            }
            decode(&buf).unwrap_or_default()
        }

        /// Replace what the store holds. The frame carries its own length,
        /// so a daemon that dies between the write and the truncate leaves
        /// a store that still reads right.
        pub fn save(&self, secrets: &Secrets) -> io::Result<()> {
            let buf = encode(secrets);
            self.file.write_all_at(&buf, 0)?;
            self.file.set_len(buf.len() as u64)
        }
    }

    /// Send `FDSTORE=1` with `fd` to systemd's notify socket (a path, or an
    /// abstract name starting with `@`).
    fn notify_fd_store(socket: &str, fd: RawFd) -> io::Result<()> {
        let msg = format!("FDSTORE=1\nFDNAME={FD_NAME}");
        let sock = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if sock < 0 {
            return Err(io::Error::last_os_error());
        }
        let sock = unsafe { std::os::fd::OwnedFd::from_raw_fd(sock) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let (name, abstract_name) = match socket.strip_prefix('@') {
            Some(n) => (n.as_bytes(), true),
            None => (socket.as_bytes(), false),
        };
        let start = usize::from(abstract_name);
        if name.is_empty() || start + name.len() >= addr.sun_path.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bad NOTIFY_SOCKET",
            ));
        }
        for (i, b) in name.iter().enumerate() {
            addr.sun_path[start + i] = *b as libc::c_char;
        }
        let addr_len = std::mem::size_of::<libc::sa_family_t>()
            + start
            + name.len()
            + usize::from(!abstract_name);
        let mut iov = libc::iovec {
            iov_base: msg.as_ptr() as *mut libc::c_void,
            iov_len: msg.len(),
        };
        let fd_len = std::mem::size_of::<RawFd>() as u32;
        let space = unsafe { libc::CMSG_SPACE(fd_len) } as usize;
        // u64s keep the control buffer aligned for cmsghdr.
        let mut control = vec![0u64; space.div_ceil(8)];
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_name = (&mut addr as *mut libc::sockaddr_un).cast();
        hdr.msg_namelen = addr_len as libc::socklen_t;
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1 as _;
        hdr.msg_control = control.as_mut_ptr().cast();
        hdr.msg_controllen = space as _;
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&hdr);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(fd_len) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd);
        }
        if unsafe { libc::sendmsg(sock.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixDatagram;

        /// A memfd, or `None` where the kernel has none (WSL1).
        fn memfd() -> Option<SecretStore> {
            match SecretStore::memfd() {
                Ok(s) => Some(s),
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => None,
                Err(e) => panic!("{e}"),
            }
        }

        /// Receive one message and the fd it carries, like systemd does.
        fn recv_fd(sock: &UnixDatagram) -> (String, File) {
            let mut buf = [0u8; 256];
            let mut iov = libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            };
            let space = unsafe { libc::CMSG_SPACE(4) } as usize;
            let mut control = vec![0u64; space.div_ceil(8)];
            let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
            hdr.msg_iov = &mut iov;
            hdr.msg_iovlen = 1 as _;
            hdr.msg_control = control.as_mut_ptr().cast();
            hdr.msg_controllen = space as _;
            let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut hdr, 0) };
            assert!(n > 0, "{}", io::Error::last_os_error());
            let c = unsafe { libc::CMSG_FIRSTHDR(&hdr) };
            assert!(!c.is_null());
            let fd = unsafe { std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>()) };
            let text = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
            (text, unsafe { File::from_raw_fd(fd) })
        }

        #[test]
        fn the_store_reaches_the_notify_socket_and_stays_live() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("notify");
            let sock = UnixDatagram::bind(&path).unwrap();
            let Some(store) = memfd() else { return };
            notify_fd_store(path.to_str().unwrap(), store.file.as_raw_fd()).unwrap();
            let (msg, kept) = recv_fd(&sock);
            assert_eq!(msg, "FDSTORE=1\nFDNAME=lb-secrets");
            // systemd's copy sees what the daemon writes later.
            let mut s = Secrets::new();
            s.insert("j1".into(), [("TOKEN".into(), "abc".into())].into());
            store.save(&s).unwrap();
            let kept = SecretStore {
                file: kept,
                inherited: true,
            };
            assert_eq!(kept.load(), s);
            // A smaller save shrinks it; an empty one reads as empty.
            store.save(&Secrets::new()).unwrap();
            assert_eq!(kept.load(), Secrets::new());
        }

        #[test]
        fn an_abstract_notify_socket_works_too() {
            let name = format!("lb-test-{}", std::process::id());
            let sock = {
                use std::os::linux::net::SocketAddrExt;
                let addr = std::os::unix::net::SocketAddr::from_abstract_name(&name).unwrap();
                UnixDatagram::bind_addr(&addr).unwrap()
            };
            let Some(store) = memfd() else { return };
            notify_fd_store(&format!("@{name}"), store.file.as_raw_fd()).unwrap();
            assert_eq!(recv_fd(&sock).0, "FDSTORE=1\nFDNAME=lb-secrets");
        }

        #[test]
        fn the_memfd_is_close_on_exec() {
            let Some(store) = memfd() else { return };
            let flags = unsafe { libc::fcntl(store.file.as_raw_fd(), libc::F_GETFD) };
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{NoStore, Secrets};
    use std::io;

    /// No store off Linux: the daemon only runs on Linux.
    pub struct SecretStore {
        never: std::convert::Infallible,
    }

    impl SecretStore {
        pub fn memfd() -> io::Result<SecretStore> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
        pub fn try_clone(&self) -> io::Result<SecretStore> {
            match self.never {}
        }
        pub fn inherited(&self) -> bool {
            match self.never {}
        }
        pub fn from_systemd() -> Result<SecretStore, NoStore> {
            Err(NoStore::outside_systemd())
        }
        pub fn load(&self) -> Secrets {
            match self.never {}
        }
        pub fn save(&self, _: &Secrets) -> io::Result<()> {
            match self.never {}
        }
    }
}

pub use imp::SecretStore;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_ignore_what_follows() {
        let mut s = Secrets::new();
        s.insert("a".into(), [("K".into(), "v:1\n".into())].into());
        let mut buf = encode(&s);
        assert_eq!(decode(&buf), Some(s.clone()));
        buf.extend_from_slice(b"left over from a bigger save");
        assert_eq!(decode(&buf), Some(s));
        assert_eq!(decode(b""), None);
        assert_eq!(decode(b"LBS1\xff\xff\xff\xff\xff\xff\xff\xff{}"), None);
        assert_eq!(decode(&encode(&Secrets::new())[..10]), None);
    }

    #[test]
    fn only_systemd_itself_counts_as_running_us() {
        let f = |exec, inv, mgr, parent| run_by_systemd(exec, inv, mgr, 42, parent);
        // systemd 248+: SYSTEMD_EXEC_PID is the process systemd started.
        assert!(f(Some("42"), true, Some("7"), 7));
        // A shell inside some unit inherits it, with another pid.
        assert!(!f(Some("41"), true, Some("7"), 30));
        // Older: INVOCATION_ID, and the manager is our parent.
        assert!(f(None, true, Some("7"), 7));
        assert!(f(None, true, None, 1));
        assert!(!f(None, true, Some("7"), 30));
        assert!(!f(None, false, Some("7"), 7));
    }

    #[test]
    fn only_our_named_fd_for_our_pid() {
        let f = |pid, fds, names| listen_fd(pid, 42, fds, names);
        assert_eq!(f(Some("42"), Some("1"), Some("lb-secrets")), Some((3, 1)));
        assert_eq!(f(Some("42"), Some("2"), Some("x:lb-secrets")), Some((4, 2)));
        assert_eq!(f(Some("41"), Some("1"), Some("lb-secrets")), None);
        assert_eq!(f(Some("42"), Some("1"), Some("other")), None);
        assert_eq!(f(Some("42"), Some("0"), Some("lb-secrets")), None);
        assert_eq!(f(None, Some("1"), Some("lb-secrets")), None);
    }
}
