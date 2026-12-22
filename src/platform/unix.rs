//! POSIX PTY implementation — Linux + macOS.
//!
//! Uses forkpty(3), poll(2), termios, waitpid(2). All POSIX-standard
//! syscalls available on any Unix.

use super::{PtyHandle, PtyResult, RawDescriptor, Waker};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};

/// Saved original termios for restore on exit/signal.
static mut ORIG_TERMIOS: libc::termios = unsafe { std::mem::zeroed() };
static mut ORIG_TERMIOS_SAVED: bool = false;

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

pub struct UnixPty {
    master_fd: libc::c_int,
    child_pid: libc::pid_t,
    /// Set once stdin has hit EOF/HUP/error. The event loop must then stop
    /// polling it — poll(2) reports a closed fd as permanently ready, which
    /// otherwise busy-spins the loop at 100% CPU with no exit path (#61).
    stdin_dead: std::cell::Cell<bool>,
    /// Input the child has not accepted yet. The master is non-blocking, so
    /// a write to a full PTY input queue returns `EAGAIN`; what did not fit
    /// waits here and is flushed from `poll` when the PTY is writable again.
    /// Dropping it lost most of a large paste to a slow reader (#158).
    pending_input: std::cell::RefCell<std::collections::VecDeque<u8>>,
    /// Nothing had the PTY open at the last look. `poll(2)` then reports the
    /// master ready every time it is asked, so the next wait leaves it out.
    hung_up: std::cell::Cell<bool>,
    /// Read end of the self-pipe `poll` watches; `waker` holds the write end.
    wake_read: OwnedFd,
    waker: Waker,
}

/// Write end of a self-pipe. A byte in the pipe makes `poll` return.
pub struct WakeSource {
    write: OwnedFd,
}

impl WakeSource {
    pub(super) fn wake(&self) {
        wake_fd(self.write.as_raw_fd());
    }
}

