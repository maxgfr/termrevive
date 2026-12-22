//! The optional LaunchAgent: one long-lived `termrevive agent`, started once at
//! login, which restores (when enabled) and then saves in a loop. A job that
//! launchd starts again every few minutes gets re-registered by macOS'
//! Background Task Management on each launch, so it stays a single process;
//! and `install` leaves an agent that is already as asked alone, since
//! registering it again shows macOS' "background item added" notice.

use crate::exec;
use crate::store;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const AGENT_LABEL: &str = "com.termrevive.agent";
/// The agents of termrevive ≤ 1.2 (`save --auto` every 2 minutes, `restore
/// --auto` at login), replaced by [`AGENT_LABEL`].
pub const LEGACY_LABELS: [&str; 2] = ["com.termrevive.save", "com.termrevive.restore"];

/// What the installed agent does.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    pub restore: bool,
    pub save_every: Option<u64>,
    /// Also save when the Mac starts struggling (see `pressure`).
    pub on_pressure: bool,
    /// The one terminal it acts on (`--backend`); `None`: every one.
    pub backend: Option<String>,
}

pub fn plist_path(label: &str) -> Result<PathBuf> {
    Ok(Launchd::open()?.plist_path(label))
}

/// launchd, and where the user's agents are.
pub struct Launchd {
    /// The `launchctl` to run.
    launchctl: PathBuf,
    agents: PathBuf,
    /// Where the agent's log goes.
    logs: PathBuf,
}

