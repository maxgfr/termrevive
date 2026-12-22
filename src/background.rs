//! What runs the agent in the background, and how it gets there. Two ways,
//! one agent: a LaunchAgent (`install`), started by launchd at login, for
//! which macOS shows its "background item added" notice; or the shell hook
//! (`install --shell`), started detached by the first terminal that opens,
//! for which macOS shows nothing. Either runs the same `termrevive agent`,
//! and its lock (`<state>/agent.lock`) keeps it to one at a time: installing
//! one way removes the other.

use crate::launchd::{self, AgentConfig, Launchd};
use crate::paths::tilde;
use crate::procs;
use crate::shell::{self, Dirs, Shell};
use crate::store::Store;
use anyhow::{Context, Result};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// The agent's plist.
    LaunchAgent(PathBuf),
    /// The startup files holding the hook.
    Shell(Vec<PathBuf>),
}

impl Mode {
    pub fn describe(&self) -> String {
        match self {
            Mode::LaunchAgent(p) => format!("LaunchAgent {} ({})", launchd::AGENT_LABEL, tilde(p)),
            Mode::Shell(files) => format!("shell hook in {}", list(files)),
        }
    }
}

/// `files`, as a message lists them.
pub fn list(files: &[PathBuf]) -> String {
    files
        .iter()
        .map(|p| tilde(p))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One way the agent is set up.
#[derive(Debug, Clone, PartialEq)]
pub struct Setup {
    pub mode: Mode,
    pub config: AgentConfig,
    /// The binary the shell hook runs; `None` for the LaunchAgent.
    pub exe: Option<PathBuf>,
}

/// How the agent is set up: one way, the LaunchAgent first when both are
/// (by hand, or by a version that knew one), none when it is not.
pub fn installed() -> Vec<Setup> {
    let mut setups = Vec::new();
    if let Some(config) = launchd::agent_config()
        && let Ok(plist) = launchd::plist_path(launchd::AGENT_LABEL)
    {
        setups.push(Setup {
            mode: Mode::LaunchAgent(plist),
            config,
            exe: None,
        });
    }
    if let Ok(dirs) = Dirs::from_env() {
        let hooks = shell::installed(&dirs);
        if let Some((_, _, first)) = hooks.first() {
            setups.push(Setup {
                config: first.config.clone(),
                exe: Some(first.exe.clone()),
                mode: Mode::Shell(hooks.iter().map(|(_, p, _)| p.clone()).collect()),
            });
        }
    }
    setups
}

/// Whether something restores at login: the agent, either way it starts
/// (with the shell hook, "at login" is when the first terminal opens after
/// the reboot), or a legacy restore agent.
pub fn restores_at_login() -> bool {
    installed().iter().any(|s| s.config.restore) || launchd::installed(launchd::LEGACY_LABELS[1])
}

/// Whether `argv` is a termrevive agent's command line.
fn is_agent(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|a| procs::basename(a) == "termrevive")
        && argv[1..].iter().any(|a| a == "agent")
}

/// Stops the running agent; its pid, if there was one. The pid in the lock
/// is trusted only while the lock is held (the agent is alive), and only if
/// that process is a termrevive agent: anything else is left alone.
pub fn stop(store: &Store) -> Result<Option<i32>> {
    let Some(pid) = store.running_agent().and_then(|a| a.pid) else {
        return Ok(None);
    };
    if !procs::argv(pid).is_some_and(|a| is_agent(&a)) {
        return Ok(None);
    }
    let gone = |wait: Duration| {
        let until = std::time::Instant::now() + wait;
        while std::time::Instant::now() < until {
            if store.running_agent().is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };
    // SAFETY: kill has no memory preconditions.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    if !gone(Duration::from_secs(5)) {
        // SAFETY: as above.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        if !gone(Duration::from_secs(2)) {
            anyhow::bail!("the running agent (pid {pid}) did not stop");
        }
    }
    Ok(Some(pid))
}

