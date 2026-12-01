//! Drives the real binary through a pty with stub `herdr`, shell and main
//! binaries that record what they receive.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < TIMEOUT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Harness {
    dir: PathBuf,
    child: Child,
    master: File,
    screen: String,
}

impl Harness {
    fn start(label: &str) -> Harness {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hsph-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("state")).unwrap();
        let p = |n: &str| dir.join(n);
        script(
            &p("herdr"),
            &format!("printf '%s\\n' \"$*\" >> '{}'", p("herdr.log").display()),
        );
        script(
            &p("zsh"),
            &format!(
                "{{ printf 'PWD=%s\\n' \"$PWD\"; \
                 for a in \"$@\"; do printf 'ARG=%s\\n' \"$a\"; done; \
                 printf 'PID=%s\\nPPID=%s\\n' \"$$\" \"$PPID\"; \
                 for f in pgid tpgid; do printf '%s=%s\\n' \"$f\" \"$(ps -o $f= -p $$ | tr -d ' ')\"; done; \
                 echo END; }} >> '{}'",
                p("shell.out").display()
            ),
        );
        script(
            &p("main"),
            &format!("printf '%s\\n' \"$*\" > '{}'", p("main.out").display()),
        );
        fs::write(p("preview.txt"), "\x1b[31mline one\x1b[0m\nline two\n").unwrap();

