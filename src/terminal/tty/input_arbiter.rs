//! Foreground ownership and input-drain observation for a host-owned PTY.

// Rust guideline compliant 2026-10-07

use std::fs::File;
use std::io::{self, ErrorKind};
#[cfg(target_os = "macos")]
use std::io::{Read, Write};
#[cfg(target_os = "macos")]
use std::mem::MaybeUninit;
#[cfg(target_os = "macos")]
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
#[cfg(target_os = "macos")]
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
#[cfg(target_os = "macos")]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "macos")]
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
const SANDBOX: &str = "/usr/bin/sandbox-exec";
// Numeric TIOCSTI works on macOS releases without the symbolic SBPL name.
#[cfg(target_os = "macos")]
const PTY_PROFILE: &str = "(version 1)(allow default)(deny file-ioctl (ioctl-command #x80017472))";

/// Checks that the native launcher accepts the input restriction.
#[cfg(target_os = "macos")]
pub(crate) fn input_protection_available() -> bool {
    // SAFETY: geteuid has no arguments and returns the current effective identity.
    let uid = unsafe { libc::geteuid() };
    uid != 0
        && Command::new(SANDBOX)
            .args(["-p", PTY_PROFILE, "/usr/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
pub(crate) fn input_protection_available() -> bool {
    // Linux capability bit that permits control of a foreign PTY.
    const SYS_ADMIN: u64 = 1 << 21;
    // SAFETY: geteuid has no arguments and returns the current effective identity.
    let uid = unsafe { libc::geteuid() };
    linux_restriction::AUDIT_ARCH != 0
        && uid != 0
        && std::fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            status
                .lines()
                .find_map(|line| {
                    line.strip_prefix("CapPrm:")
                        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
                })
                .is_some_and(|capabilities| capabilities & SYS_ADMIN == 0)
        })
}

#[cfg(target_os = "linux")]
pub(super) use linux_restriction::install as restrict_child;

#[cfg(target_os = "linux")]
mod linux_restriction {
    use std::io;
    use std::mem::offset_of;

    // Native little-endian, 64-bit syscall ABIs from linux/audit.h.
    pub const AUDIT_ARCH: u32 = if !cfg!(target_endian = "little") {
        0
    } else if cfg!(target_arch = "x86_64") {
        0xc000_003e
    } else if cfg!(target_arch = "aarch64") {
        0xc000_00b7
    } else {
        0
    };

    /// Installs the inherited keyboard-injection restriction before executing the child.
    pub(crate) fn install() -> io::Result<()> {
        use libc::{
            BPF_ABS, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, seccomp_data,
        };
        const LOAD: u32 = BPF_LD | BPF_W | BPF_ABS;
        const EQUAL: u32 = BPF_JMP | BPF_JEQ | BPF_K;
        const GREATER_OR_EQUAL: u32 = BPF_JMP | BPF_JGE | BPF_K;
        const RETURN: u32 = BPF_RET | BPF_K;
        const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
        const X32_TAG: u32 = 1 << 30;
        const IOCTL: u32 = libc::SYS_ioctl as u32;
        // Following the seccomp ABI, inspect the low word of ioctl's request argument.
        let mut instructions = [
            insn(LOAD, offset_of!(seccomp_data, arch) as u32, 0, 0),
            insn(EQUAL, AUDIT_ARCH, 1, 0),
            insn(RETURN, DENY, 0, 0),
            insn(LOAD, offset_of!(seccomp_data, nr) as u32, 0, 0),
            insn(GREATER_OR_EQUAL, X32_TAG, 0, 1),
            insn(RETURN, DENY, 0, 0),
            insn(EQUAL, IOCTL, 0, 3),
            insn(LOAD, (offset_of!(seccomp_data, args) + size_of::<u64>()) as u32, 0, 0),
            insn(EQUAL, libc::TIOCSTI as u32, 0, 1),
            insn(RETURN, DENY, 0, 0),
            insn(RETURN, libc::SECCOMP_RET_ALLOW, 0, 0),
        ];
        let filter =
            libc::sock_fprog { len: instructions.len() as u16, filter: instructions.as_mut_ptr() };
        // SAFETY: prctl takes scalar flags here and copies the live, fully initialized filter.
        if unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &raw const filter)
                    != 0
        } {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    const fn insn(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
        libc::sock_filter { code: code as u16, jt, jf, k }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn protect(command: &Command) -> Command {
    // The launcher execs in place. The restriction follows both the owner and its descendants.
    let mut protected = Command::new(SANDBOX);
    protected.args(["-p", PTY_PROFILE]).arg(command.get_program()).args(command.get_args());
    protected
}

/// Keeps the controlling terminal in a protected session separate from the application.
#[cfg(target_os = "macos")]
struct PtyController {
    child: Child,
    lifetime: UnixStream,
}

#[cfg(target_os = "macos")]
impl PtyController {
    fn start(master: &OwnedFd, slave: &OwnedFd) -> io::Result<Self> {
        let (host, child) = UnixStream::pair()?;
        host.set_read_timeout(Some(Duration::from_secs(2)))?;
        host.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut command = protect(&Command::new("/bin/cat"));
        command
            .env_clear()
            .stdin(OwnedFd::from(child.try_clone()?))
            .stdout(OwnedFd::from(child))
            .stderr(Stdio::null());
        let (master, slave) = (master.as_raw_fd(), slave.as_raw_fd());
        // SAFETY: pre_exec performs only native session and descriptor operations on live fds.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                super::unix::set_controlling_terminal(slave)?;
                libc::close(slave);
                libc::close(master);
                Ok(())
            });
        }
        let mut controller = Self { child: command.spawn()?, lifetime: host };
        // The echo proves cat started after Seatbelt was applied. The private stream keeps it alive
        // without reading from the PTY, and EOF cleans it up if the host exits unexpectedly.
        let stream = &mut controller.lifetime;
        stream.write_all(b"\x01")?;
        let mut ready = [0];
        stream.read_exact(&mut ready)?;
        if ready != [1] {
            return Err(io::Error::new(ErrorKind::InvalidData, "invalid PTY controller reply"));
        }
        Ok(controller)
    }
}

