//! A child process that leads its own process group and is torn down as a
//! whole on drop.
//!
//! Exit is observed with `waitid(WNOWAIT)`, which leaves the child as an
//! unreaped zombie. While the leader is unreaped its PID (and therefore the
//! process-group ID) cannot be reused, so the `killpg` in `Drop` can never hit
//! an unrelated group. The child is reaped only after the group is killed.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::Mutex;

/// Process-group IDs of all live, unreaped `GroupChild`ren. Lets a watchdog
/// thread kill them when the main thread cannot run its destructors.
/// Invariant: an id is removed (under this lock) before its leader is reaped,
/// so every id in here is still reserved by an unreaped zombie or live process.
static LIVE_GROUPS: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

fn live_groups() -> std::sync::MutexGuard<'static, Vec<libc::pid_t>> {
    LIVE_GROUPS.lock().unwrap_or_else(|e| e.into_inner())
}

/// SIGKILL every live process group and exit immediately. For emergency
/// shutdown from any thread. The registry lock is held until `_exit`, so no
/// other thread can spawn (and register) a new child after the kill.
pub fn kill_all_and_exit(code: i32) -> ! {
    let groups = live_groups();
    for &pgid in groups.iter() {
        // SAFETY: plain syscall; see LIVE_GROUPS invariant.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
    // SAFETY: terminates the process without running destructors; the lock
    // guard is intentionally never released.
    unsafe { libc::_exit(code) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    pub fn success(self) -> bool {
        self == Exit::Code(0)
    }
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Code(c) => write!(f, "exit code {c}"),
            Exit::Signal(s) => write!(f, "signal {s}"),
        }
    }
}

pub struct GroupChild {
    child: Child,
    exit: Option<Exit>,
    /// False if the kernel already reaped the leader (e.g. SIGCHLD was
    /// ignored). Then the PID may be reused and must not be signalled.
    pid_reserved: bool,
}

/// Restore the default SIGCHLD disposition. If it is inherited as SIG_IGN the
/// kernel reaps children automatically, which breaks the zombie-holds-the-PID
/// guarantee this module depends on. Call once at startup.
pub fn reset_sigchld() {
    // SAFETY: setting a signal to SIG_DFL is always sound.
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
}

impl GroupChild {
    /// Spawn `cmd` as the leader of a new process group.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        let mut live = live_groups();
        let child = cmd.process_group(0).spawn()?;
        live.push(child.id() as libc::pid_t);
        drop(live);
        Ok(GroupChild {
            child,
            exit: None,
            pid_reserved: true,
        })
    }

    fn unregister(&self) {
        let pgid = self.child.id() as libc::pid_t;
        live_groups().retain(|&p| p != pgid);
    }

    /// Kill every process in the group without reaping the leader.
    pub fn kill_group(&self) {
        if self.pid_reserved {
            // SAFETY: plain syscall; the leader is unreaped so the pgid is ours.
            unsafe {
                libc::killpg(self.child.id() as libc::pid_t, libc::SIGKILL);
            }
        }
    }

    pub fn inner_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Non-blocking: has the leader exited? Does not reap it.
    pub fn poll_exit(&mut self) -> Option<Exit> {
        if self.exit.is_some() {
            return self.exit;
        }
        // SAFETY: zeroed siginfo_t is a valid out-parameter for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            // ECHILD: already reaped by someone else; the PID is no longer ours.
            self.pid_reserved = false;
            self.unregister();
            self.exit = Some(Exit::Signal(0));
            return self.exit;
        }
        // SAFETY: waitid succeeded; si_pid/si_status are valid for SIGCHLD info.
        let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
        if pid == 0 {
            return None; // still running
        }
        self.exit = Some(if info.si_code == libc::CLD_EXITED {
            Exit::Code(status)
        } else {
            Exit::Signal(status)
        });
        self.exit
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        if !self.pid_reserved {
            return;
        }
        // The leader is not reaped yet, so its PID is still reserved as our pgid.
        self.kill_group();
        // Unregister before reaping so the watchdog never signals a reused PID.
        self.unregister();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_exit(c: &mut GroupChild) -> Exit {
        let start = Instant::now();
        loop {
            if let Some(e) = c.poll_exit() {
                return e;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "child did not exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn reports_exit_code_without_reaping() {
        let mut c = GroupChild::spawn(Command::new("sh").args(["-c", "exit 7"])).unwrap();
        assert_eq!(wait_exit(&mut c), Exit::Code(7));
        // Still a zombie: /proc entry exists until drop reaps it.
        let pid = c.inner_mut().id();
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        drop(c);
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn drop_kills_whole_group() {
        // The grandchild `sleep` would outlive a plain kill of `sh`.
        let mut c = GroupChild::spawn(
            Command::new("sh")
                .args(["-c", "sleep 30 & echo $! ; wait"])
                .stdout(std::process::Stdio::piped()),
        )
        .unwrap();
        let mut out = String::new();
        use std::io::BufRead;
        std::io::BufReader::new(c.inner_mut().stdout.take().unwrap())
            .read_line(&mut out)
            .unwrap();
        let grandchild: u32 = out.trim().parse().unwrap();
        assert_eq!(c.poll_exit(), None);
        drop(c);
        let start = Instant::now();
        // The grandchild is reparented to init, which reaps it shortly.
        while std::path::Path::new(&format!("/proc/{grandchild}")).exists() {
            let state =
                std::fs::read_to_string(format!("/proc/{grandchild}/stat")).unwrap_or_default();
            if state.contains(") Z") {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "grandchild survived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
