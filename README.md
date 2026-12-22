# termrevive

Save your terminal sessions and get them back after a reboot: windows, tabs,
splits, working directories **and the programs that were running** — every
coding agent resumes its own conversation (Claude Code, Codex, Mistral Vibe,
opencode, Kilo, in the directory or worktree it was in), editors and `ssh`
reopen, unknown commands are typed back without being run.

Both sides are pluggable: terminals (*backends*) and agent CLIs (*harnesses*)
are one file each — see [CONTRIBUTING.md](CONTRIBUTING.md).

## Supported terminals (macOS)

| Terminal | Tabs | Splits | Pane ↔ shell pairing | Needs | `doctor --fix` sets |
| --- | --- | --- | --- | --- | --- |
| **Ghostty** ≥ 1.3 | yes | yes (side by side) | by score (title, cwd) | Automation permission | `window-save-state = never` |
| **iTerm2** | yes | yes (side by side) | exact (tty) | Automation permission | `ApplePersistenceIgnoreState` |
| **kitty** | yes | yes (in the tab's layout) | exact (shell pid) | remote control on a unix socket | `allow_remote_control`, `listen_on` in kitty.conf |
| **Terminal.app** | each tab comes back as a window | — | exact (tty) | Automation permission | `ApplePersistenceIgnoreState` |

One snapshot holds every terminal that runs; `--backend <name>` (`ghostty`,
`iterm2`, `kitty`, `terminal`) restricts any command to one of them. Missing
yours? Adding a terminal is one file — see [CONTRIBUTING.md](CONTRIBUTING.md),
or open a *Terminal support request* issue.

## Supported coding agents

| Harness | How the running session is found | Resumed with |
| --- | --- | --- |
| **Claude Code** | `~/.claude/sessions/<pid>.json`, registered by the CLI itself | `claude --resume <id>` |
| **Codex** | active threads (`~/.codex/thread-writer-locks`), matched by directory and start time in their rollout | `codex resume <id>` |
| **Mistral Vibe** | `~/.vibe/logs/session/active/*.lock.json`, held by a process on the pane's tty | `vibe --resume <id>` |
| **opencode** | its SQLite database (`session_v2`/`session`): top-level sessions of the directory active since the CLI started | `opencode --session <id>` |
| **Kilo** | same as opencode, in `~/.local/share/kilo/kilo.db` | `kilo --session <id>` |

The commands are typed in your shell, so aliases and wrappers apply
(`codex=codexfeine`…). An agent whose session can't be found yet (started, no
prompt sent) comes back as its command line, typed but not run. Your own
`[[rule]]` can change any of them (`match = "codex"`, `{session_id}`). Missing
an agent? Adding a harness is one file — see [CONTRIBUTING.md](CONTRIBUTING.md),
or open an *Agent support request* issue.

## Install

```sh
brew install maxgfr/tap/termrevive
# or from source
cargo install --git https://github.com/maxgfr/termrevive

termrevive doctor
termrevive doctor --fix   # once: the settings in the table above
```

Terminals must not reopen their own windows at launch, on top of the restored
ones: `doctor --fix` turns that off for every installed terminal it supports
(`termrevive install --auto-restore` does it too). kitty has to be restarted
after its fix, which also moves a `listen_on unix:/tmp/kitty` set by earlier
versions into your own temporary directory. `doctor` follows the files a
config includes (Ghostty's `config-file`, kitty's `include`, `globinclude`
and `envinclude`; not `geninclude`, which runs a program). The first run asks macOS for *Automation* permission per
terminal.

## Use

```sh
termrevive save              # snapshot now
termrevive show              # what restore would bring back (see below), pane by pane
termrevive restore           # after a reboot, from a fresh terminal window
termrevive restore --dry-run # print what would run instead
termrevive list              # snapshots, newest first (last 30 kept), with their IDs
termrevive show 3fa9         # what the snapshot with that ID holds
termrevive restore 3fa9      # restore that one
```

An ID stays the same while other snapshots come and go. `latest`, `previous`
(the last snapshot before this boot) and the path of a file work in its place;
`list --paths` prints the files.

`save` fails, and writes nothing, when no running terminal could be read. When
only some could, the others keep their windows from the previous snapshot, and
`save` says so.

`restore` refuses to run when a terminal already has more than one pane open
(it would duplicate them); `--force` overrides that, `--backend` restores one
terminal only.

The first save after a reboot keeps the last snapshot from before it as
`previous-boot.json` (shown at the end of `list`). Until that boot is restored
or you `termrevive save` by hand, and for a day at most, `restore` and `show`
use it rather than the latest snapshot, which by then may only hold the fresh
windows auto-saved since; they say so, and an ID picks any other (past
the day, they still point to it). A restore that fails, by hand or at login,
leaves this as it was, so a retry by hand restores the same snapshot. Snapshots and the log are readable by their owner
only: command lines can carry secrets.