impl Drop for WakeSource {
    fn drop(&mut self) {
        // Stop signal handlers from writing to a descriptor that is about to
        // be closed and possibly reused.
        let _ = SIGNAL_WAKE_FD.compare_exchange(
            self.write.as_raw_fd(),
            -1,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// The wake pipe signal handlers write to, or -1.
static SIGNAL_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

/// Async-signal-safe: a single write(2). A full pipe (EAGAIN) means a wake
/// is already pending, which is all that is needed.
fn wake_fd(fd: libc::c_int) {
    if fd >= 0 {
        let byte = 1u8;
        unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

/// A pipe whose ends are non-blocking and close-on-exec, so neither the
/// wrapped shell nor any generator subprocess inherits them.
fn wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [read.as_raw_fd(), write.as_raw_fd()] {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL, 0);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    Ok((read, write))
}

/// Make SIGWINCH and SIGCHLD wake `poll`, so a resize or the shell exiting
/// is handled at once rather than at the next timeout.
pub fn wake_on_signals(waker: &Waker) {
    let Some(source) = &waker.0 else {
        return;
    };
    SIGNAL_WAKE_FD.store(source.write.as_raw_fd(), Ordering::Release);
    extern "C" fn handler(_: libc::c_int) {
        wake_fd(SIGNAL_WAKE_FD.load(Ordering::Acquire));
    }
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGWINCH, libc::SIGCHLD] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Above this much unaccepted input, stdin is left unread so the outer
/// terminal applies backpressure instead of the queue growing without bound.
const INPUT_BACKLOG_LIMIT: usize = 64 * 1024;

/// Write as much of `data` as the descriptor takes right now.
///
/// Returns the bytes written and whether the rest is worth keeping: `true`
/// when the descriptor was merely full, `false` when it failed for good (a
/// PTY whose child is gone), in which case retrying can never succeed.
fn write_available(fd: libc::c_int, data: &[u8]) -> (usize, bool) {
    let mut offset = 0;
    while offset < data.len() {
        let n = unsafe {
            libc::write(
                fd,
                data[offset..].as_ptr() as *const libc::c_void,
                data.len() - offset,
            )
        };
        if n > 0 {
            offset += n as usize;
            continue;
        }
        return match errno() {
            libc::EINTR if n < 0 => continue,
            libc::EAGAIN if n < 0 => (offset, true),
            _ => (offset, false),
        };
    }
    (offset, true)
}

/// Write to the outer terminal, waiting for as long as it takes.
///
/// Its description is shared with every other program on it, any of which can
/// have left it non-blocking.
pub fn write_terminal(mut data: &[u8]) {
    loop {
        let (written, keep_rest) = write_available(libc::STDOUT_FILENO, data);
        data = &data[written..];
        if data.is_empty() || !keep_rest {
            return;
        }
        let mut full = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        unsafe { libc::poll(&mut full, 1, -1) };
    }
}

/// The settings of the terminal this session runs in, for the shell's own.
///
/// The defaults `forkpty` picks lack `IUTF8`, without which Backspace in a
/// program like `cat` removes one byte of a character (#270). The modes a line
/// editor or a crashed program may have left changed are set to normal.
fn outer_termios() -> Option<libc::termios> {
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut termios) } != 0 {
        return None;
    }
    termios.c_iflag |= libc::ICRNL;
    termios.c_iflag &= !(libc::INLCR | libc::IGNCR);
    termios.c_oflag |= libc::OPOST | libc::ONLCR;
    termios.c_lflag |=
        libc::ICANON | libc::ISIG | libc::IEXTEN | libc::ECHO | libc::ECHOE | libc::ECHOK;
    Some(termios)
}

/// How long to leave a hung-up PTY alone.
const HUNG_UP_WAIT_MS: i32 = 100;

impl UnixPty {
    /// Push queued input into the PTY until it is empty or the PTY is full.
    fn flush_pending_input(&self) {
        let mut pending = self.pending_input.borrow_mut();
        while !pending.is_empty() {
            let (front, _) = pending.as_slices();
            match write_available(self.master_fd, front) {
                (0, true) => break,
                (0, false) => {
                    pending.clear();
                    break;
                }
                (written, _) => {
                    pending.drain(..written);
                }
            }
        }
    }

    pub fn spawn(
        bin: &str,
        argv: &[String],
        env: &[(String, String)],
        rows: u16,
        cols: u16,
    ) -> PtyResult<Self> {
        // Everything the child needs is built here, before the fork. After
        // fork only async-signal-safe calls are allowed: allocating, or
        // `set_var` (which takes std's environment lock), deadlocks the
        // child forever if another thread held that lock at fork time. The
        // stuck child then also keeps every inherited pipe open (#234).
        let cstring = |s: &str| {
            std::ffi::CString::new(s.as_bytes()).map_err(|_| format!("NUL byte in {s:?}"))
        };
        let program = if bin.contains('/') {
            bin.to_string()
        } else {
            super::find_on_path(bin).ok_or_else(|| format!("{bin}: not found on PATH"))?
        };
        let c_program = cstring(&program)?;
        let c_argv = argv
            .iter()
            .map(|a| cstring(a))
            .collect::<Result<Vec<_>, _>>()?;
        let mut merged: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| !env.iter().any(|(name, _)| k.as_os_str() == name.as_str()))
            .collect();
        merged.extend(env.iter().map(|(k, v)| (k.into(), v.into())));
        let c_env = merged
            .iter()
            .filter_map(|(k, v)| {
                use std::os::unix::ffi::OsStrExt;
                let mut entry = k.as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(v.as_bytes());
                std::ffi::CString::new(entry).ok()
            })
            .collect::<Vec<_>>();
        let argv_ptrs: Vec<*const libc::c_char> = c_argv
            .iter()
            .map(|a| a.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let env_ptrs: Vec<*const libc::c_char> = c_env
            .iter()
            .map(|e| e.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();

        let mut master: libc::c_int = 0;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let mut termios = outer_termios();
        let termios = termios
            .as_mut()
            .map_or(std::ptr::null_mut(), std::ptr::from_mut);
        let pid = unsafe { libc::forkpty(&mut master, std::ptr::null_mut(), termios, &ws) };
        match pid {
            -1 => Err(format!("forkpty failed: {}", std::io::Error::last_os_error()).into()),
            0 => unsafe {
                // Rust programs ignore SIGPIPE, and an ignored signal stays
                // ignored across exec: `while true; do echo; done | head -1`
                // then never ended in the wrapped shell (#265).
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::execve(c_program.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                const MSG: &[u8] = b"is: exec of the shell failed\n";
                libc::write(2, MSG.as_ptr().cast(), MSG.len());
                libc::_exit(127);
            },
            _ => {
                // Non-blocking master: the post-exit drain loop reads until
                // EAGAIN/EOF instead of blocking forever on a slave fd some
                // grandchild still holds open (#52). The main loop is
                // poll-gated, so this changes nothing for it.
                let flags = unsafe { libc::fcntl(master, libc::F_GETFL, 0) };
                if flags >= 0 {
                    unsafe { libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) };
                }
                // A daemon started by a generator would otherwise keep the
                // session's terminal open after it has ended (#269).
                unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) };
                // Created after the fork, so the shell never sees it.
                let (wake_read, wake_write) = wake_pipe()?;
                Ok(Self {
                    wake_read,
                    waker: Waker::from_source(std::sync::Arc::new(WakeSource {
                        write: wake_write,
                    })),
                    master_fd: master,
                    child_pid: pid,
                    stdin_dead: std::cell::Cell::new(false),
                    pending_input: Default::default(),
                    hung_up: Default::default(),
                })
            }
        }
    }
}

impl PtyHandle for UnixPty {
    fn output_fd(&self) -> RawDescriptor {
        self.master_fd
    }

