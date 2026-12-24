mod backend;
mod background;
mod capture;
mod exec;
mod harness;
mod launchd;
mod matcher;
mod model;
mod paths;
mod pressure;
mod procs;
mod rules;
mod shell;
mod store;

use anyhow::{Context, Result, bail};
use backend::{Backend, Caps, TabPlan, WindowPlan};
use clap::{Parser, Subcommand};
use model::{Boot, Snapshot, Window};
use rules::Config;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use store::Store;

/// Save and restore terminal sessions: windows, tabs, splits, working
/// directories and the programs running in them, for Ghostty, iTerm2, kitty
/// and Terminal.app. Agent CLIs resume their own session: Claude Code, Codex,
/// Mistral Vibe, opencode and Kilo.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Terminal to act on: `auto` (every supported one), or ghostty, iterm2,
    /// kitty, terminal.
    #[arg(long, global = true, default_value = "auto")]
    backend: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Snapshot the windows, tabs and panes of the running terminals.
    Save {
        /// Unattended mode (the agent): skip quietly when there is nothing
        /// sensible to save, or when nothing changed.
        #[arg(long)]
        auto: bool,
    },
    /// Recreate the windows of a snapshot and relaunch their programs. By
    /// default, the latest snapshot; after a reboot that was not restored
    /// yet, the last one taken before it.
    Restore {
        /// Snapshot to use instead: its ID in `termrevive list`, `latest`,
        /// `previous` (the last one before this boot), or a file.
        snapshot: Option<PathBuf>,
        /// The same, as an option.
        #[arg(
            long = "snapshot",
            value_name = "SNAPSHOT",
            conflicts_with = "snapshot",
            hide = true
        )]
        snapshot_option: Option<PathBuf>,
        /// Print what would run instead of running it.
        #[arg(long)]
        dry_run: bool,
        /// Restore even if a terminal already has several panes open.
        #[arg(long)]
        force: bool,
        /// Unattended mode (the agent, at login): only once per boot, and
        /// only from a snapshot taken during a previous boot.
        #[arg(long)]
        auto: bool,
    },
    /// Show what a snapshot contains and what restoring it would run.
    Show {
        /// Snapshot to show instead: its ID in `termrevive list`, `latest`,
        /// `previous` (the last one before this boot), or a file.
        snapshot: Option<PathBuf>,
        /// The same, as an option.
        #[arg(
            long = "snapshot",
            value_name = "SNAPSHOT",
            conflicts_with = "snapshot",
            hide = true
        )]
        snapshot_option: Option<PathBuf>,
    },
    /// List saved snapshots, newest first, each with the ID that `restore`
    /// and `show` take.
    List {
        /// Print the file of each snapshot too.
        #[arg(long)]
        paths: bool,
    },
    /// Install the agent: one process that restores, then saves every
    /// `--interval` seconds and whenever the Mac starts struggling (all of it
    /// when no flag is given). By default a LaunchAgent, started at login;
    /// with `--shell`, a hook in the shell's startup file that starts it when
    /// the first terminal opens, with no macOS notification. Installing one
    /// way removes the other. With auto-restore, also sets the terminal
    /// settings a restore needs (see `doctor --fix`). Running it again
    /// unchanged does nothing.
    Install {
        #[arg(long)]
        auto_save: bool,
        #[arg(long)]
        auto_restore: bool,
        /// Seconds between two automatic saves (at least 30).
        #[arg(long, default_value_t = 600)]
        interval: u64,
        /// Save on the interval only, not also when memory pressure rises or
        /// the load reaches twice the core count.
        #[arg(long)]
        no_pressure: bool,
        /// Start the agent from the shell (`$SHELL`: zsh, bash, fish, sh,
        /// dash, ksh, tcsh or csh) instead of a LaunchAgent: no "background
        /// item" notice from macOS.
        #[arg(long)]
        shell: bool,
    },
    /// Remove the agent, LaunchAgent and shell hook alike, and stop it.
    Uninstall,
    /// Show how the agent is installed, whether it runs, and the last save.
    Status,
    /// What the LaunchAgent and the shell hook run: restore once (with
    /// --restore), then save every --save-every seconds until stopped, and
    /// also when the Mac starts struggling with --on-pressure. One at a time:
    /// another one exits at once.
    Agent {
        /// Start it in the background and return, unless one runs already
        /// (what the shell hook runs).
        #[arg(long)]
        detach: bool,
        #[arg(long)]
        restore: bool,
        #[arg(long)]
        save_every: Option<u64>,
        #[arg(long)]
        on_pressure: bool,
    },
    /// Print the config file path; --init writes a commented default one.
    Config {
        #[arg(long)]
        init: bool,
    },
    /// Check the terminals (permissions, settings), the agents and the config.
    Doctor {
        /// Set the terminal settings restores need (Ghostty window-save-state,
        /// kitty remote control, iTerm2/Terminal.app window restoration).
        #[arg(long)]
        fix: bool,
    },
    /// Print an agent skill (also installable with `npx skills add maxgfr/termrevive`):
    /// using termrevive, or with `background`, managing its agent.
    Skill {
        #[arg(value_parser = ["termrevive", "background"])]
        name: Option<String>,
    },
}

const SKILL: &str = include_str!("../skills/termrevive/SKILL.md");
const BACKGROUND_SKILL: &str = include_str!("../skills/termrevive-background/SKILL.md");

macro_rules! log {
    ($($arg:tt)*) => {
        println!("[{}] {}", chrono::Local::now().format("%F %T"), format!($($arg)*))
    };
}

