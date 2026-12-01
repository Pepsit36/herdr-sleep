---
status: accepted
date: 2026-11-07
---

# Replace the pane's shell with the Placeholder via `exec`

Sleeping must keep the pane (position, cwd, name, Herdr identity) and leave as little as possible resident. Alternatives were a `SIGSTOP`-ed agent (frees no memory), closing and recreating the pane (loses layout, name and focus events), or keeping the shell alive and running the Placeholder as its child (5–10 MB of shell per sleeping pane). We instead run `exec <placeholder>` in the pane's shell: the shell process is replaced, nothing else stays resident, and on Wake the Placeholder `exec`s the user's shell again to launch the agent and fall back to a login shell afterwards.

## Consequences

- The plugin must wait for Herdr to release the native agent identity before the Placeholder reports its own, otherwise the pane shows a stale agent.
- The Placeholder must restore the terminal state (termios, cwd) before handing over to the shell.
- On Wake the Placeholder stays the pane's process while the agent runs: it starts the user's shell with the resume command (`-i -c`, so aliases and `PATH` apply) as a foreground job in a process group of its own, waits for it, then `exec`s a login shell. The agent is thus a job of the pane's process, which the Sleep guard and its detection of a quit rely on. Handing the shell a script that ends in `exec` left the agent in the shell's own group with fish (`at_shell` was true while it ran) and made the woken agent impossible to put to sleep again. The resume command is the only thing the shell parses, quoted, so there is no per-shell syntax; the Placeholder reads the exit status itself.