    fn stdin_fd(&self) -> RawDescriptor {
        libc::STDIN_FILENO
    }

    fn pty_write(&self, data: &[u8]) {
        // Anything already waiting goes first, or input would be reordered.
        if !self.pending_input.borrow().is_empty() {
            self.pending_input.borrow_mut().extend(data);
            self.flush_pending_input();
            return;
        }
        let (written, keep_rest) = write_available(self.master_fd, data);
        if keep_rest && written < data.len() {
            self.pending_input.borrow_mut().extend(&data[written..]);
        }
    }

    fn resize(&self, rows: u16, cols: u16) {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe { libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws) };
    }

    /// Returns the child's *exit code*, matching the Windows implementation.
    /// Returning the raw `waitpid` status here meant callers could not use the
    /// value, so the wrapped shell's exit status was silently discarded.
    fn try_wait(&mut self) -> Option<i32> {
        let mut status: libc::c_int = 0;
        let w = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
        if w > 0 {
            Some(exit_code_from_status(status))
        } else {
            None
        }
    }

    fn poll(&self, mut timeout_ms: i32) -> (bool, bool) {
        // The wake pipe sits before stdin so stdin can be left out of the
        // set by shortening it.
        let mut fds = [
            libc::pollfd {
                fd: self.master_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // While input is queued, wake when the PTY can take more; past the
        // backlog limit stop reading stdin until it has drained (#158).
        let backlog = self.pending_input.borrow().len();
        if backlog > 0 {
            fds[0].events |= libc::POLLOUT;
        }
        // `exec cmd </dev/null >/dev/null 2>&1` closes the PTY while the
        // shell lives on, and looking at it again at once spins (#271). Its
        // exit still ends the wait, through SIGCHLD.
        if self.hung_up.take() {
            fds[0].fd = -1;
            timeout_ms = timeout_ms.min(HUNG_UP_WAIT_MS);
        }
        let nfds = if self.stdin_dead.get() || backlog > INPUT_BACKLOG_LIMIT {
            2
        } else {
            3
        };
        let n = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout_ms) };
        if n <= 0 {
            return (false, false);
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let mut drain = [0u8; 64];
            while unsafe {
                libc::read(
                    self.wake_read.as_raw_fd(),
                    drain.as_mut_ptr().cast(),
                    drain.len(),
                )
            } > 0
            {}
        }
        if fds[0].revents & libc::POLLOUT != 0 {
            self.flush_pending_input();
        }
        self.hung_up
            .set(fds[0].revents & libc::POLLHUP != 0 && fds[0].revents & libc::POLLIN == 0);
        // HUP/ERR/NVAL on stdin mean it will never deliver more input; stop
        // polling it or poll(2) reports it ready every cycle (#61).
        if nfds == 3 && fds[2].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            self.stdin_dead.set(true);
        }
        (
            fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0,
            nfds == 3 && !self.stdin_dead.get() && fds[2].revents & libc::POLLIN != 0,
        )
    }

    fn read_pty(&self, buf: &mut [u8]) -> isize {
        unsafe {
            libc::read(
                self.master_fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        }
    }

    fn read_stdin(&self, buf: &mut [u8]) -> isize {
        let n = unsafe {
            libc::read(
                libc::STDIN_FILENO,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        if n == 0 || (n < 0 && !matches!(errno(), libc::EINTR | libc::EAGAIN)) {
            // EOF or unrecoverable error: never poll this fd again (#61).
            self.stdin_dead.set(true);
        }
        n
    }

    fn close(&mut self) {
        unsafe { libc::close(self.master_fd) };
    }

    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

pub fn term_size() -> Option<(u16, u16)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            Some((ws.ws_col, ws.ws_row))
        } else {
            None
        }
    }
}