/// Starts `exe args` as an agent of its own and returns its pid at once. It
/// gets a session of its own (`setsid`): no controlling terminal, so closing
/// the window that started it sends it no SIGHUP, and Ctrl-C there does not
/// reach it. Its input is /dev/null, its output goes to the agent's log, and
/// it runs from `/`, holding no directory busy.
/// `hook_shell`: the shell whose hook starts it (see [`hook_shell`]).
fn spawn(store: &Store, exe: &Path, args: &[String], hook_shell: Option<i32>) -> Result<u32> {
    let log = store.log_path();
    let dir = log.parent().context("no log directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log)
        .with_context(|| format!("opening {}", log.display()))?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .current_dir("/");
    match hook_shell {
        Some(pid) => cmd.env(HOOK_SHELL, pid.to_string()),
        None => cmd.env_remove(HOOK_SHELL),
    };
    // SAFETY: setsid is async-signal-safe, as a pre_exec closure must be.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    Ok(child.id())
}

/// `agent --detach`, what the shell hook runs at every shell start: nothing
/// when an agent runs (the common case, one lock check), else the agent
/// started in the background. The child checks the lock again: two terminals
/// opening at once each start one, and one of them exits.
pub fn detach(store: &Store, args: &[String]) -> Result<()> {
    if store.running_agent().is_some() {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    // SAFETY: getppid has no preconditions.
    let shell = unsafe { libc::getppid() };
    spawn(store, &exe, args, Some(shell)).map(drop)
}

/// Tells an agent the pid of the shell whose hook started it.
const HOOK_SHELL: &str = "TERMREVIVE_HOOK_SHELL";

/// The shell whose hook started this agent, if one did.
pub fn hook_shell() -> Option<i32> {
    std::env::var(HOOK_SHELL).ok()?.parse().ok()
}

/// The stamp of the binary running this process (see `launchd::binary_stamp`).
pub fn own_stamp() -> String {
    std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .map(|e| launchd::binary_stamp(&e))
        .unwrap_or_default()
}

/// Takes the shell hook out of every startup file: those it was in, and why
/// it is still in the others (a file edited by hand, not writable…), which
/// keeps it from no other file.
fn remove_hooks() -> (Vec<PathBuf>, Vec<anyhow::Error>) {
    match Dirs::from_env() {
        Ok(dirs) => remove_hooks_in(&dirs),
        Err(_) => (Vec::new(), Vec::new()),
    }
}

fn remove_hooks_in(dirs: &Dirs) -> (Vec<PathBuf>, Vec<anyhow::Error>) {
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    for (_, path) in shell::candidates(dirs) {
        match shell::uninstall(&path, shell::own_file(dirs, &path)) {
            Ok(true) => removed.push(path),
            Ok(false) => {}
            Err(e) => failed.push(e),
        }
    }
    (removed, failed)
}

/// What [`install_shell`] did.
pub struct ShellInstalled {
    /// The startup files holding the hook.
    pub files: Vec<PathBuf>,
    /// LaunchAgent plists removed.
    pub removed: Vec<PathBuf>,
    /// The hook was already there as asked, and its agent running the
    /// current binary: nothing was touched.
    pub unchanged: bool,
    pub stopped: Option<i32>,
    pub started: Option<u32>,
}

/// Installs the shell hook for `$SHELL` (and refreshes the hook of any other
/// shell that has one, so that none starts an agent set up differently),
/// removes the LaunchAgent, then restarts the agent: no terminal has to open
/// for the new settings, or a new binary, to take over.
pub fn install_shell(config: &AgentConfig, store: &Store) -> Result<ShellInstalled> {
    let sh = Shell::from_env()?;
    let dirs = Dirs::from_env()?;
    let real = std::env::current_exe()?.canonicalize()?;
    let exe = launchd::stable_exe(&real);
    let mut targets: Vec<(Shell, PathBuf)> = shell::rc_files(sh, &dirs)
        .into_iter()
        .map(|p| (sh, p))
        .collect();
    for (other, path, _) in shell::installed(&dirs) {
        if !targets.iter().any(|(_, p)| p == &path) {
            targets.push((other, path));
        }
    }
    // Every block first: a path the shell cannot run leaves everything as it was.
    let blocks = targets
        .iter()
        .map(|(s, _)| shell::block(*s, &exe, config))
        .collect::<Result<Vec<_>>>()?;
    let mut changed = false;
    for ((_, path), block) in targets.iter().zip(&blocks) {
        changed |= shell::install(path, block)?;
    }
    // Only once the hook is in place: a startup file it cannot go into must
    // not leave the user with neither.
    let removed = Launchd::open()?.uninstall()?;
    let args = launchd::agent_args(config);
    let current = store.running_agent().is_some_and(|a| {
        a.stamp == launchd::binary_stamp(&real)
            && a.pid
                .and_then(procs::argv)
                .is_some_and(|argv| argv.get(1..) == Some(&args[..]))
    });
    let files = targets.into_iter().map(|(_, p)| p).collect();
    if !changed && removed.is_empty() && current {
        return Ok(ShellInstalled {
            files,
            removed,
            unchanged: true,
            stopped: None,
            started: None,
        });
    }
    let stopped = stop(store)?;
    let started = Some(spawn(store, &exe, &args, None)?);
    Ok(ShellInstalled {
        files,
        removed,
        unchanged: false,
        stopped,
        started,
    })
}

/// What [`install_launch_agent`] did.
pub struct LaunchAgentInstalled {
    pub installed: launchd::Installed,
    /// Startup files the shell hook was taken out of.
    pub hooks: Vec<PathBuf>,
    /// The agent the shell hook had started, stopped.
    pub stopped: Option<i32>,
}

/// Installs the LaunchAgent, in place of the shell hook if that was set up.
pub fn install_launch_agent(config: &AgentConfig, store: &Store) -> Result<LaunchAgentInstalled> {
    let dirs = Dirs::from_env().ok();
    install_launch_agent_in(&Launchd::open()?, dirs.as_ref(), config, store)
}

/// The hook and its agent go only once launchd has taken the new one: when it
/// refuses, what worked before still does.
fn install_launch_agent_in(
    launchd: &Launchd,
    dirs: Option<&Dirs>,
    config: &AgentConfig,
    store: &Store,
) -> Result<LaunchAgentInstalled> {
    let installed = launchd.install(config)?;
    let (hooks, failed) = dirs.map(remove_hooks_in).unwrap_or_default();
    let stopped = if hooks.is_empty() { None } else { stop(store)? };
    if stopped.is_some() {
        // launchd's agent found the lock taken by the one just stopped, and
        // exited: it is started again.
        let until = std::time::Instant::now() + Duration::from_secs(15);
        while store.running_agent().is_none() && std::time::Instant::now() < until {
            launchd.kickstart();
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    if let Some(e) = failed.into_iter().next() {
        return Err(e.context("the LaunchAgent is installed, but so is the shell hook still"));
    }
    Ok(LaunchAgentInstalled {
        installed,
        hooks,
        stopped,
    })
}

/// What [`uninstall`] removed.
pub struct Removed {
    pub plists: Vec<PathBuf>,
    pub hooks: Vec<PathBuf>,
    pub stopped: Option<i32>,
    /// Startup files the hook could not be taken out of, as errors.
    pub failed: Vec<anyhow::Error>,
}

/// Removes both ways, and stops an agent still running, also when a startup
/// file keeps its hook.
pub fn uninstall(store: &Store) -> Result<Removed> {
    let plists = Launchd::open()?.uninstall()?;
    let (hooks, failed) = remove_hooks();
    let stopped = stop(store)?;
    Ok(Removed {
        plists,
        hooks,
        stopped,
        failed,
    })
}

/// Whether the agent's binary is still where the hook runs it from; a hook
/// whose binary is gone does nothing, silently.
pub fn hook_binary_ok(exe: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(exe).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[test]
    fn only_a_termrevive_agent_is_taken_for_one() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_agent(&argv(&[
            "/opt/homebrew/bin/termrevive",
            "agent",
            "--restore"
        ])));
        assert!(is_agent(&argv(&[
            "termrevive",
            "--backend",
            "kitty",
            "agent"
        ])));
        assert!(!is_agent(&argv(&[
            "/opt/homebrew/bin/termrevive",
            "status"
        ])));
        assert!(!is_agent(&argv(&["/usr/bin/vim", "agent"])));
        assert!(!is_agent(&[]));
    }

    /// A lock held by a process that is not an agent (a recycled pid, or as
    /// here the test itself): `stop` leaves it alone.
    #[test]
    fn stop_never_signals_a_process_that_is_not_an_agent() {
        let store = store::scratch("stop-foreign");
        let _lock = store.agent_lock("termrevive 0").unwrap().unwrap();
        assert_eq!(stop(&store).unwrap(), None);
        assert!(store.running_agent().is_some(), "still held: still alive");
        drop(_lock);
        assert_eq!(stop(&store).unwrap(), None, "no agent at all");
    }

    /// A startup file whose block was damaged by hand keeps it; the others
    /// lose theirs.
    #[test]
    fn one_damaged_startup_file_does_not_keep_the_other_hooks() {
        let home = std::env::temp_dir().join(format!("termrevive-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let dirs = Dirs {
            home: home.clone(),
            zdotdir: None,
            config: home.join(".config"),
        };
        let damaged = format!("a=1\n{}\nb=2\n", shell::BEGIN);
        std::fs::write(home.join(".zshrc"), &damaged).unwrap();
        let bashrc = home.join(".bashrc");
        std::fs::write(&bashrc, "c=3\n").unwrap();
        let config = AgentConfig {
            restore: true,
            save_every: Some(600),
            on_pressure: true,
            backend: Some("kitty".into()),
        };
        let block = shell::block(Shell::Bash, Path::new("/bin/termrevive"), &config).unwrap();
        shell::install(&bashrc, &block).unwrap();
        assert_eq!(
            shell::installed(&dirs)[0].2.config,
            config,
            "the terminal it is for is read back"
        );

        let (removed, failed) = remove_hooks_in(&dirs);
        assert_eq!(removed, std::slice::from_ref(&bashrc));
        assert_eq!(std::fs::read_to_string(&bashrc).unwrap(), "c=3\n");
        assert_eq!(failed.len(), 1);
        assert!(format!("{:#}", failed[0]).contains(".zshrc"), "{failed:?}");
        assert_eq!(
            std::fs::read_to_string(home.join(".zshrc")).unwrap(),
            damaged
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_refused_launch_agent_leaves_the_shell_hook_and_its_agent() {
        let store = store::scratch("refused-agent");
        let home = std::env::temp_dir().join(format!("termrevive-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let dirs = Dirs {
            home: home.clone(),
            zdotdir: None,
            config: home.join(".config"),
        };
        let config = AgentConfig {
            restore: false,
            save_every: Some(600),
            on_pressure: true,
            backend: None,
        };
        let zshrc = home.join(".zshrc");
        let block = shell::block(Shell::Zsh, Path::new("/bin/termrevive"), &config).unwrap();
        shell::install(&zshrc, &block).unwrap();

        let refusing = launchd::tests::stub(&home, "ProgramArguments");
        let result = install_launch_agent_in(&refusing, Some(&dirs), &config, &store);
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), block);

        // Accepted, it replaces the hook.
        let launchd = launchd::tests::stub(&home, "nothing");
        let done = install_launch_agent_in(&launchd, Some(&dirs), &config, &store).unwrap();
        assert_eq!(done.hooks, std::slice::from_ref(&zshrc));
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), "");
        assert!(done.installed.path.exists());

        // A hook that cannot be taken out is told, the new agent in place.
        let damaged = format!("{}\n", shell::BEGIN);
        std::fs::write(&zshrc, damaged).unwrap();
        let result = install_launch_agent_in(&launchd, Some(&dirs), &config, &store);
        let e = format!("{:#}", result.err().unwrap());
        assert!(e.contains("is installed") && e.contains(".zshrc"), "{e}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn modes_are_described() {
        assert_eq!(
            Mode::Shell(vec!["/etc/a".into(), "/etc/b".into()]).describe(),
            "shell hook in /etc/a, /etc/b"
        );
        assert!(
            Mode::LaunchAgent("/x/com.termrevive.agent.plist".into())
                .describe()
                .starts_with("LaunchAgent com.termrevive.agent (")
        );
    }
}