        let (master, slave) = openpty();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_herdr-sleep-ph"));
        cmd.args(["--pane", "1-2", "--name", "worker", "--kind", "claude"])
            .args(["--session", "sess-1", "--icon", "z", "--token", "sleep"])
            .arg("--state-dir")
            .arg(p("state"))
            .arg("--main-bin")
            .arg(p("main"))
            .arg("--herdr-bin")
            .arg(p("herdr"))
            .arg("--shell")
            .arg(p("zsh"))
            .arg("--cwd")
            .arg(&dir)
            .arg("--preview")
            .arg(p("preview.txt"))
            .args(["--", "claude", "--resume", "sess-1"])
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        Harness {
            dir,
            child,
            master,
            screen: String::new(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Reads the pty until `needle` shows up on the screen.
    fn expect_screen(&mut self, needle: &str) {
        let start = Instant::now();
        while !self.screen.contains(needle) {
            assert!(
                start.elapsed() < TIMEOUT,
                "timed out waiting for {needle:?}, got {:?}",
                self.screen
            );
            let mut buf = [0u8; 4096];
            match self.master.read(&mut buf) {
                Ok(n) if n > 0 => self.screen.push_str(&String::from_utf8_lossy(&buf[..n])),
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn type_bytes(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }

    fn herdr_log(&self) -> Vec<String> {
        fs::read_to_string(self.path("herdr.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// Waits for the stub shell to have run `count` times; what each run recorded.
    fn shell_runs(&self, count: usize) -> Vec<Vec<String>> {
        let read = || {
            fs::read_to_string(self.path("shell.out"))
                .unwrap_or_default()
                .split("END\n")
                .filter(|run| !run.is_empty())
                .map(|run| run.lines().map(String::from).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };
        wait_for("the shell to run", || read().len() >= count);
        read()
    }

    /// What the first run of the stub shell recorded.
    fn shell_record(&self) -> Vec<String> {
        self.shell_runs(1).remove(0)
    }

    fn rss_kib(&self) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .expect("VmRSS")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn openpty() -> (File, OwnedFd) {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: valid out pointers; the fds are owned right after.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty");
    // SAFETY: openpty returned two fresh descriptors.
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // SAFETY: the master is a valid fd; keep it out of the child, read without blocking.
    unsafe {
        libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    (master, slave)
}

fn seq_of(line: &str) -> u64 {
    let mut words = line.split(' ');
    words.find(|w| *w == "--seq").expect("--seq");
    words.next().unwrap().parse().unwrap()
}

#[test]
fn declares_shows_replays_and_hands_over() {
    let mut h = Harness::start("typed");
    h.expect_screen("is asleep");

    assert!(h.screen.contains("line one") && h.screen.contains("line two"));
    assert!(
        !h.screen.contains("\x1b[31m"),
        "preview escapes must be stripped"
    );
    assert!(h.screen.contains(
        "z  worker (claude) is asleep. Focus this pane, press any key or send a prompt to wake it."
    ));
    assert!(h.screen.contains("session: sess-1"));

    wait_for("the identity to be declared", || h.herdr_log().len() >= 6);
    let log = h.herdr_log();
    let src = "--source pepsit36.herdr-sleep";
    assert_eq!(log.len(), 6, "{log:?}");
    assert!(log[0].starts_with(&format!("pane report-agent 1-2 {src} --seq ")));
    assert!(
        log[0].ends_with(
            "--agent sleeping-claude --state idle --message sleeping --agent-session-id sess-1"
        ),
        "{}",
        log[0]
    );
    assert!(log[1].starts_with(&format!("pane report-agent-session 1-2 {src} --seq ")));
    assert!(log[1].ends_with("--agent-session-id sess-1"), "{}", log[1]);
    assert_eq!(log[2], "agent rename 1-2 worker");
    assert!(
        log[3].starts_with("pane report-metadata 1-2 --source"),
        "{}",
        log[3]
    );
    assert!(log[3].ends_with("--token sleep=z"), "{}", log[3]);
    // The stub reports no name, as Herdr does once its own detection cleared
    // it: the name is given again.
    assert_eq!(log[4], "agent get 1-2");
    assert_eq!(log[5], "agent rename 1-2 worker");

    #[cfg(target_os = "linux")]
    {
        let rss = h.rss_kib();
        println!("RSS while waiting: {rss} kB");
        // The unoptimised test binary is larger than the release one the
        // plugin ships; the release budget is 3000 kB, the e2e target.
        let budget = if cfg!(debug_assertions) { 4096 } else { 3000 };
        assert!(rss < budget, "RSS {rss} kB over {budget} kB");
    }

    h.type_bytes(b"hello\r");
    let shell = h.shell_record();
    assert_eq!(shell[0], format!("PWD={}", h.dir.display()));
    assert_eq!(&shell[1..3], ["ARG=-i".to_string(), "ARG=-c".to_string()]);
    assert_eq!(shell[3], "ARG=claude --resume sess-1");

    let replay = h.path("state/replay-1-2.txt");
    // Enter was pressed: the file ends with a newline.
    assert_eq!(fs::read_to_string(&replay).unwrap(), "hello\n");
    wait_for("the replay process", || h.path("main.out").exists());
    wait_for("the replay process output", || {
        fs::read_to_string(h.path("main.out")).is_ok_and(|s| !s.is_empty())
    });
    assert_eq!(
        fs::read_to_string(h.path("main.out")).unwrap().trim(),
        format!(
            "replay --pane 1-2 --name worker --kind claude --file {}",
            replay.display()
        )
    );

    let log = h.herdr_log();
    assert_eq!(log.len(), 8, "{log:?}");
    assert!(
        log[6].starts_with("pane report-metadata 1-2 --source"),
        "{}",
        log[6]
    );
    assert!(log[6].ends_with("--clear-token sleep"), "{}", log[6]);
    assert!(log[7].starts_with(&format!("pane release-agent 1-2 {src} --seq ")));
    assert!(log[7].ends_with("--agent sleeping-claude"), "{}", log[7]);
    let seqs: Vec<u64> = [
        "pane report-agent ",
        "pane report-agent-session",
        "pane report-metadata",
        "pane release-agent",
    ]
    .iter()
    .flat_map(|p| log.iter().filter(move |l| l.starts_with(p)))
    .map(|l| seq_of(l))
    .collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), seqs.len(), "seq values must be distinct");
    let in_order: Vec<u64> = log
        .iter()
        .filter(|l| !l.starts_with("agent "))
        .map(|l| seq_of(l))
        .collect();
    assert!(in_order.windows(2).all(|w| w[0] < w[1]), "{in_order:?}");
}

#[test]
fn text_without_enter_is_not_marked_as_submitted() {
    let mut h = Harness::start("noenter");
    h.expect_screen("is asleep");
    h.type_bytes(b"fix the");
    h.shell_record();
    wait_for("the replay to start", || h.path("main.out").exists());
    assert_eq!(
        fs::read_to_string(h.path("state/replay-1-2.txt")).unwrap(),
        "fix the"
    );
}

#[test]
fn control_keys_wake_with_nothing_to_type() {
    let mut h = Harness::start("ctrl");
    h.expect_screen("is asleep");
    h.type_bytes(b"\x03\x03\x04");
    let shell = h.shell_record();
    assert_eq!(shell[1], "ARG=-i");
    // The Replay still runs (it restores the name) but has nothing to type.
    wait_for("the replay to start", || h.path("main.out").exists());
    assert_eq!(
        fs::read_to_string(h.path("state/replay-1-2.txt")).unwrap(),
        ""
    );
}

#[test]
fn a_stop_signal_releases_the_agent_and_ends_the_placeholder() {
    let mut h = Harness::start("term");
    h.expect_screen("is asleep");
    wait_for("the identity to be declared", || h.herdr_log().len() >= 6);
    // SAFETY: signals the child the harness started.
    unsafe { libc::kill(h.child.id() as libc::pid_t, libc::SIGTERM) };
    wait_for("the placeholder to end", || {
        h.child.try_wait().unwrap().is_some()
    });
    assert!(
        h.herdr_log()
            .iter()
            .any(|l| l.starts_with("pane release-agent 1-2")),
        "{:?}",
        h.herdr_log()
    );
    // Nobody asked for a Wake: no Replay, no shell.
    assert!(!h.path("main.out").exists() && !h.path("shell.out").exists());
}

#[test]
fn the_agent_is_a_foreground_job_of_the_placeholder_then_the_shell_takes_over() {
    let mut h = Harness::start("job");
    h.expect_screen("is asleep");
    h.type_bytes(b"\r");
    let runs = h.shell_runs(2);
    let field = |run: &[String], key: &str| {
        run.iter()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} in {run:?}"))
            .to_string()
    };
    let (job, login) = (&runs[0], &runs[1]);
    // The job leads its own group, which owns the terminal, and its parent is
    // the Placeholder: a Sleep sees an agent that is a job of the pane's shell.
    assert_eq!(field(job, "PPID"), h.child.id().to_string());
    assert_eq!(field(job, "pgid"), field(job, "PID"));
    assert_eq!(field(job, "tpgid"), field(job, "PID"));
    // Once the agent has quit, the login shell replaces the Placeholder.
    assert_eq!(login[1], "ARG=-l");
    assert_eq!(field(login, "PID"), h.child.id().to_string());
}

#[test]
fn a_resume_that_fails_at_once_is_explained_before_the_login_shell() {
    let mut h = Harness::start("failing");
    // The stub shell fails the first time only.
    script(
        &h.path("zsh"),
        &format!(
            "if [ \"$1\" = -i ]; then exit 3; fi; echo started > '{}'",
            h.path("shell.out").display()
        ),
    );
    h.expect_screen("is asleep");
    h.type_bytes(b"\r");
    h.expect_screen("could not be resumed (exit status 3)");
    wait_for("the login shell", || h.path("shell.out").exists());
}