/// Enable raw mode on stdin. Returns false when stdin is not a terminal —
/// the caller treats that as fatal, since without raw mode the tool cannot
/// observe keystrokes (and cooked-mode echo corrupts the display) (#61).
pub fn enable_raw_mode() -> bool {
    unsafe {
        let p = std::ptr::addr_of_mut!(ORIG_TERMIOS);
        if libc::tcgetattr(libc::STDIN_FILENO, p) != 0 {
            return false;
        }
        ORIG_TERMIOS_SAVED = true;
        let mut raw = *p;
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) == 0
    }
}

pub fn disable_raw_mode() {
    unsafe {
        if ORIG_TERMIOS_SAVED {
            libc::tcsetattr(
                libc::STDIN_FILENO,
                libc::TCSANOW,
                std::ptr::addr_of!(ORIG_TERMIOS),
            );
        }
    }
}

pub fn install_signal_handlers() {
    extern "C" fn handler(sig: libc::c_int) {
        unsafe {
            if ORIG_TERMIOS_SAVED {
                libc::tcsetattr(
                    libc::STDIN_FILENO,
                    libc::TCSANOW,
                    std::ptr::addr_of!(ORIG_TERMIOS),
                );
            }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    unsafe {
        libc::signal(libc::SIGTERM, handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t);
    }
}

/// Decode a `waitpid` status into the code a shell reports: the exit status,
/// or `128 + signal` when the child was killed by a signal.
fn exit_code_from_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        0
    }
}

#[cfg(test)]
mod input_backlog_tests {
    use super::*;

    /// #158: input written while the child is not reading must arrive once
    /// it does. The non-blocking master used to drop everything past the
    /// kernel's queue.
    #[test]
    fn input_to_a_slow_reader_is_queued_not_dropped() {
        const BYTES: usize = 300_000;
        let bash = crate::platform::find_on_path("bash").unwrap();
        let script = format!("stty raw -echo; sleep 1; head -c {BYTES} | wc -c");
        let argv = vec![
            bash.clone(),
            "--noprofile".into(),
            "--norc".into(),
            "-c".into(),
            script,
        ];
        let mut pty = UnixPty::spawn(&bash, &argv, &[], 24, 80).unwrap();
        // Let `stty` take effect before the burst, as a shell at a prompt has.
        std::thread::sleep(std::time::Duration::from_millis(300));
        pty.pty_write(&vec![b'x'; BYTES]);
        assert!(
            !pty.pending_input.borrow().is_empty(),
            "the burst fit the kernel queue; the test no longer exercises the backlog"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut output = Vec::new();
        let mut buf = [0u8; 4096];
        while std::time::Instant::now() < deadline
            && !String::from_utf8_lossy(&output).contains(&BYTES.to_string())
        {
            let (ready, _) = pty.poll(50);
            if ready {
                let n = pty.read_pty(&mut buf);
                if n > 0 {
                    output.extend_from_slice(&buf[..n as usize]);
                }
            }
        }
        let text = String::from_utf8_lossy(&output).into_owned();
        pty.close();
        unsafe { libc::kill(pty.child_pid, libc::SIGKILL) };
        pty.try_wait();
        assert!(text.contains(&BYTES.to_string()), "child counted: {text:?}");
        assert!(pty.pending_input.borrow().is_empty());
    }
}

#[cfg(test)]
mod waker_tests {
    use super::*;