Past 30 snapshots, the oldest are removed, except the one with the most panes
from the last day when the latest has fewer: a terminal that stays half
readable cannot push the last complete snapshot out. When `latest.json` is
missing or no longer parses, `restore` and `show` use the newest snapshot that
does and say so, and the next save replaces it.

### Automatic (optional)

```sh
termrevive install                 # restore at login, then save every 10 min and when the Mac struggles
termrevive install --shell         # the same, started by your shell instead: no macOS notification
termrevive install --auto-save     # save only (--interval to change the period)
termrevive install --auto-restore  # restore only
termrevive install --no-pressure   # save on the interval only
termrevive install --backend kitty # one terminal only
termrevive status                  # how it is installed, whether it runs, the last save
termrevive uninstall               # removes either mode and stops the agent
```

Both modes run the same single process, `termrevive agent`, which restores
and then saves in a loop; they differ in what starts it. termrevive never
shows a notification; everything goes to its log.

| | LaunchAgent (`install`) | Shell hook (`install --shell`) |
| --- | --- | --- |
| Starts | at login, before any terminal | with the first terminal (interactive shell) you open |
| Restores | at login | when that first terminal opens after a reboot |
| macOS notice | "background item added", once per install or binary change | none |
| Set up in | `~/Library/LaunchAgents/com.termrevive.agent.plist` | a marked block in your shell's startup file |

- **LaunchAgent**: `com.termrevive.agent`, started once at login. macOS shows
  its "background item" notice when the agent is installed or its binary
  changes — not on every save (agents of termrevive ≤ 1.2 were relaunched
  every 2 minutes and could trigger it each time; `install` replaces them).
- **Shell hook**: a block between `# >>> termrevive >>>` and
  `# <<< termrevive <<<` in the startup file of the shell `$SHELL` names (a
  symlinked file is edited where it points):

  | Shell | File |
  | --- | --- |
  | zsh | `${ZDOTDIR:-$HOME}/.zshrc` |
  | bash | `~/.bashrc`, and `~/.bash_profile` (or `.bash_login`, or `.profile`: the one bash reads), which macOS terminals read, unless it sources `.bashrc` |
  | fish | `~/.config/fish/conf.d/termrevive.fish` |
  | sh, dash | `~/.profile`, read by login shells (what terminals start); a non-login `sh -i` reads only `$ENV` and runs no hook |
  | ksh | `~/.profile` and `~/.kshrc` (ksh93's `$ENV` by default); a login ksh runs it twice, the second run finding the agent started |
  | tcsh, csh | `~/.tcshrc`, else `~/.cshrc` (on macOS, csh is tcsh and reads the same files) |

  Other shells (nushell, elvish, xonsh…) are refused: use `termrevive
  install`. Each new interactive shell (for csh, one with `$prompt` set)
  runs `termrevive agent --detach`, which returns at once: it starts
  the agent in the background (in a session of its own, so closing the
  window does not stop it) unless one already runs. It costs one short
  process per shell, prints nothing, and does nothing over ssh
  (`$SSH_CONNECTION`), when `TERMREVIVE_NO_AGENT` is set, or when the binary
  is gone. Any interactive shell counts, an editor's terminal included. After
  a reboot, the restore runs when you open your first terminal, and closes
  that terminal's blank window like the default window of a terminal it
  launches (see *Auto-restore* below). `install --shell` (re)starts the agent at once.
- `uninstall` leaves the terminal settings a restore needs (`doctor --fix`, the
  table at the top) as they are, and names them: without restores, remove them
  to let a terminal reopen its own windows again.
- One agent at a time, whichever way it started: it holds a lock
  (`~/.local/state/termrevive/agent.lock`) and another one exits silently.
  Installing one mode removes the other, once the new one is in place;
  running `install` again with nothing changed does nothing.

- Auto-save runs every 10 minutes (`--interval`, 30 s at least), and also as
  soon as the Mac starts struggling — memory pressure rising to warn or
  critical, or the load reaching twice the number of cores — at most every
  90 s, and every 5 minutes while memory pressure stays critical: a Mac short
  of memory may end in a forced reboot. The log says why such a save happened
  (`saved … (memory pressure: warn)`). The timer follows the wall clock, so a
  save that came due while the Mac slept happens right after it wakes.
  Snapshots are flushed to the disk itself (`F_FULLFSYNC`), so a forced reboot
  right after a save keeps it.
- Auto-save writes only when something changed, never while a restore runs,
  never when no terminal runs, and — when auto-restore is on — not after a
  reboot until that boot's restore has happened (the automatic one, or a
  `termrevive restore` of the whole snapshot), so a fresh empty terminal
  can't overwrite the snapshot you want back. A terminal that runs but cannot
  be read keeps its windows from the previous snapshot.
