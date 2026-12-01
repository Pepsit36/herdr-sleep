//! Terminal handling, straight on `libc`. All the `unsafe` of the crate lives
//! here.

use std::io;
use std::mem::MaybeUninit;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};

const STDIN: libc::c_int = 0;
const SILENCE_MS: libc::c_int = 250;
const CAP: usize = 64 * 1024;
/// How often a wait without a deadline looks at [`STOPPED`].
const STOP_CHECK_MS: libc::c_int = 500;

/// Set by the handler of SIGTERM, SIGINT and SIGHUP. The waits notice it, so the
/// Placeholder ends through its normal path: the terminal settings come back and
/// the Sleeping agent is released.
static STOPPED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_signal: libc::c_int) {
    STOPPED.store(true, Ordering::Relaxed);
}

/// Routes the signals that end the Placeholder to [`STOPPED`], without
/// `SA_RESTART` so a blocked wait is interrupted.
pub fn catch_stop_signals() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: `action` is fully initialised and the handler only stores
        // to an atomic, which is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

pub fn stopped() -> bool {
    STOPPED.load(Ordering::Relaxed)
}

/// Whether standard input is a terminal.
pub fn is_tty() -> bool {
    // SAFETY: plain libc call on fd 0.
    unsafe { libc::isatty(STDIN) == 1 }
}

/// Raw mode on standard input; the previous settings come back on drop.
pub struct RawMode {
    saved: libc::termios,
}

impl RawMode {
    /// `None` when standard input is not a terminal.
    pub fn enter() -> Option<RawMode> {
        // SAFETY: plain libc calls on fd 0; `termios` is fully written by a
        // successful `tcgetattr` before it is read.
        unsafe {
            if libc::isatty(STDIN) != 1 {
                return None;
            }
            let mut term = MaybeUninit::<libc::termios>::uninit();
            if libc::tcgetattr(STDIN, term.as_mut_ptr()) != 0 {
                return None;
            }
            let saved = term.assume_init();
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(STDIN, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(RawMode { saved })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: restores settings read by `tcgetattr` earlier.
        unsafe {
            libc::tcsetattr(STDIN, libc::TCSANOW, &self.saved);
        }
    }
}

/// Waits until standard input is readable (or `timeout_ms` passes; negative
/// waits until a stop signal). A stop signal is an `Interrupted` error.
fn poll_in(timeout_ms: libc::c_int) -> io::Result<bool> {
    loop {
        if stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut fd = libc::pollfd {
            fd: STDIN,
            events: libc::POLLIN,
            revents: 0,
        };
        let slice = if timeout_ms < 0 {
            STOP_CHECK_MS
        } else {
            timeout_ms
        };
        // SAFETY: `fd` is a valid pollfd and the count is 1.
        let n = unsafe { libc::poll(&mut fd, 1, slice) };
        if n > 0 || (n == 0 && timeout_ms >= 0) {
            return Ok(n > 0);
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

/// Appends one chunk to `data`; `false` on end of input or error.
fn read_chunk(data: &mut Vec<u8>) -> bool {
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        let n = unsafe { libc::read(STDIN, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            data.extend_from_slice(&buf[..n as usize]);
            return true;
        }
        if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Blocks until any byte arrives, then keeps reading until the input has been
/// silent for 250 ms (or 64 KiB were read) and returns everything read.
///
/// Without a terminal there is nothing to wait for: the process sleeps until
/// a stop signal. `None` when the terminal went away (end of input or an
/// error before any key) or a stop signal came: nobody asked for a Wake.
pub fn capture(is_tty: bool) -> Option<Vec<u8>> {
    if !is_tty {
        while !stopped() {
            // SAFETY: no descriptors are polled; this only sleeps until a signal or the timeout.
            unsafe { libc::poll(std::ptr::null_mut(), 0, STOP_CHECK_MS) };
        }
        return None;
    }
    let mut data = Vec::new();
    loop {
        match poll_in(-1) {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => return None,
        }
    }
    if !read_chunk(&mut data) {
        return None;
    }
    while data.len() < CAP {
        match poll_in(SILENCE_MS) {
            Ok(true) if read_chunk(&mut data) => {}
            _ => break,
        }
    }
    Some(data)
}

/// Starts `cmd` as the foreground job of the terminal: it leads a process
/// group of its own, which is handed the terminal before it runs. Everything
/// it starts shares that group, so the pane's foreground group is the job's
/// leader, a child of this process, as it would be for a job of a shell.
pub fn spawn_job(cmd: &mut Command) -> io::Result<Child> {
    // Taking the terminal from the background raises SIGTTOU; the job gets the
    // default action back before it runs.
    // SAFETY: `signal` is async-signal-safe, so are the calls below, which run
    // between fork and exec.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            libc::tcsetpgrp(STDIN, libc::getpid());
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            Ok(())
        });
    }
    let child = cmd.spawn();
    if child.is_err() {
        // SAFETY: restores the default action.
        unsafe { libc::signal(libc::SIGTTOU, libc::SIG_DFL) };
    }
    child
}

/// Waits for the job started by [`spawn_job`] and takes the terminal back, with
/// the default action of SIGTTOU restored. Returns its exit status as a shell
/// reports it (128 plus the signal for a job that was killed). A stop signal
/// sent to this process is passed to the job as a hangup.
pub fn wait_job(child: &mut Child) -> i32 {
    let pid = child.id() as libc::pid_t;
    let mut forwarded = false;
    let status = loop {
        let mut raw: libc::c_int = 0;
        // SAFETY: `raw` is a valid out pointer.
        let r = unsafe { libc::waitpid(pid, &mut raw, 0) };
        if r == pid {
            break if libc::WIFEXITED(raw) {
                libc::WEXITSTATUS(raw)
            } else if libc::WIFSIGNALED(raw) {
                128 + libc::WTERMSIG(raw)
            } else {
                1
            };
        }
        if r < 0 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break 1;
            }
            if stopped() && !forwarded {
                forwarded = true;
                // SAFETY: signals the job's own group.
                unsafe { libc::kill(-pid, libc::SIGHUP) };
            }
        }
    };
    // SAFETY: plain libc calls; SIGTTOU is still ignored while the terminal is taken back.
    unsafe {
        libc::tcsetpgrp(STDIN, libc::getpgrp());
        libc::signal(libc::SIGTTOU, libc::SIG_DFL);
    }
    status
}