fn main() {
    let cli = Cli::parse();
    // Exit quietly when the reader goes away (`termrevive show | head`). Not
    // the agent: a child that exits before reading its input would end it
    // without a word.
    if !matches!(cli.cmd, Cmd::Agent { .. }) {
        // SAFETY: restoring the default SIGPIPE disposition has no preconditions.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    if let Err(e) = run(cli) {
        eprintln!("termrevive: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    let backends = backend::select(&cli.backend)?;
    let store = Store::open();
    match cli.cmd {
        Cmd::Save { auto } => save(&backends, auto, &store, &mut Notes::new(auto), None),
        Cmd::Restore {
            snapshot,
            snapshot_option,
            dry_run,
            force,
            auto,
        } => restore(
            &RestoreArgs {
                selection: &cli.backend,
                snapshot: snapshot.or(snapshot_option),
                dry_run,
                force,
                auto,
            },
            &store,
        ),
        Cmd::Show {
            snapshot,
            snapshot_option,
        } => show(
            &of_backend(
                pick(&store, snapshot.or(snapshot_option).as_deref())?,
                &cli.backend,
            )?,
            &Config::load()?,
        ),
        Cmd::List { paths } => {
            print!("{}", list(&store, paths)?);
            Ok(())
        }
        Cmd::Install {
            auto_save,
            auto_restore,
            interval,
            no_pressure,
            shell,
        } => {
            let both = !auto_save && !auto_restore;
            let save_every = (auto_save || both).then_some(interval.max(30));
            let config = launchd::AgentConfig {
                restore: auto_restore || both,
                save_every,
                on_pressure: save_every.is_some() && !no_pressure,
                backend: only(&cli.backend),
            };
            if shell {
                // Before touching anything: an unsupported shell is refused.
                shell::Shell::from_env()?;
            }
            if config.restore {
                fix_settings(&backends)?;
            }
            if shell {
                install_shell(&config, &store)
            } else {
                install_launch_agent(&config, &store)
            }
        }
        Cmd::Uninstall => {
            let removed = background::uninstall(&store)?;
            for p in &removed.plists {
                println!("removed {}", p.display());
            }
            if !removed.hooks.is_empty() {
                println!(
                    "removed the shell hook from {}",
                    background::list(&removed.hooks)
                );
            }
            if let Some(pid) = removed.stopped {
                println!("stopped the agent (pid {pid})");
            }
            if removed.plists.is_empty()
                && removed.hooks.is_empty()
                && removed.stopped.is_none()
                && removed.failed.is_empty()
            {
                println!("nothing installed");
                return Ok(());
            }
            for s in kept_settings(&backends) {
                println!("left as it is: {s}");
            }
            if !removed.failed.is_empty() {
                let why: Vec<String> = removed.failed.iter().map(|e| format!("{e:#}")).collect();
                bail!("the shell hook is still installed: {}", why.join("; "));
            }
            Ok(())
        }
        Cmd::Status => status(&store),
        Cmd::Agent {
            detach,
            restore,
            save_every,
            on_pressure,
        } => {
            if detach {
                let args = launchd::agent_args(&launchd::AgentConfig {
                    restore,
                    save_every,
                    on_pressure,
                    backend: only(&cli.backend),
                });
                return background::detach(&store, &args);
            }
            agent(
                &cli.backend,
                &backends,
                (restore, save_every, on_pressure),
                &store,
            )
        }
        Cmd::Config { init } => config(init),
        Cmd::Doctor { fix } => {
            if fix {
                fix_settings(&backends)?;
            }
            doctor(&backends, &store)
        }
        Cmd::Skill { name } => {
            match name.as_deref() {
                Some("background") => print!("{BACKGROUND_SKILL}"),
                _ => print!("{SKILL}"),
            }
            Ok(())
        }
    }
}

/// The one terminal `--backend` names, if it names one.
fn only(selection: &str) -> Option<String> {
    (selection != "auto").then(|| selection.to_string())
}

fn install_shell(config: &launchd::AgentConfig, store: &Store) -> Result<()> {
    let done = background::install_shell(config, store)?;
    for p in &done.removed {
        println!("removed the LaunchAgent {}", p.display());
    }
    if let Some(pid) = done.stopped {
        println!("stopped the running agent (pid {pid})");
    }
    let what = if done.unchanged {
        "already installed"
    } else {
        "installed"
    };
    println!(
        "{what} the shell hook in {} ({})",
        background::list(&done.files),
        describe(config)
    );
    if let Some(pid) = done.started {
        println!("started the agent (pid {pid}); new terminals find it running");
    }
    println!("log: {}", store.log_path().display());
    Ok(())
}

fn install_launch_agent(config: &launchd::AgentConfig, store: &Store) -> Result<()> {
    let done = background::install_launch_agent(config, store)?;
    if !done.hooks.is_empty() {
        println!(
            "removed the shell hook from {}",
            background::list(&done.hooks)
        );
    }
    if let Some(pid) = done.stopped {
        println!("stopped the agent the shell hook started (pid {pid})");
    }
    for p in &done.installed.removed {
        println!("removed the previous agent {}", p.display());
    }
    let what = if done.installed.unchanged {
        "already installed"
    } else {
        "installed"
    };
    println!(
        "{what} {} ({})",
        done.installed.path.display(),
        describe(config)
    );
    println!("log: {}", store.log_path().display());
    Ok(())
}

/// The mode line `status` and `doctor` print, and warnings about the setup.
fn setup_lines(setups: &[background::Setup]) -> (Option<String>, Vec<String>) {
    let line = setups
        .first()
        .map(|s| format!("{}: {}", s.mode.describe(), describe(&s.config)));
    let mut warnings = Vec::new();
    if let Some(other) = setups.get(1) {
        warnings.push(format!(
            "also installed: {} ({}); run `termrevive install` (or `install --shell`) again to \
             keep one",
            other.mode.describe(),
            describe(&other.config)
        ));
    }
    if let Some(exe) = setups.iter().find_map(|s| s.exe.as_ref())
        && !background::hook_binary_ok(exe)
    {
        warnings.push(format!(
            "the shell hook runs {}, which is gone, so it starts nothing; run `termrevive \
             install --shell` again",
            exe.display()
        ));
    }
    (line, warnings)
}

fn status(store: &Store) -> Result<()> {
    let setups = background::installed();
    let (line, warnings) = setup_lines(&setups);
    match line {
        Some(l) => println!("installed: {l}"),
        None => println!(
            "installed: nothing (`termrevive install` for a LaunchAgent, `termrevive install \
             --shell` for the shell hook)"
        ),
    }
    for w in warnings {
        println!("warning: {w}");
    }
    match store.running_agent() {
        Some(a) => println!(
            "agent: running (pid {})",
            a.pid.map_or("?".into(), |p| p.to_string())
        ),
        None => match setups.first().map(|s| &s.mode) {
            Some(background::Mode::Shell(_)) => {
                println!("agent: not running (the next terminal that opens starts it)")
            }
            _ => println!("agent: not running"),
        },
    }
    match store.latest() {
        Ok(Some(s)) => println!(
            "last save: {} ({})",
            s.taken_at.format("%F %T"),
            summary(&s)
        ),
        Ok(None) => println!("last save: none yet"),
        Err(e) => println!("last save: {e:#}"),
    }
    println!("log: {}", store.log_path().display());
    Ok(())
}

fn describe(c: &launchd::AgentConfig) -> String {
    let mut parts = Vec::new();
    if c.restore {
        parts.push("restore at login".to_string());
    }
    match (c.save_every, c.on_pressure) {
        (Some(n), true) => parts.push(format!("save every {n}s and when the Mac struggles")),
        (Some(n), false) => parts.push(format!("save every {n}s")),
        (None, _) => {}
    }
    if parts.is_empty() {
        return "does nothing".into();
    }
    if let Some(b) = &c.backend {
        parts.push(format!("{} only", display(b)));
    }
    parts.join(", ")
}

/// Skips and warnings. On the command line they go to stderr. The agent logs
/// each one when it appears, not again while it repeats from one save to the
/// next: an unreadable terminal would otherwise log the same lines every tick.
struct Notes {
    auto: bool,
    previous: HashSet<String>,
    current: HashSet<String>,
}

impl Notes {
    fn new(auto: bool) -> Notes {
        Notes {
            auto,
            previous: HashSet::new(),
            current: HashSet::new(),
        }
    }

    /// Whether `msg` is new since the previous tick; records it for the next.
    fn fresh(&mut self, msg: &str) -> bool {
        self.current.insert(msg.to_string());
        !self.previous.contains(msg)
    }

    fn note(&mut self, msg: String) {
        if !self.auto {
            eprintln!("{msg}");
        } else if self.fresh(&msg) {
            log!("{msg}");
        }
    }

    /// Ends a tick: what was noted becomes what repeats.
    fn tick(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }
}

/// How often the agent looks at the clock and at the pressure.
const POLL: Duration = Duration::from_secs(30);
/// The least time between a save and one the pressure brings on: a Mac whose
/// pressure flaps between levels must not save on every reading.
const PRESSURE_GAP: Duration = Duration::from_secs(90);
/// While memory pressure stays critical, saves come at least this often: a
/// long episode may still end in a forced reboot.
const CRITICAL_EVERY: Duration = Duration::from_secs(300);

/// Why the agent saves now.
#[derive(Debug, PartialEq)]
enum Due {
    /// The interval passed, or nothing was saved yet.
    Periodic,
    /// The Mac is struggling; the reason goes into the log.
    Pressure(String),
}

/// Whether the agent saves at `now`, given its last save attempt, the
/// interval, why the Mac started struggling since (if it did) and whether
/// memory pressure is critical. Times are on the wall clock: a Mac that slept
/// through a save saves on waking, which `thread::sleep`'s clock, stopped
/// during sleep, would put off. A clock set back before the last save cannot
/// tell how long it has been: due.
fn due(
    now: SystemTime,
    last_save: Option<SystemTime>,
    every: Duration,
    struggling: Option<&str>,
    critical: bool,
) -> Option<Due> {
    let Some(Ok(since)) = last_save.map(|l| now.duration_since(l)) else {
        return Some(Due::Periodic);
    };
    if let Some(why) = struggling
        && since >= PRESSURE_GAP
    {
        return Some(Due::Pressure(why.into()));
    }
    if critical && since >= CRITICAL_EVERY {
        return Some(Due::Pressure("memory pressure: critical".into()));
    }
    (since >= every).then_some(Due::Periodic)
}

/// The LaunchAgent's process: restore once, then save in a loop. Errors are
/// logged and the loop goes on. It never shows anything: what happens goes to
/// its log.
fn agent(
    selection: &str,
    backends: &[Box<dyn Backend>],
    (restore_first, save_every, on_pressure): (bool, Option<u64>, bool),
    store: &Store,
) -> Result<()> {
    // Another agent runs: the shell hook tries at every new terminal, and
    // launchd's and the hook's could meet. Quietly, not even in the log.
    let Some(_lock) = store.agent_lock(&background::own_stamp())? else {
        return Ok(());
    };
    // Started from a terminal, it has a session of its own already (see
    // `background::spawn`); a hangup must not end it either way.
    // SAFETY: ignoring a signal has no preconditions.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    store.rotate_log();
    log!("agent started (version {})", env!("CARGO_PKG_VERSION"));
    if restore_first {
        let args = RestoreArgs {
            selection,
            snapshot: None,
            dry_run: false,
            force: false,
            auto: true,
        };
        if let Err(e) = restore(&args, store) {
            log!("restore failed: {e:#}");
            // Also when it failed before touching a terminal (a config that
            // does not parse, an unreadable snapshot): auto-save must not wait
            // for it all boot, and a retry by hand finds the snapshot.
            if let Err(e) = store.mark_login_restore_tried(&procs::boot()) {
                log!("could not record the failed restore: {e:#}");
            }
        }
    }
    let Some(every) = save_every else {
        return Ok(());
    };
    let every = Duration::from_secs(every.max(30));
    let mut notes = Notes::new(true);
    let mut last_save = None;
    let mut prev: Option<pressure::Load> = None;
    // Kept until the save it calls for.
    let mut struggling: Option<String> = None;
    loop {
        let load = if on_pressure {
            pressure::sample()
        } else {
            None
        };
        if let Some(l) = &load
            && let Some(why) = pressure::struggling(prev.as_ref(), l)
        {
            struggling = Some(why);
        }
        let critical = load
            .as_ref()
            .is_some_and(|l| l.pressure == pressure::Level::Critical);
        prev = load;
        let now = SystemTime::now();
        if let Some(d) = due(now, last_save, every, struggling.as_deref(), critical) {
            let why = match &d {
                Due::Pressure(why) => Some(why.as_str()),
                Due::Periodic => None,
            };
            if let Err(e) = save(backends, true, store, &mut notes, why) {
                notes.note(format!("save failed: {e:#}"));
            }
            notes.tick();
            store.rotate_log();
            last_save = Some(now);
            struggling = None;
        }
        std::thread::sleep(POLL);
    }
}

fn summary(s: &Snapshot) -> String {
    let terminals: Vec<String> = s.backends().iter().map(|b| display(b)).collect();
    let counts = s.agent_counts();
    let agents: Vec<String> = counts
        .iter()
        .map(|(h, n)| format!("{n} {}", harness::display(h)))
        .collect();
    format!(
        "{} window(s), {} tab(s), {} pane(s), {} agent session(s){}{}",
        s.windows.len(),
        s.tab_count(),
        s.pane_count(),
        counts.iter().map(|(_, n)| n).sum::<usize>(),
        if agents.is_empty() {
            String::new()
        } else {
            format!(" ({})", agents.join(", "))
        },
        if terminals.is_empty() {
            String::new()
        } else {
            format!(" [{}]", terminals.join(", "))
        }
    )
}

/// A backend's display name, or the raw name if it is unknown.
fn display(name: &str) -> String {
    backend::by_name(name)
        .map(|b| b.display_name().to_string())
        .unwrap_or_else(|_| name.to_string())
}

/// Equal up to the status glyphs programs put in titles (Claude Code's spinner
/// changes them every few seconds), so auto-save does not rewrite on every tick.
fn same_layout(a: &[Window], b: &[Window]) -> bool {
    let norm = |ws: &[Window]| {
        let mut ws = ws.to_vec();
        for t in ws.iter_mut().flat_map(|w| &mut w.tabs) {
            t.title = matcher::strip_title(&t.title).to_string();
            for p in &mut t.panes {
                p.title = matcher::strip_title(&p.title).to_string();
            }
        }
        ws
    };
    norm(a) == norm(b)
}

/// A terminal that runs but could not be read (`unreadable`, by name) keeps
/// its windows from the previous snapshot rather than vanishing from this one.
fn carry_over(snap: &mut Snapshot, latest: Option<&Snapshot>, unreadable: &[(String, String)]) {
    if let Some(l) = latest {
        for (name, _) in unreadable {
            snap.windows
                .extend(l.windows.iter().filter(|w| &w.backend == name).cloned());
        }
    }
}

/// What auto-save does with a capture.
#[derive(Debug, PartialEq)]
enum AutoSave {
    Write,
    /// Same layout as the latest snapshot.
    Unchanged,
    /// After a reboot, before that boot's restore: the terminals may only
    /// show their own fresh windows, which must not replace the snapshot
    /// still to be restored.
    WaitForRestore,
}

/// `restored`: the boot restored last; `tried`: the boot whose restore at
/// login failed, which has nothing left to wait for.
fn auto_save(
    latest: Option<&Snapshot>,
    snap: &Snapshot,
    (restored, tried): (Option<&Boot>, Option<&Boot>),
    restores_at_login: impl FnOnce() -> bool,
) -> AutoSave {
    let Some(latest) = latest else {
        return AutoSave::Write;
    };
    let boot = snap.boot();
    if latest.boot().same(&boot) {
        return if same_layout(&latest.windows, &snap.windows) {
            AutoSave::Unchanged
        } else {
            AutoSave::Write
        };
    }
    // Reading the agent's plist costs a process: only after a reboot.
    let this_boot = |b: Option<&Boot>| b.is_some_and(|b| b.same(&boot));
    if !this_boot(restored) && !this_boot(tried) && restores_at_login() {
        AutoSave::WaitForRestore
    } else {
        AutoSave::Write
    }
}

/// Takes a snapshot and writes it. `why`: what made the agent save now, for
/// the log line, when it was not the interval.
fn save(
    backends: &[Box<dyn Backend>],
    auto: bool,
    store: &Store,
    notes: &mut Notes,
    why: Option<&str>,
) -> Result<()> {
    if auto && store.restoring() {
        notes.note("skip: a restore is running".into());
        return Ok(());
    }
    let cap = capture::capture(backends, &procs::boot())?;
    // One that started while the windows were read: half of them may be open.
    if auto && store.restoring() {
        notes.note("skip: a restore is running".into());
        return Ok(());
    }
    for (_, e) in &cap.errors {
        notes.note(format!("warning: {e}"));
    }
    let Some(mut snap) = cap.snapshot else {
        if auto {
            notes.note("skip: no supported terminal is running".into());
            return Ok(());
        }
        bail!("no supported terminal is running ({})", backend::names());
    };
    // Nothing was read: the windows of the previous snapshot, dated of now,
    // would pass for what is open.
    if snap.windows.is_empty() && !cap.errors.is_empty() {
        if auto {
            notes.note("skip: no running terminal could be read".into());
            return Ok(());
        }
        bail!("nothing saved: no running terminal could be read");
    }
    let latest = store.latest_readable();
    // latest.json missing or damaged: rewritten even when nothing changed.
    let repair = latest.as_ref().is_some_and(|l| l.fallback);
    let latest = latest.map(|l| l.snap);
    let read = snap.windows.len();
    carry_over(&mut snap, latest.as_ref(), &cap.errors);
    let kept = snap.windows.len() - read;
    if snap.pane_count() == 0 {
        if auto {
            notes.note("skip: no open terminal".into());
            return Ok(());
        }
        bail!("no open terminal to save");
    }
    if auto {
        let (restored, tried) = (store.restored_boot(), store.login_restore_tried());
        match auto_save(
            latest.as_ref(),
            &snap,
            (restored.as_ref(), tried.as_ref()),
            background::restores_at_login,
        ) {
            AutoSave::Unchanged if !repair => return Ok(()),
            AutoSave::Write | AutoSave::Unchanged => {}
            AutoSave::WaitForRestore => {
                notes.note("skip: waiting for the auto-restore of this boot".into());
                return Ok(());
            }
        }
    }
    let path = store.write(&snap)?;
    if auto {
        let why = why.map(|w| format!(" ({w})")).unwrap_or_default();
        log!("saved {} → {}{why}", summary(&snap), path.display());
    } else {
        // What is open is what the user wants back: after a reboot, no
        // longer the snapshot from before it.
        store.mark_saved_by_hand(&snap.boot())?;
        println!("saved {} → {}", summary(&snap), path.display());
        if let Some(l) = latest.filter(|_| kept > 0) {
            println!(
                "{kept} of these window(s) could not be read now: they come from the snapshot of {}",
                l.taken_at.format("%F %T")
            );
        }
    }
    Ok(())
}

/// Which snapshot `restore` and `show` use when none is named.
#[derive(Debug, PartialEq)]
enum Pick {
    Latest,
    /// The latest, though one from before the reboot is still kept, unused
    /// as the default since it is more than a day old.
    LatestPreviousKept,
    /// The latest snapshot is from this boot, which nothing restored yet:
    /// saves of the fresh windows replaced the one from before the reboot.
    PreviousBoot,
}

/// How long after a reboot the snapshot from before it stays the default.
const PREVIOUS_BOOT_DEFAULT: Duration = Duration::from_secs(24 * 3600);

/// What decides between the latest snapshot and the previous boot's.
struct Since<'a> {
    boot: &'a Boot,
    /// The boot restored last.
    restored: Option<&'a Boot>,
    /// The boot during which the user last saved by hand.
    saved_by_hand: Option<&'a Boot>,
    /// How long ago the previous boot's snapshot was kept.
    kept_for: Option<Duration>,
}

/// The previous boot's snapshot is the default only right after a reboot:
/// until this boot is restored, or the user saves what is open by hand, and
/// for a day at most.
fn default_snapshot(latest: &Snapshot, previous: Option<&Snapshot>, s: &Since) -> Pick {
    let this_boot = |b: Option<&Boot>| b.is_some_and(|b| b.same(s.boot));
    let unsettled =
        latest.boot().same(s.boot) && !this_boot(s.restored) && !this_boot(s.saved_by_hand);
    let kept = previous.is_some_and(|p| !p.boot().same(s.boot));
    match (
        unsettled && kept,
        s.kept_for.is_some_and(|d| d < PREVIOUS_BOOT_DEFAULT),
    ) {
        (true, true) => Pick::PreviousBoot,
        (true, false) => Pick::LatestPreviousKept,
        (false, _) => Pick::Latest,
    }
}

/// The latest snapshot. When `latest.json` is missing or does not parse (a
/// crash, a hand edit), the newest one of `snapshots/` that does stands in,
/// and `say` tells.
fn latest_or_newest(store: &Store, say: impl FnOnce(String)) -> Result<Snapshot> {
    match store.latest_readable() {
        Some(l) => {
            if l.fallback {
                say(format!(
                    "note: {} is missing or cannot be read; using the newest snapshot that can, \
                     from {}",
                    store.latest_path().display(),
                    l.snap.taken_at.format("%F %T")
                ));
            }
            Ok(l.snap)
        }
        None => store
            .latest()?
            .context("no snapshot yet: run `termrevive save` first"),
    }
}

/// The snapshot called `name` (see [`Store::find`]), or the default one (see
/// [`Pick`]).
fn pick(store: &Store, name: Option<&Path>) -> Result<Snapshot> {
    match name {
        // Not its file, which may be damaged.
        Some(n) if n == Path::new("latest") => {
            return latest_or_newest(store, |m| eprintln!("{m}"));
        }
        Some(n) => return store::read(&store.find(n)?),
        None => {}
    }
    let latest = latest_or_newest(store, |m| eprintln!("{m}"))?;
    let previous = store.previous_boot().ok().flatten();
    let boot = procs::boot();
    let (restored, by_hand) = (store.restored_boot(), store.saved_by_hand());
    let since = Since {
        boot: &boot,
        restored: restored.as_ref(),
        saved_by_hand: by_hand.as_ref(),
        kept_for: store.previous_boot_age(),
    };
    match default_snapshot(&latest, previous.as_ref(), &since) {
        Pick::Latest => Ok(latest),
        Pick::LatestPreviousKept => {
            eprintln!(
                "note: the last snapshot from before this boot is still kept: \
                 `termrevive restore previous`"
            );
            Ok(latest)
        }
        Pick::PreviousBoot => {
            let previous = previous.expect("checked by default_snapshot");
            eprintln!(
                "note: this boot was not restored yet, so this is the last snapshot from before \
                 it ({}); `termrevive restore latest` uses the latest",
                previous.taken_at.format("%F %T")
            );
            Ok(previous)
        }
    }
}

/// Restore plans for `windows`. A terminal without splits gets each extra pane
/// as a tab of its own, so nothing is dropped.
fn plan(windows: &[&Window], cfg: &Config, caps: Caps) -> Vec<WindowPlan> {
    windows
        .iter()
        .map(|w| WindowPlan {
            tabs: w
                .tabs
                .iter()
                .filter(|t| !t.panes.is_empty())
                .flat_map(|t| {
                    let panes: Vec<_> = t.panes.iter().map(|p| cfg.launch(p)).collect();
                    if caps.splits {
                        vec![TabPlan {
                            selected: t.selected,
                            panes,
                        }]
                    } else {
                        panes
                            .into_iter()
                            .enumerate()
                            .map(|(i, p)| TabPlan {
                                selected: t.selected && i == 0,
                                panes: vec![p],
                            })
                            .collect()
                    }
                })
                .collect(),
        })
        .collect()
}

/// Whether restoring the terminals `names` brings back all of `snap`.
fn covers(snap: &Snapshot, names: &[String]) -> bool {
    snap.backends().iter().all(|b| names.contains(b))
}

/// Why the restore at login has nothing to do, if it has not.
fn auto_restore_skip(
    snap: &Snapshot,
    boot: &Boot,
    (restored, tried): (Option<&Boot>, Option<&Boot>),
) -> Option<&'static str> {
    if snap.boot().same(boot) {
        Some("latest snapshot is from this boot")
    } else if restored.is_some_and(|r| r.same(boot)) {
        Some("already restored for this boot")
    } else if tried.is_some_and(|r| r.same(boot)) {
        Some("the restore of this boot failed or was cut short; `termrevive restore` retries it")
    } else {
        None
    }
}