pub fn installed(label: &str) -> bool {
    plist_path(label).is_ok_and(|p| p.exists())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Variables that move termrevive's own files or an agent's session registry.
/// launchd starts the agent without the shell's environment: the ones set
/// when the agent is installed go into its plist, so that the agent and the
/// command line read and write the same places.
const ENV_OVERRIDES: [&str; 7] = [
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "VIBE_HOME",
    "KITTY_CONFIG_DIRECTORY",
];

fn env_overrides() -> Vec<(String, String)> {
    ENV_OVERRIDES
        .into_iter()
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// The plist's `EnvironmentVariables` entry; empty when there is none to set.
fn env_dict(env: &[(String, String)]) -> String {
    if env.is_empty() {
        return String::new();
    }
    let mut s = String::from("\t<key>EnvironmentVariables</key>\n\t<dict>\n");
    for (k, v) in env {
        s += &format!(
            "\t\t<key>{}</key>\n\t\t<string>{}</string>\n",
            xml_escape(k),
            xml_escape(v)
        );
    }
    s + "\t</dict>\n"
}

/// What the plist says of the binary it runs (`exe`, resolved: the file
/// itself). launchd ignores it; it makes the plist differ when the binary
/// changes behind the same path (`brew upgrade`, `cargo install`), so that
/// `install` registers the agent again: until then it runs the previous
/// binary, and macOS may refuse to launch the new one.
pub fn binary_stamp(exe: &Path) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let file = fs::metadata(exe).ok().and_then(|m| {
        let at = m
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some(format!(
            ", binary of {} bytes modified at {}",
            m.len(),
            at.as_secs()
        ))
    });
    format!("termrevive {version}{}", file.unwrap_or_default())
}

fn plist(
    label: &str,
    exe: &Path,
    args: &[&str],
    env: &[(String, String)],
    trigger: &str,
    log: &Path,
    stamp: &str,
) -> String {
    let mut argv = format!(
        "\t\t<string>{}</string>\n",
        xml_escape(&exe.display().to_string())
    );
    for a in args {
        argv += &format!("\t\t<string>{}</string>\n", xml_escape(a));
    }
    let env = env_dict(env);
    let log = xml_escape(&log.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- {stamp} -->
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
{argv}	</array>
{env}{trigger}	<key>ProcessType</key>
	<string>Background</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

impl Launchd {
    pub fn open() -> Result<Launchd> {
        Ok(Launchd {
            launchctl: "/bin/launchctl".into(),
            agents: crate::paths::home()
                .context("no home directory")?
                .join("Library/LaunchAgents"),
            logs: store::state_dir().join("logs"),
        })
    }

    fn plist_path(&self, label: &str) -> PathBuf {
        self.agents.join(format!("{label}.plist"))
    }

    fn loaded(&self, label: &str) -> bool {
        exec::status(
            Command::new(&self.launchctl).args(["print", &format!("{}/{label}", domain())]),
            exec::QUICK,
        )
        .is_ok_and(|s| s.success())
    }

    /// Unloads `label` and waits until launchd has let go of it: `bootout`
    /// returns while a running job is still stopping, and bootstrapping the same
    /// label meanwhile fails with "Bootstrap failed: 5".
    fn bootout(&self, label: &str) {
        let _ = exec::status(
            Command::new(&self.launchctl).args(["bootout", &format!("{}/{label}", domain())]),
            exec::QUICK,
        );
        for _ in 0..50 {
            if !self.loaded(label) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Writes and loads the job `label`; returns its plist, and whether it was
    /// left as it was, being up to date. When launchd refuses the new job, the
    /// previous one comes back.
    fn install_one(&self, label: &str, body: &str) -> Result<(PathBuf, bool)> {
        let path = self.plist_path(label);
        let previous = fs::read(&path).ok();
        if up_to_date(previous.as_deref(), body, || self.loaded(label)) {
            return Ok((path, true));
        }
        let was_loaded = previous.is_some() && self.loaded(label);
        fs::create_dir_all(&self.agents)?;
        self.bootout(label);
        let Err(e) = self.load(&path, body.as_bytes()) else {
            return Ok((path, false));
        };
        // Whatever launchd kept of the new job goes before the old one returns.
        self.bootout(label);
        let back = match previous {
            None => fs::remove_file(&path).or_else(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e.into()),
            }),
            Some(old) if was_loaded => self.load(&path, &old),
            Some(old) => fs::write(&path, old).map_err(Into::into),
        };
        Err(match back {
            Ok(()) => e,
            Err(back) => e.context(format!(
                "the previous {} could not be put back either ({back:#})",
                path.display()
            )),
        })
    }

    /// Writes the plist `path` and loads its job.
    fn load(&self, path: &Path, body: &[u8]) -> Result<()> {
        fs::write(path, body).with_context(|| format!("writing {}", path.display()))?;
        let out = exec::output(
            Command::new(&self.launchctl)
                .args(["bootstrap", &domain()])
                .arg(path),
            None,
            exec::QUICK,
        )?;
        if !out.status.success() {
            bail!(
                "launchctl bootstrap {} failed: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Unloads and deletes the job `label`, if its plist is there. Without one,
    /// launchd is left alone: a job is ours only through the plist under the
    /// home directory in use, and a `HOME` pointed elsewhere (a test, a sandbox)
    /// must not stop the user's real agent.
    fn remove(&self, label: &str) -> Result<Option<PathBuf>> {
        let path = self.plist_path(label);
        if !path.exists() {
            return Ok(None);
        }
        self.bootout(label);
        fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        Ok(Some(path))
    }

    /// Starts the agent's job when it is loaded but not running: an agent that
    /// found the lock taken (by one the shell hook started) exited, and launchd
    /// does not start it again by itself. Not a new registration: macOS shows
    /// nothing.
    pub fn kickstart(&self) {
        let _ = exec::status(
            Command::new(&self.launchctl)
                .args(["kickstart", &format!("{}/{AGENT_LABEL}", domain())]),
            exec::QUICK,
        );
    }

    /// Installs the agent (replacing any previous one, legacy agents included),
    /// unless it is already installed as asked.
    pub fn install(&self, config: &AgentConfig) -> Result<Installed> {
        let real = std::env::current_exe()?.canonicalize()?;
        let exe = stable_exe(&real);
        fs::create_dir_all(&self.logs)?;
        // Started once at login; restarted only if it crashes.
        let trigger = "\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n";
        let args = agent_args(config);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let body = plist(
            AGENT_LABEL,
            &exe,
            &refs,
            &env_overrides(),
            trigger,
            &self.logs.join("agent.log"),
            &binary_stamp(&real),
        );
        let (path, unchanged) = self.install_one(AGENT_LABEL, &body)?;
        // Only once this one is loaded: a refusal must not leave the user without.
        let mut removed = Vec::new();
        for label in LEGACY_LABELS {
            removed.extend(self.remove(label)?);
        }
        Ok(Installed {
            path,
            removed,
            unchanged,
        })
    }

    /// Removes the agent and any legacy agent: those whose plist is there.
    pub fn uninstall(&self) -> Result<Vec<PathBuf>> {
        let mut removed = Vec::new();
        for label in std::iter::once(AGENT_LABEL).chain(LEGACY_LABELS) {
            removed.extend(self.remove(label)?);
        }
        Ok(removed)
    }
}

/// Whether the plist on disk (`current`) is already `body` and launchd has
/// the job loaded: then there is nothing to do. Loading it again would make
/// macOS' Background Task Management register it anew, and show its
/// "background item added" notice for nothing.
fn up_to_date(current: Option<&[u8]>, body: &str, loaded: impl FnOnce() -> bool) -> bool {
    current == Some(body.as_bytes()) && loaded()
}

/// The binary path the agents run. A Homebrew keg path
/// (`<prefix>/Cellar/termrevive/<version>/bin/termrevive`) is swapped for its
/// `<prefix>/bin` link, which survives `brew upgrade`.
pub fn stable_exe(exe: &Path) -> PathBuf {
    let s = exe.to_string_lossy();
    if let Some((prefix, rest)) = s.split_once("/Cellar/")
        && let Some(name) = rest.rsplit('/').next()
    {
        let link = Path::new(prefix).join("bin").join(name);
        if link.exists() || cfg!(test) {
            return link;
        }
    }
    exe.to_path_buf()
}

/// Arguments of `termrevive agent` for `config`.
pub fn agent_args(config: &AgentConfig) -> Vec<String> {
    let mut args = vec!["agent".to_string()];
    if config.restore {
        args.push("--restore".into());
    }
    if let Some(every) = config.save_every {
        args.push("--save-every".into());
        args.push(every.to_string());
    }
    if config.on_pressure {
        args.push("--on-pressure".into());
    }
    if let Some(backend) = &config.backend {
        args.extend(["--backend".to_string(), backend.clone()]);
    }
    args
}

pub fn parse_agent_args(args: &[String]) -> Option<AgentConfig> {
    let at = args.iter().position(|a| a == "agent")?;
    let rest = &args[at + 1..];
    Some(AgentConfig {
        restore: rest.iter().any(|a| a == "--restore"),
        save_every: rest
            .iter()
            .position(|a| a == "--save-every")
            .and_then(|i| rest.get(i + 1))
            .and_then(|v| v.parse().ok()),
        // Absent from the plists of termrevive ≤ 1.4: saves on the interval only.
        on_pressure: rest.iter().any(|a| a == "--on-pressure"),
        backend: crate::harness::flag_value(args, &["--backend"]),
    })
}

/// The installed agent's configuration, read back from its plist.
pub fn agent_config() -> Option<AgentConfig> {
    let path = plist_path(AGENT_LABEL).ok().filter(|p| p.exists())?;
    let out = exec::output(
        Command::new("/usr/bin/plutil")
            .args(["-extract", "ProgramArguments", "json", "-o", "-"])
            .arg(&path),
        None,
        exec::QUICK,
    )
    .ok()?;
    let args: Vec<String> = serde_json::from_slice(&out.stdout).ok()?;
    parse_agent_args(&args)
}

/// Legacy agents still installed.
pub fn legacy_installed() -> Vec<&'static str> {
    LEGACY_LABELS.into_iter().filter(|l| installed(l)).collect()
}

/// What [`install`] did.
pub struct Installed {
    /// The agent's plist.
    pub path: PathBuf,
    /// Legacy plists removed.
    pub removed: Vec<PathBuf>,
    /// The agent was already installed as asked, and left alone.
    pub unchanged: bool,
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn plist_lists_every_argument() {
        let p = plist(
            AGENT_LABEL,
            Path::new("/bin/a&b"),
            &["save", "--auto"],
            &[],
            "",
            Path::new("/tmp/l"),
            "termrevive 0",
        );
        assert!(p.contains(
            "<string>/bin/a&amp;b</string>\n\t\t<string>save</string>\n\t\t<string>--auto</string>"
        ));
        assert!(!p.contains("EnvironmentVariables"));
    }

    #[test]
    fn agent_arguments_round_trip() {
        for config in [
            AgentConfig {
                restore: true,
                save_every: Some(600),
                on_pressure: true,
                backend: None,
            },
            AgentConfig {
                restore: true,
                save_every: Some(120),
                on_pressure: false,
                backend: None,
            },
            AgentConfig {
                restore: false,
                save_every: Some(60),
                on_pressure: true,
                backend: None,
            },
            AgentConfig {
                restore: true,
                save_every: None,
                on_pressure: false,
                backend: None,
            },
            AgentConfig {
                restore: true,
                save_every: Some(600),
                on_pressure: true,
                backend: Some("kitty".into()),
            },
        ] {
            let mut args = vec!["/opt/homebrew/bin/termrevive".to_string()];
            args.extend(agent_args(&config));
            assert_eq!(parse_agent_args(&args), Some(config));
        }
        assert_eq!(
            parse_agent_args(&["termrevive".into(), "save".into()]),
            None
        );
        // The plist of an agent installed by termrevive 1.4.
        let old: Vec<String> = [
            "/bin/termrevive",
            "agent",
            "--restore",
            "--save-every",
            "120",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            parse_agent_args(&old),
            Some(AgentConfig {
                restore: true,
                save_every: Some(120),
                on_pressure: false,
                backend: None,
            })
        );
    }

    #[test]
    fn an_agent_installed_as_asked_is_left_alone() {
        let body = "<plist/>";
        let unloaded = || false;
        assert!(up_to_date(Some(b"<plist/>"), body, || true));
        assert!(!up_to_date(Some(b"<plist/>"), body, unloaded), "not loaded");
        let never = || -> bool { panic!("launchctl is asked only when the file matches") };
        assert!(!up_to_date(Some(b"<plist>old</plist>"), body, never));
        assert!(!up_to_date(None, body, never));
    }

    /// A `launchctl` that notes how it is run and keeps the label it loads in
    /// `loaded`; it refuses a plist holding `refuse`.
    pub fn stub(dir: &Path, refuse: &str) -> Launchd {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir).unwrap();
        let launchctl = dir.join("launchctl");
        let d = dir.display();
        let script = format!(
            "#!/bin/sh\necho \"$1\" >> '{d}/calls'\ncase $1 in\n\
             print) test -e '{d}/loaded' ;;\n\
             bootout) rm -f '{d}/loaded' ;;\n\
             bootstrap)\n  if grep -q '{refuse}' \"$3\"; then echo refused >&2; exit 5; fi\n\
             \x20 cp \"$3\" '{d}/loaded' ;;\nesac\n"
        );
        fs::write(&launchctl, script).unwrap();
        fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();
        Launchd {
            launchctl,
            agents: dir.join("LaunchAgents"),
            logs: dir.join("logs"),
        }
    }

    #[test]
    fn a_job_launchd_refuses_leaves_the_previous_one_in_place() {
        let dir = std::env::temp_dir().join(format!("termrevive-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let launchd = stub(&dir, "new");
        let plist = launchd.plist_path(AGENT_LABEL);
        let refused = || {
            let e = launchd.install_one(AGENT_LABEL, "new").unwrap_err();
            assert!(format!("{e:#}").contains("refused"), "{e:#}");
        };

        // None before: none after.
        refused();
        assert!(!plist.exists());

        // One that runs is loaded again, as it was.
        assert_eq!(
            launchd.install_one(AGENT_LABEL, "old").unwrap(),
            (plist.clone(), false)
        );
        refused();
        assert_eq!(fs::read_to_string(&plist).unwrap(), "old");
        assert_eq!(fs::read_to_string(dir.join("loaded")).unwrap(), "old");

        // One that was not loaded stays so.
        fs::remove_file(dir.join("loaded")).unwrap();
        refused();
        assert_eq!(fs::read_to_string(&plist).unwrap(), "old");
        assert!(!dir.join("loaded").exists());

        // The legacy agents go once the new one is loaded, not before.
        let legacy = launchd.plist_path(LEGACY_LABELS[0]);
        fs::write(&legacy, "legacy").unwrap();
        let config = parse_agent_args(&["agent".into(), "--restore".into()]).unwrap();
        let refusing = stub(&dir, "ProgramArguments");
        assert!(refusing.install(&config).is_err());
        assert!(legacy.exists());
        let done = stub(&dir, "nothing").install(&config).unwrap();
        assert_eq!(done.removed, std::slice::from_ref(&legacy));
        assert!(!legacy.exists() && plist.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_binary_changes_the_plist() {
        let file = std::env::temp_dir().join(format!("termrevive-stamp-{}", std::process::id()));
        fs::write(&file, "v1").unwrap();
        let before = binary_stamp(&file);
        assert!(
            before.starts_with(&format!(
                "termrevive {}, binary of 2 bytes",
                env!("CARGO_PKG_VERSION")
            )),
            "{before}"
        );
        fs::write(&file, "v1.1").unwrap();
        let after = binary_stamp(&file);
        let _ = fs::remove_file(&file);
        assert_ne!(before, after);
        let body = |stamp: &str| {
            plist(
                AGENT_LABEL,
                Path::new("/bin/x"),
                &[],
                &[],
                "",
                Path::new("/l"),
                stamp,
            )
        };
        assert_ne!(body(&before), body(&after));
    }

    #[test]
    fn homebrew_kegs_resolve_to_the_bin_link() {
        assert_eq!(
            stable_exe(Path::new(
                "/opt/homebrew/Cellar/termrevive/1.0.0/bin/termrevive"
            )),
            PathBuf::from("/opt/homebrew/bin/termrevive")
        );
        assert_eq!(
            stable_exe(Path::new("/Users/me/.cargo/bin/termrevive")),
            PathBuf::from("/Users/me/.cargo/bin/termrevive")
        );
    }

    #[test]
    fn plists_are_valid() {
        let trigger = "\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n";
        let p = plist(
            AGENT_LABEL,
            Path::new("/bin/x"),
            &["agent", "--restore", "--save-every", "600", "--on-pressure"],
            &[
                (
                    "XDG_STATE_HOME".to_string(),
                    "/Users/me/a <b> & c".to_string(),
                ),
                ("CODEX_HOME".to_string(), "/Users/me/.codex2".to_string()),
            ],
            trigger,
            Path::new("/tmp/l"),
            &binary_stamp(Path::new("/bin/ls")),
        );
        assert!(p.contains(
            "\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>XDG_STATE_HOME</key>\n\t\t<string>/Users/me/a &lt;b&gt; &amp; c</string>\n"
        ));
        let file =
            std::env::temp_dir().join(format!("termrevive-test-{}.plist", std::process::id()));
        fs::write(&file, p).unwrap();
        let out = Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&file)
            .output()
            .unwrap();
        let _ = fs::remove_file(&file);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