- Auto-restore runs at login (shell hook: with the first terminal), only from
  a snapshot of a previous boot, once per boot (not tried again if it fails or
  the agent is killed during it: `termrevive restore` retries it). It starts
  each terminal if needed and closes its blank startup window, when it is
  certain that nobody used it: the terminal's only window, with a single pane
  whose shell runs nothing and showed nothing past its first prompt (within
  two seconds of its start, or of the hook's). In doubt the window stays.
  Installing it also applies `doctor --fix`.
- Log: `~/.local/state/termrevive/logs/agent.log`. A skip or a warning is
  logged when it appears, not again while it repeats; past 1 MB the log moves
  to `agent.log.1`. A terminal that stops answering is given up after a minute
  (longer for a restore, in proportion to its panes; 15 s for `kitten @` and
  the system tools) instead of blocking the agent.
- launchd does not pass your shell's environment on: `install` copies the
  variables that move termrevive's or an agent's files (`XDG_STATE_HOME`,
  `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
  `VIBE_HOME`, `KITTY_CONFIG_DIRECTORY`) into the agent. Run it again after
  changing one of them. The shell hook's agent inherits the shell's.
- After a `brew upgrade`, run the same `termrevive install` (or
  `install --shell`) again: the agent keeps running the previous binary until
  then, and macOS may refuse the LaunchAgent's next launch
  (`OS_REASON_CODESIGNING`) until it is re-registered.

## Agent skill

```sh
npx skills add maxgfr/termrevive            # pick the agents interactively
npx skills add maxgfr/termrevive -a claude-code
```

The `termrevive` skill teaches Claude Code, Codex and other agents to save
before a restart, check `show` before restoring, and ask before `--force`,
`install` or `doctor --fix`. The `termrevive-background` skill covers the
automatic mode: reading `termrevive status` and the log, choosing between the
LaunchAgent and the shell hook, switching, re-installing after an upgrade and
uninstalling, asking before each change. `termrevive skill` and
`termrevive skill background` print the copies that ship with the installed
CLI.

## Rules

`termrevive config --init` writes a commented `~/.config/termrevive/config.toml`.
Rules map the foreground program to what gets typed in the new pane:

```toml
[restore]
delay_ms = 300            # pause between tabs, so 100 Claude sessions don't start at once

[[rule]]
match = ["npm", "pnpm"]
command = "{argv}"
run = false               # type it, don't press Enter

[default]                 # anything not matched
command = "{argv}"
run = false
```

Your rules come first (matched on the program or on the harness name), then
each harness's resume command for agent sessions, then the built-ins
(`builtin_rules = false` to drop them): editors, pagers, `ssh`, `htop`,
`lazygit`… → rerun `{argv}`; an `ssh` or `mosh` that runs a command on the
remote host (`ssh host 'rm -rf build'`, `ssh -o RemoteCommand=…`) is only
typed, and so are an `ssh` with a `LocalCommand` option and a `mosh`
with `--ssh`/`--server`/`--client`, whose value may hold spaces that a live
session no longer shows. Variables: `{argv}`,
`{cwd}`, `{session_id}`, `{session_cwd}`, `{session_name}`
(`{claude_session_id}`, `{claude_cwd}`, `{claude_name}` still work); a literal
brace is `{{` or `}}` (`awk '{{print $1}}'`), and `termrevive doctor` points
out a template that can't be filled. A rule without `cwd` runs in the pane's
directory, or, when it matches an agent session, in the session's own
directory (its project or worktree). Commands are typed in your interactive
shell, so aliases (`claude=…`) apply. A command that is only typed fits on one
line, so that nothing runs before you press Enter: the lines of a template are
joined with `;`, a line break in an argument is written `$'\n'`.

## How it works

Each terminal's scripting interface (AppleScript, or `kitten @` for kitty) lists
windows → tabs → panes. termrevive reads the process table from the kernel
(shell and foreground job of each tty via libproc, exact argv via
`KERN_PROCARGS2`, cwd via libproc),
asks each harness whether one of a pane's processes is its CLI and which
session it works on, then pairs every pane with its shell: exactly when the
terminal reports the pane's tty (iTerm2, Terminal.app) or shell pid (kitty), by
score otherwise (Ghostty: agent session name in the title, program name in the
title, same cwd). Anything it can't place is still saved, in an extra
"orphans" window.

## Limits

- Split geometry isn't exposed: panes of a tab come back as side-by-side splits
  (Ghostty, iTerm2) or in the tab's layout (kitty), in order.
- Terminal.app's AppleScript shows each tab as a window and cannot open tabs, so
  its tabs come back as separate windows. It has no way to type a command
  without running it either: zsh finds one in its line buffer, bash in its
  history, other shells show it in a line that does nothing.
- A program's in-memory state is not saved (unless the program itself resumes,
  like the coding agents above).
- Codex, opencode and Kilo don't record which CLI process owns a session, so
  several of them in the same directory are told apart by start time.
- macOS only for now.
