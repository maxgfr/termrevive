//! Codex CLI: sessions are served by a shared `codex app-server` daemon, not
//! by the CLI process. Under `$CODEX_HOME` (`~/.codex`), every thread being
//! written holds `thread-writer-locks/<id>.lock`, and its rollout
//! (`sessions/YYYY/MM/DD/rollout-…-<id>.jsonl`) starts with a `session_meta`
//! line carrying its `cwd`, creation time and source. A CLI process is matched
//! to the active interactive threads of its directory (`--cd`, else its cwd),
//! the one created closest to its start first.

use super::{AgentProc, Harness};
use crate::model::AgentSession;
use crate::procs::Proc;
use serde::Deserialize;
use std::cell::OnceCell;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Codex {
    /// The active threads, listed once per capture: finding them walks every
    /// day of `sessions/`, and each Codex pane asks.
    threads: OnceCell<Vec<Thread>>,
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: String,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    id: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    timestamp: String,
    /// `"cli"`, or `"vscode"` for the TUI talking to the app-server, for a
    /// conversation; `"exec"`, `"mcp"`, or `{"subagent": …}` for a review or a
    /// sub-agent a conversation spawned, which shares its cwd.
    #[serde(default)]
    source: Option<serde_json::Value>,
    /// `"user"`, `"subagent"`…
    #[serde(default)]
    thread_source: Option<String>,
    /// The client: `codex-tui`, `codex_exec`, `Codex Desktop`…
    #[serde(default)]
    originator: Option<String>,
}

impl Payload {
    /// Whether this is a conversation a user holds in the CLI: not `codex
    /// exec`, a sub-agent, a review, or a thread of the desktop app.
    fn interactive(&self) -> bool {
        let source = match &self.source {
            None => true,
            Some(serde_json::Value::String(s)) => s == "cli" || s == "vscode",
            Some(_) => false,
        };
        source
            && self.thread_source.as_deref() != Some("subagent")
            && self.originator.as_deref() != Some("Codex Desktop")
    }
}

/// A thread: id, cwd, creation time (seconds since the epoch), and whether it
/// is a conversation of the CLI.
#[derive(Debug, Clone, PartialEq)]
struct Thread {
    id: String,
    cwd: String,
    created: Option<i64>,
    interactive: bool,
}

fn home() -> Option<PathBuf> {
    super::home_dir_from("CODEX_HOME", ".codex")
}

fn active_ids(home: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.join("thread-writer-locks")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".lock")?;
            (!id.starts_with('.')).then(|| id.to_string())
        })
        .collect()
}

/// Rollout files under `sessions/`, newest day first: `.jsonl`, and the
/// `.jsonl.zst` Codex compresses old ones into.
fn rollouts(home: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<std::fs::DirEntry> = entries.flatten().collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        for e in entries {
            let p = e.path();
            // The entry's own type spares a stat per file; a link is followed.
            let is_dir = e
                .file_type()
                .is_ok_and(|t| t.is_dir() || (t.is_symlink() && p.is_dir()));
            let name = e.file_name();
            let name = name.to_string_lossy();
            if depth < 3 && is_dir {
                walk(&p, depth + 1, out);
            } else if name.ends_with(".jsonl") || name.ends_with(".jsonl.zst") {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(&home.join("sessions"), 0, &mut out);
    out
}

/// The rollout of thread `id` among `files`, a readable one first.
fn rollout_of<'a>(files: &'a [PathBuf], id: &str) -> Option<&'a PathBuf> {
    let plain = format!("-{id}.jsonl");
    let packed = format!("{plain}.zst");
    let named = |suffix: &str| {
        files.iter().find(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .ends_with(suffix)
        })
    };
    named(&plain).or_else(|| named(&packed))
}

fn read_meta(path: &Path) -> Option<Thread> {
    let file = std::fs::File::open(path).ok()?;
    let first = BufReader::new(file).lines().next()?.ok()?;
    let line: Line = serde_json::from_str(&first).ok()?;
    (line.kind == "session_meta").then(|| Thread {
        created: chrono::DateTime::parse_from_rfc3339(&line.payload.timestamp)
            .ok()
            .map(|t| t.timestamp()),
        interactive: line.payload.interactive(),
        id: line.payload.id,
        cwd: line.payload.cwd,
    })
}

/// The active conversations: a sub-agent or a review is active with the
/// conversation that spawned it, in the same directory.
fn active_threads(home: &Path) -> Vec<Thread> {
    let ids = active_ids(home);
    if ids.is_empty() {
        return Vec::new();
    }
    let files = rollouts(home);
    ids.iter()
        .filter_map(|id| rollout_of(&files, id))
        .filter_map(|p| read_meta(p))
        .filter(|t| t.interactive)
        .collect()
}

/// Options of `codex` (and `codex resume`) that take a value.
const TAKES_VALUE: &[&str] = &[
    "-c",
    "--config",
    "--enable",
    "--disable",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-C",
    "--cd",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
    "-i",
    "--image",
    "--add-dir",
    "--local-provider",
    "--remote",
    "--remote-auth-token-env",
];