/// Panes currently open in `b`.
fn open_panes(b: &dyn Backend, procs: &[procs::Proc]) -> Result<usize> {
    Ok(b.read_layout(procs)?
        .windows
        .iter()
        .flat_map(|w| &w.tabs)
        .map(|t| t.terminals.len())
        .sum())
}

struct RestoreArgs<'a> {
    selection: &'a str,
    snapshot: Option<PathBuf>,
    dry_run: bool,
    force: bool,
    auto: bool,
}

fn restore(args: &RestoreArgs, store: &Store) -> Result<()> {
    let cfg = Config::load()?;
    let boot = procs::boot();
    let snap = if args.auto {
        // At login: the latest snapshot or nothing.
        let snap = latest_or_newest(store, |m| log!("{m}"))?;
        let (restored, tried) = (store.restored_boot(), store.login_restore_tried());
        if let Some(why) = auto_restore_skip(&snap, &boot, (restored.as_ref(), tried.as_ref())) {
            log!("skip: {why}");
            return Ok(());
        }
        snap
    } else {
        pick(store, args.snapshot.as_deref())?
    };
    let selection = args.selection;
    let names: Vec<String> = snap
        .backends()
        .into_iter()
        .filter(|n| selection == "auto" || n == selection)
        .collect();
    if names.is_empty() {
        bail!("the snapshot has no window for `{selection}`");
    }
    let mut groups: Vec<(Box<dyn Backend>, Vec<WindowPlan>)> = Vec::new();
    for name in &names {
        let b = match backend::by_name(name) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("skipping windows of {name}: {e:#}");
                continue;
            }
        };
        let windows: Vec<&Window> = snap.windows.iter().filter(|w| &w.backend == name).collect();
        // The front window comes first in the snapshot: create it last.
        let plans: Vec<WindowPlan> = plan(&windows, &cfg, b.caps()).into_iter().rev().collect();
        groups.push((b, plans));
    }
    if args.dry_run {
        for (b, plans) in &groups {
            println!("# {}", b.display_name());
            for p in plans {
                println!("{}", b.restore_script(p, cfg.restore.delay_ms));
            }
        }
        return Ok(());
    }

    let procs = procs::process_table()?;
    let say = |msg: String| {
        if args.auto {
            log!("{msg}")
        } else {
            println!("{msg}")
        }
    };
    replay(
        &groups,
        &Replay {
            procs: &procs,
            table: &procs::process_table,
            quiet: &quiet_since_it_opened,
            snap: &snap,
            boot: &boot,
            force: args.force,
            auto: args.auto,
            delay_ms: cfg.restore.delay_ms,
        },
        store,
        &say,
    )
}