#[cfg(target_os = "macos")]
impl Drop for PtyController {
    fn drop(&mut self) {
        let _ = self.lifetime.shutdown(Shutdown::Both);
        if !super::unix::reap_child(&mut self.child, Duration::from_secs(1)) {
            let _ = self.child.kill();
            super::unix::reap_child(&mut self.child, Duration::from_secs(1));
        }
    }
}

/// Kernel credentials of the connection requesting a local terminal input claim.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InputPeer {
    pid: libc::pid_t,
    uid: libc::uid_t,
}

impl std::fmt::Debug for InputPeer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("InputPeer").finish_non_exhaustive()
    }
}

impl InputPeer {
    /// Reads the peer identity from a connected Unix socket.
    ///
    /// The caller must also authenticate the Vivid session before a claim can use this result.
    ///
    /// # Errors
    ///
    /// Returns an error if the kernel supplies no valid peer PID or UID.
    #[cfg(target_os = "macos")]
    pub fn from_socket(socket: &UnixStream) -> io::Result<Self> {
        let mut pid: libc::pid_t = 0;
        let mut size =
            libc::socklen_t::try_from(size_of::<libc::pid_t>()).map_err(io::Error::other)?;
        let mut uid = 0;
        let mut gid = 0;
        // SAFETY: the stream owns a connected descriptor and uid/gid are writable native scalars.
        if unsafe { libc::getpeereid(socket.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pid and size are writable with the types and capacity required by LOCAL_PEERPID.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut size,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if pid <= 0 || size as usize != size_of::<libc::pid_t>() {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "missing local PTY peer"));
        }
        Ok(Self { pid, uid })
    }

    /// Reads kernel credentials of a Linux Unix socket peer.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer credentials are unavailable.
    #[cfg(target_os = "linux")]
    pub fn from_socket(socket: &UnixStream) -> io::Result<Self> {
        let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut length = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the socket is live and the output buffer matches the SO_PEERCRED ABI.
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut peer).cast(),
                &raw mut length,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if peer.pid <= 0 || length as usize != size_of::<libc::ucred>() {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "missing local PTY peer"));
        }
        Ok(Self { pid: peer.pid, uid: peer.uid })
    }
}

/// A point-in-time observation on the PTY I/O worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDrainStatus {
    /// The host or slave still has pending writes for the terminal.
    Pending,
    /// An eligible slave and the worker write queue were empty at the observation.
    ///
    /// The caller must serialize activation with future keyboard writes and revalidate ownership.
    Empty,
}

