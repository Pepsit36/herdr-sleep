//! Giving the pane back: save the Captured input, start the Replay, restore
//! the terminal and `exec` the user's shell to Wake the Agent.

use crate::args::Args;
use crate::input::captured as capture_of;
use crate::tty::{self, RawMode};
use std::fs;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// Quotes one word for a POSIX shell.
pub fn shell_quote(word: &str) -> String {
    // A leading `=` is a command lookup in zsh.
    let plain = !word.is_empty()
        && !word.starts_with('=')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Seconds after the shell started within which a failing resume command is
/// reported: it did not get to run, as opposed to an agent the user quit.
const QUICK_FAILURE_SECS: u32 = 10;

/// POSIX `sh` helper run after the resume command with its exit status, the
/// command line and the wall-clock second the Wake started at. It says what
/// happened when the resume command failed within [`QUICK_FAILURE_SECS`] of
/// the Wake, so the pane is not silently left at a bare shell. The shell of
/// the pane is the same process as the Placeholder, so its own age would be
/// the age of the pane: the Wake time is given instead.
fn failure_report() -> String {
    format!(
        concat!(
            "[ \"$1\" = 0 ] && exit 0; ",
            "now=$(date +%s); ",
            "[ $((now - $3)) -lt {limit} ] 2>/dev/null || exit 0; ",
            "printf \"\\nherdr-sleep: the agent could not be resumed (exit status %s).\\n\" \"$1\"; ",
            "printf \"herdr-sleep: command tried: %s\\n\" \"$2\"; ",
            "printf \"herdr-sleep: the session may have no saved conversation. This is a plain shell.\\n\\n\""
        ),
        limit = QUICK_FAILURE_SECS
    )
}

/// The command the user's shell is asked to run: the resume command, quoted.
/// It stays free of any shell syntax beyond quoting, so it parses the same in
/// every shell; the exit status is read by the Placeholder, not by the script.
fn resume_line(resume: &[String]) -> String {
    let words: Vec<String> = resume.iter().map(|w| shell_quote(w)).collect();
    words.join(" ")
}

/// What to tell the user about a resume command that ended with `status`:
/// nothing when it succeeded or ran for [`QUICK_FAILURE_SECS`] or more (an
/// agent the user quit).
fn failure_message(status: i32, line: &str, woke_at: u64) -> String {
    if status == 0 {
        return String::new();
    }
    Command::new("sh")
        .args(["-c", &failure_report(), "sh"])
        .arg(status.to_string())
        .arg(line)
        .arg(woke_at.to_string())
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

fn report_failure(status: i32, line: &str, woke_at: u64) {
    let message = failure_message(status, line, woke_at);
    let _ = io::stdout().write_all(message.as_bytes());
    let _ = io::stdout().flush();
}

/// Keeps `[A-Za-z0-9_-]`, replaces anything else with `_`.
pub fn sanitize_pane(pane: &str) -> String {
    pane.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn replay_path(state_dir: &str, pane: &str) -> PathBuf {
    Path::new(state_dir).join(format!("replay-{}.txt", sanitize_pane(pane)))
}

/// Arguments of the detached replay process (after the program).
pub fn replay_args(args: &Args, file: &Path) -> Vec<String> {
    let mut v = vec!["replay".to_string(), "--pane".into(), args.pane.clone()];
    if let Some(name) = &args.name {
        v.extend(["--name".to_string(), name.clone()]);
    }
    v.extend([
        "--kind".to_string(),
        args.kind.clone(),
        "--file".into(),
        file.to_string_lossy().into_owned(),
    ]);
    v
}

/// Writes the file atomically: temporary file, then rename.
fn write_replay(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

fn spawn_replay(args: &Args, file: &Path) -> io::Result<()> {
    let mut cmd = Command::new(&args.main_bin);
    cmd.args(replay_args(args, file))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and allowed between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    // Not waited for: it outlives the exec below.
    cmd.spawn().map(drop)
}

/// Seconds since the Unix epoch.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The first directory that still exists: the pane's, `$HOME`, `/`.
fn working_dir(cwd: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    [cwd, home.as_str(), "/"]
        .iter()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .find(|d| d.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Saves and replays the Captured input, restores the terminal and replaces
/// this process by the user's shell. Only returns when nothing could be
/// executed.
pub fn run(args: &Args, raw: Option<RawMode>, captured: &[u8]) -> ExitCode {
    // The file holds the text, and a final newline when the user pressed
    // Enter after it: the Replay presses Enter only then.
    let typed = capture_of(captured);
    let text = if typed.submitted && !typed.text.is_empty() {
        format!("{}\n", typed.text)
    } else {
        typed.text
    };
    // Started even with nothing to type: the Replay also gives the pane its
    // name back, which Herdr forgot while the Placeholder held the pane.
    let file = replay_path(&args.state_dir, &args.pane);
    match write_replay(&file, &text) {
        Ok(()) => {
            if let Err(e) = spawn_replay(args, &file) {
                eprintln!("herdr-sleep-ph: cannot start {}: {e}", args.main_bin);
            }
        }
        Err(e) => eprintln!("herdr-sleep-ph: cannot write {}: {e}", file.display()),
    }

    drop(raw);
    let dir = working_dir(&args.cwd);
    if let Err(e) = std::env::set_current_dir(&dir) {
        eprintln!("herdr-sleep-ph: cannot enter {}: {e}", dir.display());
    }

    // The user's shell runs the resume command, so aliases and `PATH` apply,
    // but as a job of this process: the pane's shell is the Placeholder until
    // the agent quits. A Sleep then sees the agent as a job of the shell, and
    // quitting it hands the terminal back to a login shell exec'd below.
    let line = resume_line(&args.resume);
    let woke_at = now_secs();
    let base = Path::new(&args.shell)
        .file_name()
        .map_or_else(|| "sh".into(), |n| n.to_string_lossy().into_owned());
    let mut job = Command::new(&args.shell);
    job.arg0(format!("-{base}"))
        .args(["-i", "-c", &line])
        .env("PWD", &dir);
    match tty::spawn_job(&mut job) {
        Ok(mut child) => {
            let status = tty::wait_job(&mut child);
            if tty::stopped() {
                return ExitCode::from(1);
            }
            report_failure(status, &line, woke_at);
            let err = Command::new(&args.shell).arg("-l").env("PWD", &dir).exec();
            eprintln!("herdr-sleep-ph: cannot run {}: {err}", args.shell);
            // The agent already ran: resuming it again would be wrong.
            return ExitCode::from(127);
        }
        Err(err) => eprintln!("herdr-sleep-ph: cannot run {}: {err}", args.shell),
    }

    let err = Command::new(&args.resume[0])
        .args(&args.resume[1..])
        .env("PWD", &dir)
        .exec();
    eprintln!("herdr-sleep-ph: cannot run {}: {err}", args.resume[0]);
    ExitCode::from(127)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::sample;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("claude"), "claude");
        assert_eq!(shell_quote("--resume=a/b.c"), "--resume=a/b.c");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("a\nb"), "'a\nb'");
    }

    #[test]
    fn the_resume_command_is_quoted_and_nothing_else() {
        let resume = vec!["claude".to_string(), "--resume".into(), "s 1".into()];
        assert_eq!(resume_line(&resume), "claude --resume 's 1'");
    }

    #[test]
    fn a_quick_failure_is_explained() {
        let text = failure_message(3, "sh -c 'exit 3'", now_secs());
        assert!(
            text.contains("could not be resumed (exit status 3)"),
            "{text}"
        );
        assert!(text.contains("command tried: sh -c 'exit 3'"), "{text}");
    }

    #[test]
    fn a_failure_long_after_the_wake_is_an_agent_the_user_quit() {
        assert_eq!(failure_message(3, "claude", now_secs() - 60), "");
    }

    #[test]
    fn a_successful_resume_prints_nothing() {
        assert_eq!(failure_message(0, "claude", now_secs()), "");
    }

    #[test]
    fn pane_ids_are_sanitised() {
        assert_eq!(sanitize_pane("w1-2_a"), "w1-2_a");
        assert_eq!(sanitize_pane("../a b:c"), "___a_b_c");
        assert_eq!(
            replay_path("/state", "w:1"),
            PathBuf::from("/state/replay-w_1.txt")
        );
    }

    #[test]
    fn replay_command_omits_an_absent_name() {
        let mut a = sample();
        let file = Path::new("/state/replay-w1-2.txt");
        assert_eq!(
            replay_args(&a, file).join(" "),
            "replay --pane w1-2 --name worker --kind claude --file /state/replay-w1-2.txt"
        );
        a.name = None;
        assert_eq!(
            replay_args(&a, file).join(" "),
            "replay --pane w1-2 --kind claude --file /state/replay-w1-2.txt"
        );
    }

    #[test]
    fn replay_file_is_written_atomically() {
        let dir = std::env::temp_dir().join(format!("hsph-handoff-{}", std::process::id()));
        let file = dir.join("sub").join("replay-p.txt");
        write_replay(&file, "hello").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
        assert!(!file.with_extension("tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_cwd_falls_back() {
        assert_eq!(working_dir("/"), PathBuf::from("/"));
        let fallback = working_dir("/definitely/not/here");
        assert!(fallback.is_dir());
    }
}