/// What a restore runs with.
struct Replay<'a> {
    procs: &'a [procs::Proc],
    /// The process table at the time it is called.
    table: &'a dyn Fn() -> Result<Vec<procs::Proc>>,
    /// Whether nothing was typed in that window since it opened.
    quiet: &'a dyn Fn(&StartupWindow) -> bool,
    snap: &'a Snapshot,
    boot: &'a Boot,
    force: bool,
    auto: bool,
    delay_ms: u64,
}

/// How long a terminal that runs as an unattended restore starts counts as
/// just opened: the shell hook starts the agent from the first window of a
/// terminal the user opens after a reboot, a second or so after its launch.
const JUST_OPENED: Duration = Duration::from_secs(60);

/// How long the youngest of `pids` has been running.
fn running_for(pids: &[i32]) -> Option<Duration> {
    let start = pids.iter().filter_map(|&p| procs::start_time(p)).max()?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some(Duration::from_secs(now.saturating_sub(start).max(0) as u64))
}

/// Whether a restore may close the terminal's startup window once its own
/// are open: that of a terminal it launched itself (its default window),
/// and, unattended, that of a terminal that opened moments ago
/// (`running_for`) — the shell hook's case, where the user's first terminal
/// after a reboot started the agent from its blank window. That window's
/// shell goes with it; the agent, in a session of its own, does not.
fn closes_startup_window(was_running: bool, auto: bool, running_for: Option<Duration>) -> bool {
    !was_running || (auto && running_for.is_some_and(|d| d < JUST_OPENED))
}

/// The window a terminal opened by itself when it started.
#[derive(Debug, PartialEq)]
struct StartupWindow {
    id: String,
    tty: String,
    shell: i32,
}

/// The startup window of `b`: its only window, with a single pane. Among
/// several, nothing tells which one the terminal opened by itself.
fn startup_window(b: &dyn Backend, procs: &[procs::Proc]) -> Option<StartupWindow> {
    let layout = b.read_layout(procs).ok()?;
    let [window] = &layout.windows[..] else {
        return None;
    };
    let [tab] = &window.tabs[..] else {
        return None;
    };
    let [pane] = &tab.terminals[..] else {
        return None;
    };
    let session = match pane.tty.as_deref().and_then(backend::short_tty) {
        Some(tty) => procs::session_on_tty(procs, &tty)?,
        // The terminal reports no tty: its only shell is that pane's.
        None => {
            let mut sessions = procs::tty_sessions(procs, &b.host_pids(procs));
            sessions.pop().filter(|_| sessions.is_empty())?
        }
    };
    let mut ids = b.blank_windows().ok()?;
    let id = ids.pop().filter(|_| ids.is_empty())?;
    Some(StartupWindow {
        id,
        tty: session.tty,
        shell: session.shell_pid,
    })
}

/// Whether the shell of `w` waits at its prompt with no job at all, not even
/// in the background.
fn idle(w: &StartupWindow, procs: &[procs::Proc]) -> bool {
    procs::session_on_tty(procs, &w.tty).is_some_and(|s| s.shell_pid == w.shell && s.fg.is_none())
        && !procs.iter().any(|p| {
            p.ppid == w.shell
                || (p.tty == w.tty && p.pid != w.shell && procs::basename(&p.comm) != "login")
        })
}

/// How long after its shell started a window may still show its first prompt.
const FIRST_PROMPT: Duration = Duration::from_secs(2);

/// Whether nothing happened in `w` past its first prompt. A terminal device
/// dates its last input or output; the prompt comes when the shell has read
/// its startup files, which takes a while after a reboot: when the hook at
/// the end of them started this agent, that is when the count starts.
fn quiet_since_it_opened(w: &StartupWindow) -> bool {
    let from = if background::hook_shell() == Some(w.shell) {
        std::process::id() as i32
    } else {
        w.shell
    };
    let last = std::fs::metadata(format!("/dev/{}", w.tty)).and_then(|m| m.accessed());
    match (last, procs::started_at(from)) {
        (Ok(last), Some(start)) => last <= start + FIRST_PROMPT,
        _ => false,
    }
}

/// Rebuilds the windows of `groups` (each terminal with its plans), once
/// every terminal was checked, under the restore lock; records the boot as
/// restored when that is what happened.
fn replay(
    groups: &[(Box<dyn Backend>, Vec<WindowPlan>)],
    r: &Replay,
    store: &Store,
    say: &dyn Fn(String),
) -> Result<()> {
    // Check every terminal before touching any.
    let mut was_running = Vec::new();
    for (b, _) in groups {
        let running = b.running(r.procs);
        if running && !r.force && !r.auto {
            let open = open_panes(b.as_ref(), r.procs)?;
            if open > 1 {
                bail!(
                    "{} already has {open} panes open; restoring would duplicate them. Close \
                     them, pass --force, or restore another terminal with --backend (see \
                     `termrevive doctor` about the terminal's own window restoration).",
                    b.display_name()
                );
            }
        }
        was_running.push(running);
    }

    let _lock = store.lock()?;
    // Before touching any terminal: an agent killed half way through (out of
    // memory, a panic, `install` replacing it) is started again by launchd,
    // and must not open every window a second time.
    if r.auto {
        store.mark_login_restore_tried(r.boot)?;
    }
    say(format!(
        "restoring {} from {}",
        summary(r.snap),
        r.snap.taken_at.format("%F %T")
    ));
    let mut failures = Vec::new();
    for ((b, plans), was_running) in groups.iter().zip(was_running) {
        let result = (|| -> Result<()> {
            b.ensure_running()?;
            let started = if was_running {
                running_for(&b.host_pids(r.procs))
            } else {
                Some(Duration::ZERO)
            };
            let startup = if !closes_startup_window(was_running, r.auto, started) {
                None
            } else {
                if !was_running {
                    // Give the freshly launched app a moment to open its default window.
                    std::thread::sleep(Duration::from_secs(1));
                }
                (r.table)()
                    .ok()
                    .and_then(|p| startup_window(b.as_ref(), &p))
            };
            for (i, p) in plans.iter().enumerate() {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(r.delay_ms));
                }
                b.restore_window(p, r.delay_ms)
                    .with_context(|| format!("restoring window {}/{}", i + 1, plans.len()))?;
                say(format!(
                    "{}: window {}/{} done ({} tab(s))",
                    b.display_name(),
                    i + 1,
                    plans.len(),
                    p.tabs.len()
                ));
            }
            // Looked at again now: only a window still unused goes, and in
            // doubt it stays.
            let unused = |w: &StartupWindow| {
                (r.table)().is_ok_and(|p| idle(w, &p))
                    && b.blank_windows().is_ok_and(|ids| ids.contains(&w.id))
                    && (r.quiet)(w)
            };
            let mut closing = Vec::new();
            match startup {
                Some(w) if unused(&w) => closing.push(w.id),
                Some(_) => say(format!(
                    "{}: its first window stays open: it may be in use",
                    b.display_name()
                )),
                None => {}
            }
            b.close_windows(&closing)
        })();
        if let Err(e) = result {
            say(format!("{}: {e:#}", b.display_name()));
            failures.push(b.display_name());
        }
    }
    // A restore of the whole snapshot is this boot's restore: auto-save may
    // go on, and the agent has nothing left to restore. Not when it failed,
    // or left a terminal out: a retry by hand must find the same snapshot.
    // The one at login is not tried again during the boot either way (marked
    // above).
    let restored: Vec<String> = groups.iter().map(|(b, _)| b.name().to_string()).collect();
    if failures.is_empty() && covers(r.snap, &restored) {
        store.mark_restored(r.boot)?;
    }
    if !failures.is_empty() {
        bail!("could not restore {}", failures.join(", "));
    }
    Ok(())
}

/// `snap` with the windows of the terminal `selection` only (`auto`: all).
fn of_backend(mut snap: Snapshot, selection: &str) -> Result<Snapshot> {
    snap.windows
        .retain(|w| selection == "auto" || w.backend == selection);
    if snap.windows.is_empty() && selection != "auto" {
        bail!("the snapshot has no window for `{selection}`");
    }
    Ok(snap)
}

fn show(snap: &Snapshot, cfg: &Config) -> Result<()> {
    println!("{} — {}", snap.taken_at.format("%F %T"), summary(snap));
    for (wi, w) in snap.windows.iter().enumerate() {
        let tag = if w.orphans {
            " (programs without a visible terminal)"
        } else {
            ""
        };
        println!("\nwindow {} · {}{tag}", wi + 1, display(&w.backend));
        for (ti, t) in w.tabs.iter().enumerate() {
            let sel = if t.selected { "*" } else { " " };
            println!("  {sel}tab {}  {}", ti + 1, t.title);
            for p in &t.panes {
                let l = cfg.launch(p);
                let action = match (&l.input, l.run) {
                    (Some(cmd), true) => format!("run   {cmd}"),
                    (Some(cmd), false) => format!("type  {cmd}"),
                    (None, _) => "shell".into(),
                };
                println!("      {:<6}{}", "", action);
                println!("      {:<6}in {}", "", l.cwd);
            }
        }
    }
    Ok(())
}

