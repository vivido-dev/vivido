//! Forced end of everything running in a terminal's session.
//!
//! Closing a PTY hangs up its foreground job, but a job that ignores the hangup, or one left in
//! the background, keeps running without a terminal. A user who asked for the terminal to be
//! closed together with its contents needs those stopped as well. The PTY child calls `setsid`,
//! so its process ID names a session that every job of that shell belongs to, whatever process
//! group the shell put it in.

// Rust guideline compliant 2026-10-07

use std::io;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libc::{c_int, pid_t};
use log::warn;

/// How often a closing session is checked for processes that are still alive.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Rounds of `SIGKILL` before giving up, enough to catch children forked between two rounds.
///
/// A process owned by another user, such as one started with `sudo`, cannot be killed at all.
const KILL_ROUNDS: usize = 10;

/// Hang up every process in `session`, then kill the ones still alive after `grace`.
///
/// The returned thread ends as soon as the session is empty. Join it before the calling process
/// exits; otherwise whatever ignored the hangup survives.
///
/// # Errors
///
/// Returns `InvalidInput` when `session` cannot be a terminal's own session, and the spawn error
/// when no thread can be started.
pub(crate) fn kill_session(session: u32, grace: Duration) -> io::Result<JoinHandle<()>> {
    // SAFETY: getsid(0) only queries the calling process.
    let own_session = unsafe { libc::getsid(0) };
    let session = pid_t::try_from(session)
        .ok()
        .filter(|session| *session > 1 && *session != own_session)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a terminal session"))?;
    thread::Builder::new()
        .name("session-kill".into())
        .spawn(move || end_session(session, Instant::now() + grace))
}

fn end_session(session: pid_t, deadline: Instant) {
    signal_session(session, libc::SIGHUP);
    // A stopped job acts on the hangup only once it runs again.
    signal_session(session, libc::SIGCONT);
    while Instant::now() < deadline {
        if session_members(session).is_empty() {
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
    for _ in 0..KILL_ROUNDS {
        if signal_session(session, libc::SIGKILL) == 0 {
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
    let survivors = session_members(session);
    if !survivors.is_empty() {
        warn!("Processes {survivors:?} could not be stopped after their terminal closed");
    }
}

/// Send `signal` to every member of `session` and return how many there were.
fn signal_session(session: pid_t, signal: c_int) -> usize {
    let members = session_members(session);
    for pid in &members {
        // SAFETY: kill takes only scalar arguments. The process was in this session a moment ago;
        // one that has exited since is reported as an error, which needs no handling.
        unsafe { libc::kill(*pid, signal) };
    }
    members.len()
}

#[cfg(target_os = "macos")]
fn session_members(session: pid_t) -> Vec<pid_t> {
    // SAFETY: a null buffer asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Leave room for processes started between the two calls.
    let mut pids: Vec<pid_t> = vec![0; usize::try_from(count).unwrap_or_default() + 64];
    let Ok(size) = c_int::try_from(size_of_val(pids.as_slice())) else {
        return Vec::new();
    };
    // SAFETY: the buffer is writable and `size` is its exact length in bytes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(count).unwrap_or_default());
    // SAFETY: getsid takes a scalar process ID and reports exited processes as an error.
    pids.retain(|pid| *pid > 1 && unsafe { libc::getsid(*pid) } == session);
    pids
}

#[cfg(target_os = "linux")]
fn session_members(session: pid_t) -> Vec<pid_t> {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    processes
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| running_session(&stat) == Some(session))
        })
        .collect()
}

/// Session of the process described by a `/proc/<pid>/stat` line, unless it has already exited.
#[cfg(target_os = "linux")]
fn running_session(stat: &str) -> Option<pid_t> {
    // The command name may itself contain spaces and parentheses; the fields after it cannot.
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    // A zombie only waits for its parent to collect it.
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    // The parent and the process group precede the session.
    fields.nth(2)?.parse().ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn session_members(_session: pid_t) -> Vec<pid_t> {
    Vec::new()
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    use super::*;

    /// A session whose leader and background job both ignore the hangup.
    fn stubborn_session() -> Child {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "trap '' HUP TERM; sleep 60 & sleep 60; :"])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // SAFETY: setsid is async-signal-safe and the closure allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
            });
        }
        command.spawn().unwrap()
    }

    fn wait_for_members(session: pid_t, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while session_members(session).len() != count {
            assert!(Instant::now() < deadline, "session {session} never had {count} members");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_forced_close_stops_jobs_that_ignore_the_hangup_and_no_other_session() {
        let mut closed = stubborn_session();
        let mut kept = stubborn_session();
        let (closed_id, kept_id) = (closed.id(), kept.id());
        wait_for_members(closed_id as pid_t, 3);
        wait_for_members(kept_id as pid_t, 3);

        let started = Instant::now();
        let grace = Duration::from_millis(200);
        let killer = kill_session(closed_id, grace).unwrap();
        // The PTY reaps its own child in the same way.
        closed.wait().unwrap();
        killer.join().unwrap();
        assert!(started.elapsed() >= grace, "the jobs had no time to exit on their own");
        assert_eq!(session_members(closed_id as pid_t), Vec::<pid_t>::new());
        assert_eq!(session_members(kept_id as pid_t).len(), 3);

        let killer = kill_session(kept_id, Duration::ZERO).unwrap();
        kept.wait().unwrap();
        killer.join().unwrap();
    }

    #[test]
    fn a_session_that_exits_on_the_hangup_is_not_waited_for() {
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        // SAFETY: setsid is async-signal-safe and the closure allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
            });
        }
        let mut child = command.spawn().unwrap();
        wait_for_members(child.id() as pid_t, 1);

        let started = Instant::now();
        let killer = kill_session(child.id(), Duration::from_secs(30)).unwrap();
        child.wait().unwrap();
        killer.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_hosts_own_session_is_never_a_target() {
        // SAFETY: getsid(0) only queries the calling process.
        let own = unsafe { libc::getsid(0) };
        for session in [0, 1, own as u32, u32::MAX] {
            let error = kill_session(session, Duration::ZERO).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_session_is_read_past_an_awkward_command_name_and_zombies_do_not_count() {
        assert_eq!(running_session("42 (a) b) (c) S 1 40 39 34816 42 0"), Some(39));
        assert_eq!(running_session("42 (sleep) Z 1 40 39 0 -1 0"), None);
        assert_eq!(running_session("42 (sleep"), None);
    }
}
