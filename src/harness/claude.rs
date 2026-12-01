//! Claude Code: every live session registers `~/.claude/sessions/<pid>.json`
//! (`$CLAUDE_CONFIG_DIR/sessions`), keyed by the CLI's own pid.

use super::{AgentProc, Harness};
use crate::model::AgentSession;
use crate::procs::Proc;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub struct Claude;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionFile {
    session_id: String,
    cwd: String,
    #[serde(default)]
    name: Option<String>,
    /// When the CLI registered, in ms since the epoch: right after it started.
    #[serde(default)]
    started_at: Option<i64>,
    /// `interactive` (the default), `bg` (a background session), or `daemon`
    /// / `daemon-worker`: the supervisor, which holds no conversation.
    #[serde(default)]
    kind: Option<String>,
}

/// A CLI that is killed leaves its entry behind, and its pid is reused sooner
/// or later: an entry written more than this long before the process started
/// belongs to a previous owner of the pid.
const STALE_SECS: i64 = 60;

fn sessions_dir() -> Option<PathBuf> {
    Some(super::home_dir_from("CLAUDE_CONFIG_DIR", ".claude")?.join("sessions"))
}

/// The entry `p` registered in `dir`.
fn registered_in(dir: &Path, p: &AgentProc) -> Option<SessionFile> {
    let bytes = std::fs::read(dir.join(format!("{}.json", p.pid))).ok()?;
    let entry: SessionFile = serde_json::from_slice(&bytes).ok()?;
    let stale = matches!(
        (entry.started_at, p.started),
        (Some(at), Some(started)) if at / 1000 + STALE_SECS < started
    );
    let daemon = entry
        .kind
        .as_deref()
        .is_some_and(|k| k.starts_with("daemon"));
    (!stale && !daemon).then_some(entry)
}

/// Whether `s` has the shape of a session id (a UUID). `--resume` also takes
/// a search term, which opens the picker: not an id.
fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn registered(p: &AgentProc) -> Option<SessionFile> {
    registered_in(&sessions_dir()?, p)
}

/// Subcommands that are not the interactive CLI. `attach` is: it opens a
/// background session in the pane.
const NOT_INTERACTIVE: &[&str] = &[
    "agents",
    "auth",
    "auto-mode",
    "doctor",
    "gateway",
    "import",
    "install",
    "logs",
    "mcp",
    "plugin",
    "plugins",
    "purge",
    "respawn",
    "rm",
    "setup-token",
    "stop",
    "kill",
    "ultrareview",
    "update",
    "upgrade",
];

/// Whether `argv` starts the interactive CLI: not `claude -p …` (print and
/// exit), `claude mcp serve`, `claude doctor`…
fn interactive(argv: &[String]) -> bool {
    let mut args = argv.iter().skip(1).peekable();
    // `node …/cli.js …`: the script is not an argument.
    args.next_if(|a| a.ends_with(".js") || a.ends_with(".mjs"));
    let args: Vec<&String> = args.collect();
    let one_shot = ["-p", "--print", "-h", "--help", "-v", "--version"];
    !args.iter().any(|a| one_shot.contains(&a.as_str()))
        && !args
            .first()
            .is_some_and(|a| NOT_INTERACTIVE.contains(&a.as_str()))
}

fn session(entry: SessionFile) -> AgentSession {
    AgentSession {
        harness: "claude".into(),
        session_id: entry.session_id,
        cwd: entry.cwd,
        name: entry.name.filter(|n| !n.is_empty()),
    }
}

impl Harness for Claude {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn is_cli(&self, p: &AgentProc) -> bool {
        interactive(&p.argv) && (p.name == "claude" || registered(p).is_some())
    }

    fn sessions(&self, p: &AgentProc, _procs: &[Proc]) -> Vec<AgentSession> {
        registered(p).map(session).into_iter().collect()
    }

    fn resume_command(&self, s: &AgentSession) -> String {
        format!(
            "claude --resume {}",
            crate::rules::shell_quote(&s.session_id)
        )
    }

