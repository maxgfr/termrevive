//! Agent CLIs (harnesses): Claude Code, Codex, Mistral Vibe, opencode, Kilo…
//! A harness recognizes its interactive CLI among the processes of a pane,
//! finds the session that process works on, and says how to resume it.
//!
//! Adding a harness: implement [`Harness`] in its own module, list it in
//! [`registry`], and cover its session lookup with fixture tests (see
//! CONTRIBUTING.md). Like terminal backends, everything else — capture,
//! pairing, rules, snapshots, restore — is shared.

pub mod claude;
pub mod codex;
pub mod sqlite;
pub mod vibe;

use crate::model::AgentSession;
use crate::procs::{self, Proc};
use std::path::PathBuf;

/// A process that may be a harness's CLI, with what lookups need.
#[derive(Debug, Clone)]
pub struct AgentProc {
    pub pid: i32,
    pub tty: String,
    pub argv: Vec<String>,
    /// Basename of `argv[0]`, without a leading `-`.
    pub name: String,
    pub cwd: Option<String>,
    /// Seconds since the epoch.
    pub started: Option<i64>,
}

impl AgentProc {
    pub fn new(p: &Proc, cwd: Option<String>) -> AgentProc {
        let argv = procs::argv(p.pid).unwrap_or_else(|| vec![p.comm.clone()]);
        AgentProc {
            pid: p.pid,
            tty: p.tty.clone(),
            name: procs::basename(&argv[0]).to_string(),
            argv,
            cwd,
            started: procs::start_time(p.pid),
        }
    }

    /// Whether `argv` has any of `words` past the program name (subcommands).
    pub fn has_arg(&self, words: &[&str]) -> bool {
        self.argv
            .iter()
            .skip(1)
            .any(|a| words.contains(&a.as_str()))
    }

    /// The directory the CLI works in: `given` on its command line (`--cd`,
    /// a project argument…) resolved against its cwd, else its cwd.
    pub fn workdir(&self, given: Option<&str>) -> Option<String> {
        match (given, self.cwd.as_deref()) {
            (Some(dir), Some(cwd)) => Some(resolve_dir(cwd, dir)),
            (Some(dir), None) if dir.starts_with('/') => Some(resolve_dir("/", dir)),
            (_, cwd) => cwd.map(String::from),
        }
    }
}

pub trait Harness {
    /// Stable id, stored in snapshots and matched by `[[rule]] match`.
    fn name(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    /// Whether `p` is this harness's interactive CLI.
    fn is_cli(&self, p: &AgentProc) -> bool;
    /// Sessions `p` may be working on, the likeliest first. `procs` is the
    /// whole process table (for registries keyed by a helper process's pid).
    fn sessions(&self, p: &AgentProc, procs: &[Proc]) -> Vec<AgentSession>;
    /// What to type in the pane's shell to resume `s`. Aliases apply.
    fn resume_command(&self, s: &AgentSession) -> String;
    /// The command that starts the CLI, put back in place of the executable's
    /// path when the session is unknown (`…/Cellar/x/1.2/bin/vibe-rs` → `vibe`),
    /// so it survives upgrades and goes through the user's aliases.
    fn command(&self) -> &'static str {
        self.name()
    }
    /// The session id the CLI was started with (`--resume <id>`…), used when
    /// `sessions` finds nothing — e.g. a session resumed but not used yet.
    fn session_in_argv(&self, _argv: &[String]) -> Option<String> {
        None
    }
    /// Session `id` if this harness has it on record. The id the CLI was
    /// started with comes before the guesses of `sessions` when they list it,
    /// or when this knows it (resumed but not used yet, so not active);
    /// otherwise it stays a last resort.
    fn known_session(&self, _id: &str) -> Option<AgentSession> {
        None
    }
}

/// The arguments of `argv` past the program name that are neither options
/// nor the values of `takes_value` options (`-C dir`; `--cd=dir` is a single
/// argument). Everything after `--` is positional.
pub fn positionals<'a>(argv: &'a [String], takes_value: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut args = argv.iter().skip(1);
    while let Some(a) = args.next() {
        if a == "--" {
            out.extend(args.map(String::as_str));
            break;
        }
        if takes_value.contains(&a.as_str()) {
            args.next();
        } else if !a.starts_with('-') {
            out.push(a.as_str());
        }
    }
    out
}