/// Subcommands that are not a conversation in the TUI (`codex --help`, 0.172):
/// one-shot runs, daemons, management, and the `agents` / `cloud` browsers.
/// `resume` and `fork` are.
const NOT_INTERACTIVE: &[&str] = &[
    "agents",
    "exec",
    "e",
    "review",
    "login",
    "logout",
    "mcp",
    "mcp-server",
    "plugin",
    "app-server",
    "remote-control",
    "app",
    "completion",
    "update",
    "doctor",
    "sandbox",
    "debug",
    "apply",
    "a",
    "queue",
    "archive",
    "delete",
    "migrate-rollouts",
    "migrate-nfs-db",
    "unarchive",
    "cloud",
    "exec-server",
    "features",
    "help",
];

/// The directory `p` works in: `-C` / `--cd <dir>`, else its cwd.
fn workdir(p: &AgentProc) -> Option<String> {
    p.workdir(super::flag_value(&p.argv, &["-C", "--cd"]).as_deref())
}

/// Threads of `p`'s directory, the one created closest to `p`'s start first.
fn rank(threads: &[Thread], p: &AgentProc) -> Vec<Thread> {
    let Some(dir) = workdir(p) else {
        return Vec::new();
    };
    let mut matching: Vec<Thread> = threads.iter().filter(|t| t.cwd == dir).cloned().collect();
    matching.sort_by_key(|t| match (t.created, p.started) {
        (Some(c), Some(s)) => (c - s).abs(),
        _ => i64::MAX,
    });
    matching
}