    /// #226: a wake from another thread ends a long poll at once, and the
    /// wake is consumed so the next poll sleeps again.
    #[test]
    fn another_thread_ends_a_long_poll() {
        let sh = crate::platform::find_on_path("sh").unwrap();
        let argv = vec![sh.clone(), "-c".into(), "stty -echo; sleep 30".into()];
        let mut pty = UnixPty::spawn(&sh, &argv, &[], 24, 80).unwrap();
        // The test process's stdin may be at EOF, which polls as always
        // readable; leave it out as the loop does for a spent stdin.
        pty.stdin_dead.set(true);
        // Let the child settle so it produces no output during the test.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut buf = [0u8; 4096];
        while pty.poll(0).0 && pty.read_pty(&mut buf) > 0 {}

        let waker = pty.waker();
        let started = std::time::Instant::now();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            waker.wake();
        });
        pty.poll(10_000);
        let woke_after = started.elapsed();
        thread.join().unwrap();

        let started = std::time::Instant::now();
        pty.poll(200);
        let idle = started.elapsed();
        unsafe { libc::kill(pty.child_pid, libc::SIGKILL) };
        pty.close();
        let _ = pty.try_wait();
        assert!(
            woke_after < std::time::Duration::from_secs(2),
            "{woke_after:?}"
        );
        assert!(idle >= std::time::Duration::from_millis(150), "{idle:?}");
    }
}

#[cfg(test)]
mod exit_status_tests {
    use super::exit_code_from_status;

    #[test]
    fn decodes_normal_exit() {
        // `exit 42` → WIFEXITED, code 42.
        assert_eq!(exit_code_from_status(42 << 8), 42);
        assert_eq!(exit_code_from_status(0), 0);
    }

    #[test]
    fn decodes_signal_death() {
        // Killed by SIGKILL (9) → 128 + 9.
        assert_eq!(exit_code_from_status(libc::SIGKILL), 137);
    }
}

#[cfg(test)]
mod spawn_tests {
    use super::*;

    fn sh(script: &str) -> UnixPty {
        let sh = crate::platform::find_on_path("sh").unwrap();
        let argv = [sh.clone(), "-c".into(), script.into()];
        let pty = UnixPty::spawn(&sh, &argv, &[], 24, 80).unwrap();
        // The test process's own stdin has no part in this.
        pty.stdin_dead.set(true);
        pty
    }

    /// #269: a daemon started by a generator must not keep the terminal.
    #[test]
    fn other_children_do_not_inherit_the_master() {
        let mut pty = sh("sleep 5");
        let flags = unsafe { libc::fcntl(pty.master_fd, libc::F_GETFD) };
        unsafe { libc::kill(pty.child_pid, libc::SIGKILL) };
        pty.close();
        pty.try_wait();
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }

    /// #271: a child that has closed the terminal, but lives on.
    #[test]
    fn polling_a_hung_up_terminal_waits() {
        let mut pty = sh("exec sleep 20 </dev/null >/dev/null 2>&1");
        std::thread::sleep(std::time::Duration::from_millis(500));
        let mut buf = [0; 64];
        let started = std::time::Instant::now();
        let mut polls = 0;
        while started.elapsed() < std::time::Duration::from_millis(600) {
            if pty.poll(1000).0 {
                pty.read_pty(&mut buf);
            }
            polls += 1;
        }
        unsafe { libc::kill(pty.child_pid, libc::SIGKILL) };
        pty.close();
        pty.try_wait();
        assert!(polls < 30, "{polls} polls in 0.6 s");
    }
}