/// The saved snapshots, one per line: ID, when it was taken, what it holds.
fn list(store: &Store, paths: bool) -> Result<String> {
    let line = |id: &str, p: &Path| {
        let what = match store::read(p) {
            Ok(s) => format!("{}  {}", s.taken_at.format("%F %T"), summary(&s)),
            Err(e) => format!("(unreadable: {e:#})"),
        };
        match paths {
            true => format!("{id}  {what}  {}\n", p.display()),
            false => format!("{id}  {what}\n"),
        }
    };
    let saved = store.list()?;
    let mut out = String::new();
    for (id, p) in store::ids(&saved).iter().zip(&saved) {
        out += &line(id, p);
    }
    if saved.is_empty() {
        out += "no snapshot yet\n";
    }
    let previous = store.previous_path(&procs::boot());
    if previous.exists() {
        out += "\nlast snapshot of the previous boot:\n";
        out += &line("previous", &previous);
    }
    if !saved.is_empty() || previous.exists() {
        out += "\n`termrevive restore <ID>` restores one, `termrevive show <ID>` shows it\n";
    }
    Ok(out)
}

fn config(init: bool) -> Result<()> {
    let path = rules::config_path().context("no home directory")?;
    if init {
        if path.exists() {
            bail!("{} already exists", path.display());
        }
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, rules::DEFAULT_CONFIG)?;
        println!("wrote {}", path.display());
    } else {
        let state = if path.exists() {
            ""
        } else {
            " (not created; built-in defaults apply)"
        };
        println!("{}{state}", path.display());
    }
    Ok(())
}

/// Writes every setting restores depend on, for the installed terminals.
fn fix_settings(backends: &[Box<dyn Backend>]) -> Result<()> {
    for b in backends.iter().filter(|b| b.installed()) {
        for s in b.settings().into_iter().filter(|s| !s.ok) {
            let path = b.apply_setting(&s)?;
            println!(
                "set {} {} = {} in {} (was {})",
                b.display_name(),
                s.name,
                s.wanted,
                path.display(),
                s.current.as_deref().unwrap_or("default")
            );
        }
    }
    Ok(())
}

/// The terminal settings restores need that are set, by `doctor --fix` or by
/// the user: uninstalling cannot tell which, so it names them. Without
/// restores, they keep a terminal from reopening its own windows.
fn kept_settings(backends: &[Box<dyn Backend>]) -> Vec<String> {
    backends
        .iter()
        .filter(|b| b.installed())
        .flat_map(|b| {
            let name = b.display_name();
            b.settings()
                .into_iter()
                .filter(|s| s.ok)
                .filter_map(move |s| Some(format!("{name} {} = {}", s.name, s.current?)))
        })
        .collect()
}