impl Harness for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn is_cli(&self, p: &AgentProc) -> bool {
        p.name == "codex"
            && !p.has_arg(&["--help", "-h", "--version", "-V"])
            && !super::positionals(&p.argv, TAKES_VALUE)
                .first()
                .is_some_and(|a| NOT_INTERACTIVE.contains(a))
    }

    fn sessions(&self, p: &AgentProc, _procs: &[Proc]) -> Vec<AgentSession> {
        let threads = self
            .threads
            .get_or_init(|| home().map(|h| active_threads(&h)).unwrap_or_default());
        rank(threads, p)
            .into_iter()
            .map(|t| AgentSession {
                harness: self.name().into(),
                session_id: t.id,
                cwd: t.cwd,
                name: None,
            })
            .collect()
    }

    fn resume_command(&self, s: &AgentSession) -> String {
        format!("codex resume {}", crate::rules::shell_quote(&s.session_id))
    }

    /// `codex resume <id>`: the first positional argument after `resume`,
    /// skipping the values of options that take one (`-c key=value`…).
    fn session_in_argv(&self, argv: &[String]) -> Option<String> {
        match super::positionals(argv, TAKES_VALUE)[..] {
            ["resume", id, ..] => Some(id.to_string()),
            _ => None,
        }
    }

    /// A thread with a rollout, whatever its source: `codex resume` was
    /// given it.
    fn known_session(&self, id: &str) -> Option<AgentSession> {
        let files = rollouts(&home()?);
        let path = rollout_of(&files, id)?;
        // A compressed rollout is not read: its directory stays unknown.
        let cwd = read_meta(path).map(|t| t.cwd).unwrap_or_default();
        Some(AgentSession {
            harness: self.name().into(),
            session_id: id.to_string(),
            cwd,
            name: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rollout_with(home: &Path, day: &str, id: &str, meta: &str) {
        let dir = home.join("sessions").join(day);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("rollout-2026-10-25T19-27-45-{id}.jsonl")),
            format!(
                "{{\"timestamp\":\"x\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",{meta}}}}}\n{{\"type\":\"event\"}}\n"
            ),
        )
        .unwrap();
    }

    fn rollout(home: &Path, day: &str, id: &str, cwd: &str, ts: &str) {
        rollout_with(
            home,
            day,
            id,
            &format!("\"cwd\":\"{cwd}\",\"timestamp\":\"{ts}\""),
        );
    }

    fn proc(argv: &[&str], cwd: Option<&str>, started: Option<i64>) -> AgentProc {
        AgentProc {
            pid: 1,
            tty: "ttys001".into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            name: crate::procs::basename(argv[0]).to_string(),
            cwd: cwd.map(String::from),
            started,
        }
    }

    fn lock(home: &Path, id: &str) {
        std::fs::create_dir_all(home.join("thread-writer-locks")).unwrap();
        std::fs::write(home.join(format!("thread-writer-locks/{id}.lock")), "").unwrap();
    }

    #[test]
    fn matches_active_threads_by_cwd_and_start_time() {
        let home = std::env::temp_dir().join(format!("termrevive-codex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for id in ["A", "B", "C"] {
            lock(&home, id);
        }
        std::fs::write(home.join("thread-writer-locks/.coordination.lock"), "").unwrap();
        rollout(&home, "2026/10/25", "A", "/w", "2026-10-25T18:27:45.000Z");
        rollout(&home, "2026/10/25", "B", "/w", "2026-10-25T18:40:00.000Z");
        rollout(
            &home,
            "2026/10/24",
            "C",
            "/other",
            "2026-10-24T10:00:00.000Z",
        );
        rollout(&home, "2026/10/24", "D", "/w", "2026-10-24T10:00:00.000Z"); // not active

        let threads = active_threads(&home);
        assert_eq!(threads.len(), 3);
        let started = chrono::DateTime::parse_from_rfc3339("2026-10-25T18:39:50Z")
            .unwrap()
            .timestamp();
        let p = proc(&["codex", "hi"], Some("/w"), Some(started));
        assert!(Codex::default().is_cli(&p));
        let ids: Vec<String> = rank(&threads, &p).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec!["B", "A"]);
        let _ = std::fs::remove_dir_all(&home);

        // Once listed, the threads serve every pane of the capture: nothing
        // is read again, here not even with the files gone.
        let codex = Codex {
            threads: OnceCell::from(threads),
        };
        let ids: Vec<String> = codex
            .sessions(&p, &[])
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        assert_eq!(ids, vec!["B", "A"]);
    }

    #[test]
    fn sub_agents_reviews_and_exec_runs_are_not_conversations() {
        let home =
            std::env::temp_dir().join(format!("termrevive-codex-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        // Shapes of real Codex 0.172 rollouts.
        let metas = [
            (
                "cli",
                r#""source":"cli","originator":"codex-tui","thread_source":"user""#,
            ),
            (
                "tui",
                r#""source":"vscode","originator":"codex-tui","thread_source":"user""#,
            ),
            ("old", r#""timestamp":"2026-11-30T19:49:16.659Z""#),
            (
                "exec",
                r#""source":"exec","originator":"codex_exec","thread_source":"user""#,
            ),
            (
                "review",
                r#""source":{"subagent":"review"},"thread_source":"subagent""#,
            ),
            (
                "spawn",
                r#""source":{"subagent":{"thread_spawn":{"parent_thread_id":"cli","depth":1}}},"originator":"codex-tui","thread_source":"subagent""#,
            ),
            (
                "desktop",
                r#""source":"vscode","originator":"Codex Desktop""#,
            ),
        ];
        for (id, meta) in metas {
            lock(&home, id);
            rollout_with(&home, "2026/11/30", id, &format!("\"cwd\":\"/w\",{meta}"));
        }
        let mut ids: Vec<String> = active_threads(&home).into_iter().map(|t| t.id).collect();
        ids.sort();
        assert_eq!(ids, vec!["cli", "old", "tui"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_cli_started_elsewhere_with_cd_matches_that_directory() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let parent = dir.parent().unwrap().to_string_lossy().into_owned();
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let dir = dir.to_string_lossy().into_owned();
        let threads = vec![
            Thread {
                id: "there".into(),
                cwd: dir.clone(),
                created: None,
                interactive: true,
            },
            Thread {
                id: "here".into(),
                cwd: "/w".into(),
                created: None,
                interactive: true,
            },
        ];
        let ids = |argv: &[&str], cwd: &str| -> Vec<String> {
            rank(&threads, &proc(argv, Some(cwd), None))
                .into_iter()
                .map(|t| t.id)
                .collect()
        };
        assert_eq!(ids(&["codex"], "/w"), vec!["here"]);
        assert_eq!(ids(&["codex", "-C", &dir], "/w"), vec!["there"]);
        assert_eq!(ids(&["codex", &format!("--cd={dir}")], "/w"), vec!["there"]);
        assert_eq!(ids(&["codex", "--cd", &name, "hi"], &parent), vec!["there"]);
    }

    #[test]
    fn subcommands_are_not_the_cli() {
        for yes in [
            "codex",
            "codex fix the review",
            "codex resume 019a",
            "codex fork --last",
            "codex -C a",
            "codex -m o3 -c k=exec",
        ] {
            let argv: Vec<&str> = yes.split(' ').collect();
            assert!(Codex::default().is_cli(&proc(&argv, None, None)), "{yes}");
        }
        for no in [
            "codex app-server --listen",
            "codex exec hi",
            "codex e hi",
            "codex -c k=v review",
            "codex sandbox macos ls",
            "codex cloud",
            "codex archive 019a",
            "codex --version",
            "codex resume --help",
        ] {
            let argv: Vec<&str> = no.split(' ').collect();
            assert!(!Codex::default().is_cli(&proc(&argv, None, None)), "{no}");
        }
    }

    #[test]
    fn the_session_given_to_resume() {
        let id = |line: &str| {
            let argv: Vec<String> = line.split(' ').map(String::from).collect();
            Codex::default().session_in_argv(&argv)
        };
        assert_eq!(id("codex resume -c x=1 019a").as_deref(), Some("019a"));
        assert_eq!(id("codex -C /w resume 019a hi").as_deref(), Some("019a"));
        assert_eq!(id("codex resume --last"), None);
        assert_eq!(id("codex fix resume flow"), None);
    }
}