    /// Only a fallback: the registry, keyed by pid, follows a `/resume` or a
    /// `--fork-session` the command line does not show.
    fn session_in_argv(&self, argv: &[String]) -> Option<String> {
        super::flag_value(argv, &["--resume", "-r", "--session-id"]).filter(|id| is_uuid(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: i32, started: Option<i64>) -> AgentProc {
        AgentProc {
            pid,
            tty: "ttys001".into(),
            argv: vec!["node".into()],
            name: "node".into(),
            cwd: None,
            started,
        }
    }

    #[test]
    fn reads_the_session_registered_for_the_pid() {
        let dir = std::env::temp_dir().join(format!("termrevive-claude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("4242.json"),
            r#"{"pid":4242,"sessionId":"abc","cwd":"/w","name":"fix-bug","status":"idle"}"#,
        )
        .unwrap();
        let s = session(registered_in(&dir, &proc(4242, Some(1_000))).unwrap());
        assert_eq!(s.session_id, "abc");
        assert_eq!(s.cwd, "/w");
        assert_eq!(s.name.as_deref(), Some("fix-bug"));
        assert_eq!(Claude.resume_command(&s), "claude --resume abc");
        assert!(registered_in(&dir, &proc(4243, None)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_shot_commands_are_not_the_cli() {
        let cli = |line: &str| {
            let argv: Vec<String> = line.split(' ').map(String::from).collect();
            Claude.is_cli(&AgentProc {
                name: crate::procs::basename(&argv[0]).to_string(),
                argv,
                ..proc(1, None)
            })
        };
        for yes in [
            "claude",
            "claude --resume abc",
            "claude -c",
            "claude attach 3f2a",
            "claude fix the mcp server",
            "/Users/me/.local/bin/claude --model opus",
        ] {
            assert!(cli(yes), "{yes}");
        }
        for no in [
            "claude -p hello",
            "claude --print --output-format json",
            "claude mcp serve",
            "claude doctor",
            "claude update",
            "claude --version",
            "codex",
        ] {
            assert!(!cli(no), "{no}");
        }
        assert!(interactive(&[
            "node".into(),
            "/x/cli.js".into(),
            "-c".into()
        ]));
        assert!(!interactive(&[
            "node".into(),
            "/x/cli.js".into(),
            "mcp".into()
        ]));
    }

    #[test]
    fn reads_the_current_registry_format_but_not_the_daemon() {
        let dir =
            std::env::temp_dir().join(format!("termrevive-claude-kind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // As Claude Code 2.1 writes it, with its key file beside it.
        std::fs::write(
            dir.join("6345.json"),
            r#"{"pid":6345,"sessionId":"36d95b6d-afdd-4001-aade-249952af846a","cwd":"/w","startedAt":1796113762330,"procStart":"Tue Dec  1 08:29:22 2026","version":"2.1.332","kind":"interactive","entrypoint":"cli","name":"redesign-home","nameSource":"auto","status":"busy"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("6345.0399bb69.key"), "secret").unwrap();
        std::fs::write(
            dir.join("6346.json"),
            r#"{"pid":6346,"sessionId":"d","cwd":"/w","kind":"daemon"}"#,
        )
        .unwrap();
        let s = session(registered_in(&dir, &proc(6345, Some(1_796_113_762))).unwrap());
        assert_eq!(
            (s.session_id.as_str(), s.name.as_deref()),
            (
                "36d95b6d-afdd-4001-aade-249952af846a",
                Some("redesign-home")
            )
        );
        assert!(registered_in(&dir, &proc(6346, None)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_older_than_the_process_is_a_reused_pid() {
        let dir =
            std::env::temp_dir().join(format!("termrevive-claude-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Registered at t = 1000 s.
        std::fs::write(
            dir.join("4242.json"),
            r#"{"pid":4242,"sessionId":"old","cwd":"/w","startedAt":1000000}"#,
        )
        .unwrap();
        // The CLI registers a moment after it starts: this is its own entry.
        assert!(registered_in(&dir, &proc(4242, Some(998))).is_some());
        // A process started an hour later only shares the pid.
        assert!(registered_in(&dir, &proc(4242, Some(4_600))).is_none());
        // Nothing to compare: the entry is trusted, as before.
        assert!(registered_in(&dir, &proc(4242, None)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