/// `dir`, from the command line (`--cd <dir>`, a project argument…), resolved
/// against the process' `cwd` the way agents record it: links resolved, as
/// the kernel reports a cwd.
pub fn resolve_dir(cwd: &str, dir: &str) -> String {
    let path = std::path::Path::new(cwd).join(dir);
    std::fs::canonicalize(&path)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// The value after the first of `flags` in `argv` (`--session X` or
/// `--session=X`).
pub fn flag_value(argv: &[String], flags: &[&str]) -> Option<String> {
    argv.iter().enumerate().skip(1).find_map(|(i, a)| {
        flags.iter().find_map(|f| {
            if a == f {
                argv.get(i + 1).filter(|v| !v.starts_with('-')).cloned()
            } else {
                a.strip_prefix(&format!("{f}=")).map(String::from)
            }
        })
    })
}

/// Every supported harness.
pub fn registry() -> Vec<Box<dyn Harness>> {
    vec![
        Box::new(claude::Claude),
        Box::new(codex::Codex::default()),
        Box::new(vibe::Vibe),
        Box::new(sqlite::opencode()),
        Box::new(sqlite::kilo()),
    ]
}

pub fn by_name(name: &str) -> Option<Box<dyn Harness>> {
    registry().into_iter().find(|h| h.name() == name)
}

pub fn display(name: &str) -> String {
    by_name(name)
        .map(|h| h.display_name().to_string())
        .unwrap_or_else(|| name.to_string())
}

/// `$VAR`, else `~/<default>`.
pub use crate::paths::env_or_home as home_dir_from;

/// `$XDG_DATA_HOME/<app>`, else `~/.local/share/<app>`.
pub fn xdg_data(app: &str) -> Option<PathBuf> {
    Some(home_dir_from("XDG_DATA_HOME", ".local/share")?.join(app))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn every_harness_reads_the_session_it_was_started_with() {
        let cases = [
            (
                "claude",
                "claude --resume 36d95b6d-afdd-4001-aade-249952af846a --verbose",
                Some("36d95b6d-afdd-4001-aade-249952af846a"),
            ),
            (
                "claude",
                "claude -r 36D95B6D-AFDD-4001-AADE-249952AF846A",
                Some("36D95B6D-AFDD-4001-AADE-249952AF846A"),
            ),
            // A search term, not an id: Claude opens its picker with it.
            ("claude", "claude --resume auth-bug", None),
            ("codex", "codex resume -c x=1 019a", Some("019a")),
            ("codex", "codex hello", None),
            ("vibe", "/x/vibe-rs --resume d75b", Some("d75b")),
            ("opencode", "opencode --session=ses_1", Some("ses_1")),
            ("kilo", "/x/libexec/kilo -s ses_2", Some("ses_2")),
            ("kilo", "kilo --session --fork", None),
        ];
        for (h, line, want) in cases {
            let got = by_name(h).unwrap().session_in_argv(&argv(line));
            assert_eq!(got.as_deref(), want, "{h}: {line}");
        }
    }

    #[test]
    fn positionals_skip_options_and_their_values() {
        let a = argv("codex -c k=v --cd x -m o3 exec --json hi -- -z");
        assert_eq!(
            positionals(&a, &["-c", "--cd", "-m"]),
            vec!["exec", "hi", "-z"]
        );
        assert!(positionals(&argv("kilo --cd=x -h"), &[]).is_empty());
    }

    #[test]
    fn a_relative_dir_is_resolved_against_the_cwd() {
        let tmp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let cwd = tmp.to_string_lossy();
        assert_eq!(resolve_dir(&cwd, "."), cwd);
        assert_eq!(resolve_dir("/w", "/abs/missing"), "/abs/missing");
        assert_eq!(resolve_dir("/w", "missing"), "/w/missing");
    }
}