fn doctor(backends: &[Box<dyn Backend>], store: &Store) -> Result<()> {
    let ok = |b: bool| if b { "ok  " } else { "warn" };
    let procs = procs::process_table()?;
    for b in backends {
        let name = b.display_name();
        if !b.installed() {
            println!("[ -- ] {name}: not installed");
            continue;
        }
        if b.running(&procs) {
            match b.read_layout(&procs) {
                Ok(l) => println!(
                    "[ok  ] {name}: running, readable ({} window(s))",
                    l.windows.len()
                ),
                Err(e) => println!("[warn] {name}: running but unreadable: {e:#}"),
            }
        } else {
            println!("[ok  ] {name}: installed, not running");
        }
        for s in b.settings() {
            let fix = if s.ok {
                String::new()
            } else {
                format!("  → {}; fix: `termrevive doctor --fix`", s.why)
            };
            println!(
                "[{}] {name} {} = {}{fix}",
                ok(s.ok),
                s.name,
                s.current.as_deref().unwrap_or("default"),
            );
        }
    }
    let setups = background::installed();
    let (line, warnings) = setup_lines(&setups);
    match line {
        Some(l) => println!("[ok  ] agent: {l}"),
        None => println!("[ok  ] agent: not installed"),
    }
    for w in warnings {
        println!("[warn] agent: {w}");
    }
    if let Some(s) = setups.first() {
        match (store.running_agent(), &s.mode) {
            (Some(a), _) => println!(
                "[ok  ] agent running (pid {})",
                a.pid.map_or("?".into(), |p| p.to_string())
            ),
            (None, background::Mode::Shell(_)) => {
                println!("[ok  ] agent not running: the next terminal that opens starts it")
            }
            // Restore only: it is done once it restored.
            (None, _) if s.config.save_every.is_none() => println!("[ok  ] agent not running"),
            (None, _) => println!(
                "[warn] agent not running: see {}",
                store.log_path().display()
            ),
        }
    }
    let legacy = launchd::legacy_installed();
    if !legacy.is_empty() {
        println!(
            "[warn] previous agents still installed ({}): they relaunch every 2 minutes; \
             run `termrevive install` to replace them with the single agent",
            legacy.join(", ")
        );
    }
    match store.latest() {
        Ok(Some(s)) => println!(
            "[ok  ] latest snapshot {}: {}",
            s.taken_at.format("%F %T"),
            summary(&s)
        ),
        Ok(None) => println!("[warn] no snapshot yet"),
        Err(e) => println!("[warn] latest snapshot: {e:#}"),
    }
    match rules::config_path() {
        Some(p) if p.exists() => match Config::load() {
            Ok(cfg) => {
                let problems = cfg.problems();
                if problems.is_empty() {
                    println!("[ok  ] config {}", p.display());
                }
                for problem in problems {
                    println!("[warn] config {}: {problem}", p.display());
                }
            }
            Err(e) => println!("[warn] config: {e:#}"),
        },
        _ => println!("[ok  ] config: built-in defaults"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::{Pane, Tab};

    fn win(title: &str, cwd: &str) -> Vec<Window> {
        vec![Window {
            backend: "ghostty".into(),
            orphans: false,
            tabs: vec![Tab {
                title: title.into(),
                selected: true,
                panes: vec![Pane {
                    title: title.into(),
                    cwd: cwd.into(),
                    program: None,
                }],
            }],
        }]
    }

    fn boot(time: i64, session: &str) -> Boot {
        Boot {
            time,
            session: Some(session.into()),
        }
    }

    fn snap(boot: &Boot, windows: Vec<Window>) -> Snapshot {
        Snapshot {
            windows,
            ..store::empty_snapshot(boot)
        }
    }

    #[test]
    fn spinner_glyphs_do_not_count_as_changes() {
        assert!(same_layout(
            &win("✳ fix-bug", "/a"),
            &win("◐ fix-bug", "/a")
        ));
        assert!(!same_layout(
            &win("✳ fix-bug", "/a"),
            &win("✳ fix-bug", "/b")
        ));
        assert!(!same_layout(&win("✳ fix-bug", "/a"), &win("✳ other", "/a")));
    }

    #[test]
    fn only_a_restore_of_every_terminal_covers_the_snapshot() {
        let mut windows = win("a", "/");
        windows.extend(win("b", "/"));
        windows[1].backend = "iterm2".into();
        let snap = snap(&boot(1, "A"), windows);
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(covers(&snap, &names(&["ghostty", "iterm2"])));
        assert!(!covers(&snap, &names(&["ghostty"])), "--backend ghostty");
    }

    #[test]
    fn terminals_without_splits_get_extra_panes_as_tabs() {
        let mut w = win("t", "/").remove(0);
        let pane = w.tabs[0].panes[0].clone();
        w.tabs[0].panes.push(pane);
        let cfg = Config::default();
        let split = plan(&[&w], &cfg, Caps { splits: true });
        assert_eq!(split[0].tabs.len(), 1);
        assert_eq!(split[0].tabs[0].panes.len(), 2);
        let flat = plan(&[&w], &cfg, Caps { splits: false });
        assert_eq!(flat[0].tabs.len(), 2);
        assert!(flat[0].tabs[0].selected && !flat[0].tabs[1].selected);
    }

    #[test]
    fn auto_save_writes_changes_and_waits_for_the_restore_after_a_reboot() {
        let (old, new) = (boot(1, "A"), boot(2, "B"));
        let before = snap(&old, win("a", "/a"));
        let fresh = snap(&new, win("zsh", "/"));
        let never = || -> bool { panic!("the plist is read only after a reboot") };

        let none = (None, None);
        assert_eq!(auto_save(None, &fresh, none, never), AutoSave::Write);
        let same = snap(&old, win("◐ a", "/a"));
        assert_eq!(
            auto_save(Some(&before), &same, none, never),
            AutoSave::Unchanged
        );
        let moved = snap(&old, win("a", "/b"));
        assert_eq!(
            auto_save(Some(&before), &moved, none, never),
            AutoSave::Write
        );

        // After a reboot, with auto-restore on: wait until this boot's restore.
        assert_eq!(
            auto_save(Some(&before), &fresh, (Some(&old), None), || true),
            AutoSave::WaitForRestore
        );
        assert_eq!(
            auto_save(Some(&before), &fresh, (Some(&new), None), never),
            AutoSave::Write
        );
        // It failed: nothing left to wait for (the store keeps the previous
        // boot's snapshot, the default of a retry by hand).
        assert_eq!(
            auto_save(Some(&before), &fresh, (Some(&old), Some(&new)), never),
            AutoSave::Write
        );
        // Auto-save only: written.
        assert_eq!(
            auto_save(Some(&before), &fresh, none, || false),
            AutoSave::Write
        );
    }

    #[test]
    fn unreadable_terminals_keep_their_previous_windows() {
        let mut latest = win("g", "/g");
        latest.extend(win("i", "/i"));
        latest[1].backend = "iterm2".into();
        let latest = snap(&boot(1, "A"), latest);
        let mut now = snap(&boot(1, "A"), win("g2", "/g2"));
        carry_over(
            &mut now,
            Some(&latest),
            &[("iterm2".into(), "refused".into())],
        );
        let titles: Vec<&str> = now
            .windows
            .iter()
            .map(|w| w.tabs[0].title.as_str())
            .collect();
        assert_eq!(titles, ["g2", "i"]);
        carry_over(&mut now, None, &[("iterm2".into(), "refused".into())]);
        assert_eq!(now.windows.len(), 2);
    }

    #[test]
    fn the_restore_at_login_runs_once_per_boot_from_an_earlier_one() {
        let (old, new) = (boot(1, "A"), boot(2, "B"));
        let before = snap(&old, win("a", "/"));
        assert_eq!(auto_restore_skip(&before, &new, (None, None)), None);
        assert_eq!(
            auto_restore_skip(&before, &new, (Some(&old), Some(&old))),
            None
        );
        assert_eq!(
            auto_restore_skip(&before, &new, (Some(&new), None)),
            Some("already restored for this boot")
        );
        assert!(
            auto_restore_skip(&before, &new, (None, Some(&new)))
                .is_some_and(|why| why.contains("failed")),
            "an agent restarted by launchd does not try again"
        );
        let after = snap(&new, win("a", "/"));
        assert_eq!(
            auto_restore_skip(&after, &new, (None, None)),
            Some("latest snapshot is from this boot")
        );
    }

    #[test]
    fn an_unrestored_reboot_defaults_to_the_snapshot_from_before_it() {
        let (old, new) = (boot(1, "A"), boot(2, "B"));
        let before = snap(&old, win("a", "/"));
        let fresh = snap(&new, win("zsh", "/"));
        let hour = Some(Duration::from_secs(3600));
        let since = |restored, saved_by_hand, kept_for| Since {
            boot: &new,
            restored,
            saved_by_hand,
            kept_for,
        };
        // Auto-saves of the fresh windows replaced latest.json.
        let pick = |s: &Since| default_snapshot(&fresh, Some(&before), s);
        assert_eq!(
            pick(&since(Some(&old), Some(&old), hour)),
            Pick::PreviousBoot
        );
        // This boot was restored, or saved by hand: the latest is what the
        // user wants now.
        assert_eq!(pick(&since(Some(&new), None, hour)), Pick::Latest);
        assert_eq!(pick(&since(None, Some(&new), hour)), Pick::Latest);
        // More than a day after the reboot, or no age known: the latest,
        // with a word about the one kept.
        let days = Some(Duration::from_secs(2 * 24 * 3600));
        assert_eq!(pick(&since(None, None, days)), Pick::LatestPreviousKept);
        assert_eq!(pick(&since(None, None, None)), Pick::LatestPreviousKept);
        // Nothing saved since the reboot, or nothing kept from before it.
        let s = since(None, None, hour);
        assert_eq!(default_snapshot(&before, Some(&before), &s), Pick::Latest);
        assert_eq!(default_snapshot(&fresh, None, &s), Pick::Latest);
    }

    /// A terminal that records what a restore asks of it.
    struct Fake {
        name: &'static str,
        running: bool,
        open: usize,
        fails: bool,
        /// The emulator process, when it runs.
        host: i32,
        /// Whether it reports the tty of a pane.
        tells_tty: bool,
        /// What happens while its windows are read.
        meanwhile: Option<Box<dyn Fn()>>,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl Backend for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn display_name(&self) -> &'static str {
            self.name
        }
        fn caps(&self) -> Caps {
            Caps { splits: true }
        }
        fn installed(&self) -> bool {
            true
        }
        fn host_pids(&self, procs: &[procs::Proc]) -> Vec<i32> {
            if self.running || procs.iter().any(|p| p.pid == self.host) {
                vec![self.host]
            } else {
                Vec::new()
            }
        }
        fn read_layout(&self, _: &[procs::Proc]) -> Result<backend::RawLayout> {
            if self.name == "unreadable" {
                bail!("did not answer");
            }
            if let Some(f) = &self.meanwhile {
                f();
            }
            // One pane per window; the shells of `SHELLS` in turn.
            let window = |i: usize| backend::RawWindow {
                tabs: vec![backend::RawTab {
                    title: String::new(),
                    selected: true,
                    terminals: vec![backend::RawTerminal {
                        id: String::new(),
                        title: String::new(),
                        cwd: String::new(),
                        tty: self.tells_tty.then(|| format!("/dev/ttys00{i}")),
                    }],
                }],
            };
            Ok(backend::RawLayout {
                windows: (0..self.open).map(window).collect(),
            })
        }
        fn ensure_running(&self) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("{}: start", self.name));
            Ok(())
        }
        fn blank_windows(&self) -> Result<Vec<String>> {
            Ok((0..self.open)
                .map(|i| ["blank", "blank 2", "blank 3"][i].into())
                .collect())
        }
        fn close_windows(&self, ids: &[String]) -> Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("{}: close {}", self.name, ids.join(",")));
            Ok(())
        }
        fn restore_script(&self, _: &WindowPlan, _: u64) -> String {
            String::new()
        }
        fn settings(&self) -> Vec<backend::Setting> {
            let setting = |name, current: Option<&str>, ok| backend::Setting {
                name,
                current: current.map(String::from),
                wanted: "never",
                ok,
                why: "",
            };
            vec![
                setting("save-state", Some("never"), true),
                setting("unset", None, true),
                setting("wrong", Some("always"), false),
            ]
        }
        fn restore_window(&self, w: &WindowPlan, _: u64) -> Result<()> {
            if self.name == "crash" {
                panic!("the agent is killed half way through");
            }
            if self.fails {
                bail!("did not answer");
            }
            self.calls.borrow_mut().push(format!(
                "{}: window of {} tab(s)",
                self.name,
                w.tabs.len()
            ));
            Ok(())
        }
    }

    type Calls = std::rc::Rc<std::cell::RefCell<Vec<String>>>;

    fn fake(
        name: &'static str,
        running: bool,
        open: usize,
        fails: bool,
        calls: &Calls,
    ) -> Box<dyn Backend> {
        Box::new(Fake {
            name,
            running,
            open,
            fails,
            host: 1,
            tells_tty: true,
            meanwhile: None,
            calls: calls.clone(),
        })
    }

    fn one_window() -> Vec<WindowPlan> {
        vec![WindowPlan {
            tabs: vec![TabPlan {
                selected: true,
                panes: vec![rules::Launch {
                    cwd: "/".into(),
                    input: None,
                    run: false,
                }],
            }],
        }]
    }

    /// Terminal 7 with an idle shell on `ttys000`.
    const SHELLS: &str = "\
        7 1 7 0 ?? /Applications/T.app/T\n\
        20 7 20 0 ?? /usr/bin/login\n\
        21 20 21 21 ttys000 -/bin/zsh\n";

    fn replay_with(
        groups: &[(Box<dyn Backend>, Vec<WindowPlan>)],
        snap: &Snapshot,
        store: &Store,
        modes: (bool, bool),
    ) -> Result<()> {
        replay_among(groups, snap, store, modes, (SHELLS, true))
    }

    /// With the process table `ps`, and the startup window `quiet` or not.
    fn replay_among(
        groups: &[(Box<dyn Backend>, Vec<WindowPlan>)],
        snap: &Snapshot,
        store: &Store,
        (force, auto): (bool, bool),
        (ps, quiet): (&str, bool),
    ) -> Result<()> {
        let boot = boot(2, "B");
        let r = Replay {
            procs: &[],
            table: &|| Ok(procs::parse_ps(ps)),
            quiet: &|_| quiet,
            snap,
            boot: &boot,
            force,
            auto,
            delay_ms: 0,
        };
        replay(groups, &r, store, &|_| {})
    }

    #[test]
    fn a_save_that_could_read_nothing_is_not_one() {
        let store = store::scratch("save-unreadable");
        let calls = Calls::default();
        let mut w = win("a", "/");
        w[0].backend = "unreadable".into();
        let before = snap(&boot(1, "A"), w);
        store.write(&before).unwrap();
        let bytes = std::fs::read(store.latest_path()).unwrap();
        let save_with = |backends: &[Box<dyn Backend>], auto: bool| {
            save(backends, auto, &store, &mut Notes::new(auto), None)
        };

        // By hand it fails; the agent goes on. Either way nothing is written,
        // also in a later boot than the snapshot's.
        let unreadable = [fake("unreadable", true, 1, false, &calls)];
        let err = save_with(&unreadable, false).unwrap_err().to_string();
        assert!(err.starts_with("nothing saved"), "{err}");
        save_with(&unreadable, true).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert_eq!(std::fs::read(store.latest_path()).unwrap(), bytes);
        assert_eq!(store.saved_by_hand(), None);

        // Beside a terminal that answers, its windows are kept.
        let readable = Fake {
            name: "ok",
            running: true,
            open: 1,
            fails: false,
            host: i32::MAX,
            tells_tty: false,
            meanwhile: None,
            calls: calls.clone(),
        };
        let [unreadable] = unreadable;
        save_with(&[unreadable, Box::new(readable)], false).unwrap();
        let latest = store.latest().unwrap().unwrap();
        assert_eq!(latest.backends(), ["ok", "unreadable"]);
        assert!(store.saved_by_hand().is_some());
    }

    #[test]
    fn an_automatic_save_gives_way_to_a_restore_that_starts_meanwhile() {
        let store = std::rc::Rc::new(store::scratch("save-meanwhile"));
        let lock = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (held, by) = (lock.clone(), store.clone());
        let slow = Fake {
            name: "ok",
            running: true,
            open: 1,
            fails: false,
            host: i32::MAX,
            tells_tty: false,
            meanwhile: Some(Box::new(move || {
                held.borrow_mut().get_or_insert_with(|| by.lock().unwrap());
            })),
            calls: Calls::default(),
        };
        let backends: [Box<dyn Backend>; 1] = [Box::new(slow)];
        let save = || save(&backends, true, &store, &mut Notes::new(true), None);
        save().unwrap();
        assert!(lock.borrow().is_some());
        assert_eq!(store.list().unwrap().len(), 0, "half of the windows");
    }

    #[test]
    fn a_restore_refuses_to_duplicate_open_panes_before_touching_anything() {
        let store = store::scratch("replay-refuse");
        let calls = Calls::default();
        let mut windows = win("a", "/");
        windows.extend(win("b", "/"));
        windows[1].backend = "busy".into();
        windows[0].backend = "idle".into();
        let s = snap(&boot(1, "A"), windows);
        let groups = vec![
            (fake("idle", true, 1, false, &calls), one_window()),
            (fake("busy", true, 3, false, &calls), one_window()),
        ];
        let err = replay_with(&groups, &s, &store, (false, false)).unwrap_err();
        assert!(
            err.to_string().contains("busy already has 3 panes open"),
            "{err}"
        );
        assert!(calls.borrow().is_empty(), "nothing was touched");
        assert_eq!(store.restored_boot(), None);

        // --force, or the restore at login, goes ahead.
        replay_with(&groups, &s, &store, (true, false)).unwrap();
        assert_eq!(
            *calls.borrow(),
            [
                "idle: start",
                "idle: window of 1 tab(s)",
                "idle: close ",
                "busy: start",
                "busy: window of 1 tab(s)",
                "busy: close "
            ]
        );
        assert_eq!(
            store.restored_boot(),
            Some(boot(2, "B")),
            "the whole snapshot"
        );
        assert_eq!(store.login_restore_tried(), None, "only the one at login");
    }

    #[test]
    fn a_failed_or_partial_restore_leaves_the_boot_unrestored() {
        let calls = Calls::default();
        let mut windows = win("a", "/");
        windows.extend(win("b", "/"));
        windows[0].backend = "ok".into();
        windows[1].backend = "broken".into();
        let s = snap(&boot(1, "A"), windows);
        let groups = || {
            vec![
                (fake("ok", true, 0, false, &calls), one_window()),
                (fake("broken", true, 0, true, &calls), one_window()),
            ]
        };

        let store = store::scratch("replay-failed");
        let err = replay_with(&groups(), &s, &store, (false, false)).unwrap_err();
        assert!(
            err.to_string().contains("could not restore broken"),
            "{err}"
        );
        assert_eq!(
            store.restored_boot(),
            None,
            "a retry finds the same snapshot"
        );

        // One terminal of two (--backend): not the whole snapshot.
        let store = store::scratch("replay-partial");
        replay_with(&groups()[..1], &s, &store, (false, false)).unwrap();
        assert_eq!(store.restored_boot(), None);

        // At login it is not tried again, yet the boot is not restored: a
        // retry by hand restores the snapshot from before the reboot.
        let store = store::scratch("replay-login");
        assert!(replay_with(&groups(), &s, &store, (false, true)).is_err());
        assert_eq!(store.restored_boot(), None);
        assert_eq!(store.login_restore_tried(), Some(boot(2, "B")));
        let store = store::scratch("replay-login-ok");
        let one = || vec![(fake("ghostty", true, 0, false, &calls), one_window())];
        replay_with(
            &one(),
            &snap(&boot(1, "A"), win("a", "/")),
            &store,
            (false, true),
        )
        .unwrap();
        assert_eq!(store.restored_boot(), Some(boot(2, "B")));
    }

    #[test]
    fn an_agent_killed_during_the_login_restore_does_not_restore_again() {
        let store = store::scratch("replay-crash");
        let calls = Calls::default();
        let mut w = win("a", "/");
        w[0].backend = "crash".into();
        let before = snap(&boot(1, "A"), w);
        let groups = vec![(fake("crash", true, 0, false, &calls), one_window())];
        // Killed half way: neither success nor failure gets recorded after.
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            replay_with(&groups, &before, &store, (false, true))
        }));
        assert!(killed.is_err());
        assert_eq!(calls.borrow().as_slice(), ["crash: start"]);

        // launchd starts the agent again.
        let new = boot(2, "B");
        let (restored, tried) = (store.restored_boot(), store.login_restore_tried());
        assert_eq!(restored, None, "a retry by hand finds the same snapshot");
        assert!(
            auto_restore_skip(&before, &new, (restored.as_ref(), tried.as_ref())).is_some(),
            "no second restore on top of the half-done one"
        );
        let fresh = snap(&new, win("zsh", "/"));
        assert_eq!(
            auto_save(Some(&before), &fresh, (None, tried.as_ref()), || true),
            AutoSave::Write,
            "auto-save does not wait for it"
        );
    }

    #[test]
    fn the_agent_saves_on_the_wall_clock_and_when_the_mac_struggles() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |s: u64| t0 + Duration::from_secs(s);
        let every = Duration::from_secs(600);
        let warn = Some("memory pressure: warn");
        let pressure = |w: &str| Some(Due::Pressure(w.into()));

        assert_eq!(due(t0, None, every, None, false), Some(Due::Periodic));
        assert_eq!(due(at(599), Some(t0), every, None, false), None);
        assert_eq!(
            due(at(600), Some(t0), every, None, false),
            Some(Due::Periodic)
        );
        // Woken from a night's sleep: due at once.
        assert_eq!(
            due(at(8 * 3600), Some(t0), every, None, false),
            Some(Due::Periodic)
        );
        // A clock set back.
        assert_eq!(
            due(t0, Some(at(60)), every, None, false),
            Some(Due::Periodic)
        );

        // Struggling: 90 s after the last save at the earliest.
        assert_eq!(due(at(60), Some(t0), every, warn, false), None);
        assert_eq!(
            due(at(90), Some(t0), every, warn, false),
            pressure("memory pressure: warn")
        );
        assert_eq!(
            due(at(700), Some(t0), every, warn, false),
            pressure("memory pressure: warn"),
            "the reason is logged even when the interval passed too"
        );
        // Critical for long: every 5 minutes, not only once.
        assert_eq!(due(at(299), Some(t0), every, None, true), None);
        assert_eq!(
            due(at(300), Some(t0), every, None, true),
            pressure("memory pressure: critical")
        );
        // A shorter interval still applies.
        let minute = Duration::from_secs(60);
        assert_eq!(
            due(at(60), Some(t0), minute, None, true),
            Some(Due::Periodic)
        );
    }

    #[test]
    fn show_is_limited_to_the_terminal_asked_for() {
        let mut windows = win("a", "/");
        windows.extend(win("b", "/"));
        windows[1].backend = "kitty".into();
        let snap = snap(&boot(1, "A"), windows);
        let shown = |b: &str| of_backend(snap.clone(), b).map(|s| s.backends());
        assert_eq!(shown("auto").unwrap(), ["ghostty", "kitty"]);
        assert_eq!(shown("kitty").unwrap(), ["kitty"]);
        assert!(shown("iterm2").is_err(), "as restore says");
    }

    #[test]
    fn uninstalling_names_the_settings_left_behind() {
        let calls = Calls::default();
        let backends = [fake("ghostty", false, 0, false, &calls)];
        assert_eq!(kept_settings(&backends), ["ghostty save-state = never"]);
    }

    #[test]
    fn a_damaged_latest_snapshot_does_not_hide_the_others() {
        let store = store::scratch("damaged-latest");
        let said = std::cell::Cell::new(0);
        let latest = || latest_or_newest(&store, |_| said.set(said.get() + 1));
        let err = latest().unwrap_err().to_string();
        assert!(err.contains("no snapshot yet"), "{err}");

        store.write(&snap(&boot(1, "A"), win("a", "/a"))).unwrap();
        assert_eq!(latest().unwrap().windows, win("a", "/a"));
        assert_eq!(said.get(), 0);
        // Emptied by a crash, then lost.
        std::fs::write(store.latest_path(), "").unwrap();
        assert_eq!(latest().unwrap().windows, win("a", "/a"));
        std::fs::remove_file(store.latest_path()).unwrap();
        assert_eq!(latest().unwrap().windows, win("a", "/a"));
        assert_eq!(said.get(), 2, "the user is told");
    }

    #[test]
    fn the_list_gives_ids_that_restore_and_show_take() {
        let store = store::scratch("list-ids");
        assert_eq!(list(&store, false).unwrap(), "no snapshot yet\n");

        store.write(&snap(&boot(1, "A"), win("a", "/a"))).unwrap();
        let now = procs::boot();
        let file = store.write(&snap(&now, win("b", "/b"))).unwrap();
        let out = list(&store, false).unwrap();
        assert!(!out.contains(".json"), "{out}");
        let first = |l: &str| PathBuf::from(l.split_whitespace().next().unwrap());
        let newest = first(out.lines().next().unwrap());
        assert_eq!(pick(&store, Some(&newest)).unwrap().windows, win("b", "/b"));
        let previous = first(out.lines().find(|l| l.starts_with("previous ")).unwrap());
        assert_eq!(
            pick(&store, Some(&previous)).unwrap().windows,
            win("a", "/a")
        );
        assert!(list(&store, true).unwrap().contains(file.to_str().unwrap()));

        // `latest` stands even when its file is damaged.
        std::fs::write(store.latest_path(), "").unwrap();
        let latest = pick(&store, Some(Path::new("latest"))).unwrap();
        assert_eq!(latest.windows, win("b", "/b"));
    }

    #[test]
    fn until_a_boot_saves_the_latest_snapshot_is_the_previous_one() {
        let store = store::scratch("previous-unsaved");
        store.write(&snap(&boot(1, "A"), win("a", "/a"))).unwrap();
        let last = snap(&boot(2, "B"), win("b", "/b"));
        store.write(&last).unwrap();
        let previous = || pick(&store, Some(Path::new("previous"))).unwrap().windows;
        assert_eq!(previous(), win("b", "/b"));
        let out = list(&store, true).unwrap();
        let line = out.lines().find(|l| l.starts_with("previous ")).unwrap();
        assert!(line.ends_with("latest.json"), "{out}");

        // The first save of this boot keeps it as `previous`.
        let now = procs::boot();
        store.write(&snap(&now, win("c", "/c"))).unwrap();
        assert_eq!(previous(), win("b", "/b"));
    }

    #[test]
    fn a_snapshot_is_named_as_an_argument_or_an_option() {
        let named = |args: &[&str]| {
            let args = ["termrevive"].iter().chain(args);
            match Cli::try_parse_from(args).map(|c| c.cmd) {
                Ok(
                    Cmd::Restore {
                        snapshot,
                        snapshot_option,
                        ..
                    }
                    | Cmd::Show {
                        snapshot,
                        snapshot_option,
                    },
                ) => snapshot.or(snapshot_option),
                Ok(_) => panic!("another command"),
                Err(_) => Some("refused".into()),
            }
        };
        for cmd in ["restore", "show"] {
            assert_eq!(named(&[cmd]), None);
            assert_eq!(named(&[cmd, "3fa9"]), Some("3fa9".into()));
            assert_eq!(named(&[cmd, "--snapshot", "3fa9"]), Some("3fa9".into()));
            assert_eq!(
                named(&[cmd, "3fa9", "--snapshot", "77aa"]),
                Some("refused".into())
            );
        }
    }

    #[test]
    fn the_installed_agent_is_described() {
        let c = |restore, save_every, on_pressure| launchd::AgentConfig {
            restore,
            save_every,
            on_pressure,
            backend: None,
        };
        let kitty = launchd::AgentConfig {
            backend: Some("kitty".into()),
            ..c(false, Some(60), false)
        };
        assert_eq!(describe(&kitty), "save every 60s, kitty only");
        assert_eq!(
            describe(&c(true, Some(600), true)),
            "restore at login, save every 600s and when the Mac struggles"
        );
        assert_eq!(describe(&c(false, Some(60), false)), "save every 60s");
        assert_eq!(describe(&c(true, None, false)), "restore at login");
    }

    /// The agent runs unattended all day: it never shows anything, and never
    /// brings a terminal to the front. What it does goes to its log; the one
    /// notice users see is macOS' own, when the agent is installed. Reads run
    /// every few minutes and must not take the focus; a restore starts a
    /// terminal with `open -b` and needs no `activate` either. The words
    /// looked for are spelled in pieces, so that this file does not match.
    #[test]
    fn nothing_posts_a_notification_or_steals_the_focus() {
        fn sources(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
            for p in std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()) {
                if p.is_dir() {
                    sources(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        sources(&src, &mut files);
        assert!(files.len() > 10, "{files:?}");
        let notify = [
            concat!("display ", "notification"),
            concat!("display ", "dialog"),
            concat!("display ", "alert"),
            concat!("NSUser", "Notification"),
            concat!("UNUser", "Notification"),
            concat!("terminal-", "notifier"),
        ];
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            for n in notify {
                assert!(!text.contains(n), "{}: {n}", f.display());
            }
            if f.starts_with(src.join("backend")) {
                let activate = text
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|w| w == concat!("activ", "ate"));
                assert!(!activate, "{}", f.display());
            }
        }
    }

    #[test]
    fn a_terminal_started_by_the_restore_loses_its_blank_window() {
        let store = store::scratch("replay-blank");
        let calls = Calls::default();
        let mut w = win("a", "/");
        w[0].backend = "cold".into();
        let s = snap(&boot(1, "A"), w);
        let groups = vec![(fake("cold", false, 1, false, &calls), one_window())];
        replay_with(&groups, &s, &store, (false, false)).unwrap();
        assert_eq!(
            calls.borrow().last().map(String::as_str),
            Some("cold: close blank")
        );
        // The lock is given back.
        assert!(!store.restoring());
    }

    #[test]
    fn a_startup_window_that_may_be_in_use_stays_open() {
        let mut w = win("a", "/");
        w[0].backend = "cold".into();
        let s = snap(&boot(1, "A"), w);
        let closed = |open: usize, tells_tty: bool, ps: &str, quiet: bool| {
            let store = store::scratch("replay-in-use");
            let calls = Calls::default();
            let cold = Box::new(Fake {
                name: "cold",
                running: false,
                open,
                fails: false,
                host: 7,
                tells_tty,
                meanwhile: None,
                calls: calls.clone(),
            });
            let groups: Vec<(Box<dyn Backend>, _)> = vec![(cold, one_window())];
            replay_among(&groups, &s, &store, (false, true), (ps, quiet)).unwrap();
            let last = calls.borrow().last().cloned().unwrap();
            last.strip_prefix("cold: close ").unwrap().to_string()
        };
        assert_eq!(closed(1, true, SHELLS, true), "blank");
        // Two windows: which one the terminal opened is unknown.
        assert_eq!(closed(2, true, SHELLS, true), "");
        // A job in the foreground, in the background, or run as root.
        for job in [
            "30 21 30 30 ttys000 /usr/bin/make",
            "30 21 30 21 ttys000 /usr/bin/make",
            "30 21 30 21 ?? /usr/bin/sudo",
            "30 1 30 21 ttys000 /usr/bin/make",
        ] {
            let mut ps = SHELLS.to_string();
            if job.starts_with("30 21 30 30") {
                ps = ps.replace("21 20 21 21", "21 20 21 30");
            }
            assert_eq!(closed(1, true, &format!("{ps}{job}\n"), true), "", "{job}");
        }
        // Something was typed, or no shell is found on its tty.
        assert_eq!(closed(1, true, SHELLS, false), "");
        assert_eq!(closed(1, true, "", true), "");
        // A terminal that reports no tty: only when it has a single shell.
        assert_eq!(closed(1, false, SHELLS, true), "blank");
        let two = format!("{SHELLS}31 7 31 31 ttys001 -/bin/zsh\n");
        assert_eq!(closed(1, false, &two, true), "");
    }

    /// On a real terminal device: its first prompt is not use, a key is.
    #[test]
    fn typing_in_a_window_makes_it_used() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (0, 0);
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: the descriptors and the name are written into valid
        // buffers; the other two arguments may be null.
        let (mut master, slave, name) = unsafe {
            let null = std::ptr::null_mut();
            let rc = libc::openpty(
                &mut master,
                &mut slave,
                name.as_mut_ptr(),
                null,
                null.cast(),
            );
            assert_eq!(rc, 0);
            (
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
                std::ffi::CStr::from_ptr(name.as_ptr()),
            )
        };
        let mut shell = std::process::Command::new("/bin/sh")
            .args(["-c", "echo '$ '; exec cat"])
            .stdin(slave.try_clone().unwrap())
            .stdout(slave)
            .spawn()
            .unwrap();
        let w = StartupWindow {
            id: "1".into(),
            tty: backend::short_tty(name.to_str().unwrap()).unwrap(),
            shell: shell.id() as i32,
        };
        std::thread::sleep(FIRST_PROMPT + Duration::from_millis(500));
        let before = quiet_since_it_opened(&w);
        master.write_all(b"ls\n").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let after = quiet_since_it_opened(&w);
        let _ = shell.kill();
        let _ = shell.wait();
        assert_eq!((before, after), (true, false));
        assert!(!quiet_since_it_opened(&w), "its shell is gone");
    }

    #[test]
    fn only_a_terminal_launched_or_just_opened_loses_its_single_pane_windows() {
        let secs = |s| Some(Duration::from_secs(s));
        assert!(
            closes_startup_window(false, false, secs(0)),
            "launched by it"
        );
        assert!(
            closes_startup_window(true, true, secs(2)),
            "the hook's terminal"
        );
        assert!(
            !closes_startup_window(true, true, secs(600)),
            "open for long"
        );
        assert!(!closes_startup_window(true, true, None), "age unknown");
        assert!(!closes_startup_window(true, false, secs(2)), "by hand");
    }

    /// The shell hook after a reboot: the user opens a terminal, whose first
    /// window's shell starts the agent, which restores. That blank window is
    /// closed like the default window of a terminal the restore launches;
    /// the shells of the restored panes run the hook again, and find the
    /// agent's lock taken and the boot restored.
    #[test]
    fn the_terminal_that_started_the_agent_loses_its_blank_window() {
        let store = store::scratch("replay-hook");
        let _agent = store.agent_lock("termrevive test").unwrap().unwrap();
        let calls = Calls::default();
        // An emulator that started a moment ago.
        let mut emulator = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut w = win("a", "/");
        w[0].backend = "warm".into();
        let before = snap(&boot(1, "A"), w);
        let warm = Box::new(Fake {
            name: "warm",
            running: true,
            open: 1,
            fails: false,
            host: emulator.id() as i32,
            tells_tty: true,
            meanwhile: None,
            calls: calls.clone(),
        });
        let groups: Vec<(Box<dyn Backend>, _)> = vec![(warm, one_window())];
        let result = replay_with(&groups, &before, &store, (false, true));
        let _ = emulator.kill();
        let _ = emulator.wait();
        result.unwrap();
        assert_eq!(
            *calls.borrow(),
            [
                "warm: start",
                "warm: window of 1 tab(s)",
                "warm: close blank"
            ]
        );

        // A restored pane's shell starts an agent: it exits on the lock, and
        // would find nothing left to restore anyway.
        assert!(store.agent_lock("termrevive test").unwrap().is_none());
        let new = boot(2, "B");
        let (restored, tried) = (store.restored_boot(), store.login_restore_tried());
        assert_eq!(
            auto_restore_skip(&before, &new, (restored.as_ref(), tried.as_ref())),
            Some("already restored for this boot")
        );

        // By hand, the same terminal keeps its windows.
        let calls_by_hand = Calls::default();
        let by_hand = Box::new(Fake {
            name: "warm",
            running: true,
            open: 1,
            fails: false,
            host: std::process::id() as i32,
            tells_tty: true,
            meanwhile: None,
            calls: calls_by_hand.clone(),
        });
        let groups: Vec<(Box<dyn Backend>, _)> = vec![(by_hand, one_window())];
        replay_with(&groups, &before, &store, (false, false)).unwrap();
        assert_eq!(
            calls_by_hand.borrow().last().map(String::as_str),
            Some("warm: close ")
        );
    }

    #[test]
    fn the_agent_logs_a_repeated_note_once() {
        let mut notes = Notes::new(true);
        assert!(notes.fresh("warning: x"));
        assert!(
            notes.fresh("warning: x"),
            "twice in a tick is the same tick"
        );
        notes.tick();
        assert!(!notes.fresh("warning: x"), "repeated");
        assert!(notes.fresh("skip: y"));
        notes.tick();
        notes.tick(); // a tick without it
        assert!(notes.fresh("warning: x"), "back after a pause");
    }

    #[test]
    fn the_skill_downloads_the_release_of_this_version() {
        // scripts/set-version.sh keeps this line in step with Cargo.toml at every release.
        let pinned: Vec<&str> = SKILL
            .lines()
            .filter(|l| l.starts_with("version="))
            .collect();
        assert_eq!(pinned, [format!("version={}", env!("CARGO_PKG_VERSION"))]);
    }

    /// The download of the skill, with stubs for every command that reaches
    /// out, run from a directory whose files it must not touch.
    #[test]
    fn the_skill_downloads_nothing_without_a_directory_of_its_own() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("termrevive-skill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (bin, here, tmp) = (dir.join("bin"), dir.join("here"), dir.join("tmp"));
        for d in [&bin, &here, &tmp] {
            std::fs::create_dir_all(d).unwrap();
        }
        let stub = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // `curl -fsSLO URL` writes the last part of the address.
        stub("curl", "echo \"new termrevive-x\" > \"${2##*/}\"");
        stub("grep", "echo line");
        for name in ["shasum", "gh"] {
            stub(name, "cat > /dev/null");
        }
        let snippet = SKILL.split("```sh\n").nth(1).unwrap();
        let snippet = snippet.split("```").next().unwrap();
        assert!(snippet.contains("curl") && snippet.contains("install -m 755"));
        std::fs::write(here.join("SHA256SUMS"), "mine").unwrap();
        let installed = dir.join(".local/bin/termrevive");
        let run = |shell: &str| {
            std::process::Command::new(shell)
                .args(["-c", snippet])
                .current_dir(&here)
                .env("HOME", &dir)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        for shell in ["/bin/sh", "/bin/zsh"] {
            stub("mktemp", "exit 1");
            assert!(!run(shell), "{shell}");
            assert!(!installed.exists());
            stub("mktemp", &format!("echo '{}'", tmp.display()));
            assert!(run(shell), "{shell}");
            std::fs::remove_file(&installed).unwrap();
            assert_eq!(std::fs::read_dir(&here).unwrap().count(), 1);
            let mine = std::fs::read_to_string(here.join("SHA256SUMS")).unwrap();
            assert_eq!(mine, "mine");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