pub(super) struct InputArbiter {
    slave: OwnedFd,
    #[cfg(target_os = "macos")]
    device: u32,
    #[cfg(target_os = "macos")]
    controller: Option<PtyController>,
}

impl InputArbiter {
    pub(super) fn new(slave: &OwnedFd) -> io::Result<Self> {
        let slave = slave.try_clone()?;
        #[cfg(target_os = "macos")]
        let device = u32::try_from(File::from(slave.try_clone()?).metadata()?.rdev())
            .map_err(io::Error::other)?;
        Ok(Self {
            slave,
            #[cfg(target_os = "macos")]
            device,
            #[cfg(target_os = "macos")]
            controller: None,
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn separate_controller(&mut self, master: &OwnedFd) -> io::Result<()> {
        self.controller = Some(PtyController::start(master, &self.slave)?);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn has_separate_controller(&self) -> bool {
        self.controller.is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn controller_exited(&mut self) -> bool {
        self.controller
            .as_mut()
            .is_some_and(|controller| !matches!(controller.child.try_wait(), Ok(None)))
    }

    pub(super) fn observe(
        &self,
        master: &File,
        child: u32,
        peer: InputPeer,
        host_pending: bool,
    ) -> io::Result<InputDrainStatus> {
        self.check_owner(master, child, peer)?;
        if host_pending {
            return Ok(InputDrainStatus::Pending);
        }

        self.check_raw()?;
        let mut descriptor =
            libc::pollfd { fd: self.slave.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: descriptor is a writable pollfd for one live, retained slave.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        match (ready, descriptor.revents) {
            (0, 0) => {},
            (1, libc::POLLIN) => return Ok(InputDrainStatus::Pending),
            _ => return Err(io::Error::new(ErrorKind::BrokenPipe, "PTY is no longer readable")),
        }

        if rustix_openpty::rustix::io::ioctl_fionread(&self.slave)? > 0 {
            return Ok(InputDrainStatus::Pending);
        }

        self.check_raw()?;
        self.check_owner(master, child, peer)?;
        Ok(InputDrainStatus::Empty)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn check_owner(&self, master: &File, child: u32, peer: InputPeer) -> io::Result<()> {
        let denied = || io::Error::new(ErrorKind::PermissionDenied, "peer does not own this PTY");
        // SAFETY: geteuid has no arguments and returns the host effective identity.
        let host_uid = unsafe { libc::geteuid() };
        if host_uid == 0 || peer.uid != host_uid || u32::try_from(peer.pid).ok() != Some(child) {
            return Err(denied());
        }
        let info = process_info(peer.pid).ok_or_else(denied)?;
        // SAFETY: getsid takes the verified scalar PID and returns its current session ID.
        let session = unsafe { libc::getsid(peer.pid) };
        if info.pbi_pid != child
            || info.pbi_uid != peer.uid
            || info.pbi_status == libc::SZOMB
            || session != peer.pid
        {
            return Err(denied());
        }
        let controller = if let Some(controller) = &self.controller {
            // Darwin reports NODEV as all ones when this session has no controlling terminal.
            // Only the separate, protected session may control the observed slave.
            if info.e_tdev != u32::MAX || !stdin_is_slave(peer.pid, self.device) {
                return Err(denied());
            }
            let pid = i32::try_from(controller.child.id()).map_err(io::Error::other)?;
            let owner = process_info(pid).ok_or_else(denied)?;
            // SAFETY: pid identifies the host's PTY controller child.
            let owner_session = unsafe { libc::getsid(pid) };
            if owner.pbi_pid != controller.child.id()
                || owner.pbi_uid != host_uid
                || owner.pbi_status == libc::SZOMB
                || owner_session != pid
                || owner.pbi_pgid != owner.pbi_pid
            {
                return Err(denied());
            }
            owner
        } else {
            info
        };
        // SAFETY: master is live and tcgetpgrp returns a scalar without modifying memory.
        let foreground = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
        if controller.e_tdev != self.device
            || foreground <= 0
            || u32::try_from(foreground).ok() != Some(controller.pbi_pgid)
        {
            return Err(denied());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn check_owner(&self, master: &File, child: u32, peer: InputPeer) -> io::Result<()> {
        // The launcher made the direct child the session leader and controlling-PTY owner.
        // SAFETY: the master is live and both functions return scalar process IDs.
        let (session, foreground) =
            unsafe { (libc::tcgetsid(master.as_raw_fd()), libc::tcgetpgrp(master.as_raw_fd())) };
        // SAFETY: geteuid has no arguments and returns the current effective identity.
        let uid = unsafe { libc::geteuid() };
        if uid == 0
            || uid != peer.uid
            || u32::try_from(peer.pid).ok() != Some(child)
            || session != peer.pid
            || foreground != peer.pid
        {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "peer does not own this PTY"));
        }
        Ok(())
    }

    fn check_raw(&self) -> io::Result<()> {
        // Darwin's TIOCGETD returns one native int; TTYDISC is the termios discipline (zero).
        #[cfg(target_os = "macos")]
        const GET_DISCIPLINE: libc::c_ulong = 0x4004_741a;
        #[cfg(target_os = "linux")]
        const GET_DISCIPLINE: libc::Ioctl = libc::TIOCGETD;
        let mut discipline: libc::c_int = -1;
        // SAFETY: the live slave and writable int match the request's native ABI.
        if unsafe { libc::ioctl(self.slave.as_raw_fd(), GET_DISCIPLINE, &mut discipline) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let config = rustix_openpty::rustix::termios::tcgetattr(&self.slave)?;
        use rustix_openpty::rustix::termios::{
            ControlModes, InputModes, LocalModes, SpecialCodeIndex,
        };

        // Darwin's cfmakeraw leaves IGNBRK and IXANY set. The former only applies to break
        // conditions, and the latter has no effect without IXON, which is rejected here.
        let transforms = InputModes::BRKINT
            | InputModes::IGNPAR
            | InputModes::PARMRK
            | InputModes::INPCK
            | InputModes::ISTRIP
            | InputModes::INLCR
            | InputModes::IGNCR
            | InputModes::ICRNL
            | InputModes::IXON
            | InputModes::IXOFF;
        let local = LocalModes::ICANON | LocalModes::ISIG | LocalModes::IEXTEN | LocalModes::ECHO;
        if discipline != 0
            || config.input_modes.intersects(transforms)
            || config.local_modes.intersects(local)
            || config.local_modes.contains(LocalModes::from_bits_retain(libc::EXTPROC))
            || config.control_modes.intersection(ControlModes::CSIZE | ControlModes::PARENB)
                != ControlModes::CS8
            || config.special_codes[SpecialCodeIndex::VMIN] != 1
            || config.special_codes[SpecialCodeIndex::VTIME] != 0
        {
            return Err(io::Error::new(ErrorKind::Unsupported, "PTY is not in eligible raw mode"));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn process_info(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: PROC_PIDTBSDINFO writes at most size bytes into the aligned BSD-info buffer.
    let actual = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
    };
    // SAFETY: the full-size return initialized the entire structure.
    (actual == size).then(|| unsafe { info.assume_init() })
}

#[cfg(target_os = "macos")]
fn stdin_is_slave(pid: libc::pid_t, device: u32) -> bool {
    // Darwin's sys/proc_info.h defines PROC_PIDFDVNODEINFO and its vnode_fdinfo layout.
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;
    const FREAD: u32 = 1;
    #[repr(C)]
    struct VnodeFdInfo {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        file_type: i32,
        guard_flags: u32,
        vnode: libc::vnode_info,
    }

    let mut info = MaybeUninit::<VnodeFdInfo>::uninit();
    let Ok(size) = libc::c_int::try_from(size_of::<VnodeFdInfo>()) else { return false };
    // SAFETY: the writable buffer is aligned and sized for the native vnode_fdinfo result.
    let actual = unsafe {
        libc::proc_pidfdinfo(
            pid,
            libc::STDIN_FILENO,
            PROC_PIDFDVNODEINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if actual != size {
        return false;
    }
    // SAFETY: the full-size result initialized the structure.
    let info = unsafe { info.assume_init() };
    let stat = info.vnode.vi_stat;
    info.open_flags & FREAD != 0
        && stat.vst_mode & libc::S_IFMT == libc::S_IFCHR
        && stat.vst_rdev == device
}
