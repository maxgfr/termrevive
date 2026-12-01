//! Harnesses that keep sessions in an opencode-style SQLite database: opencode
//! itself and its fork Kilo. Sessions live in `session_v2` (opencode ≥ 2) and/or
//! `session`, with the `directory` they belong to and `time_created` /
//! `time_updated` in ms. A CLI process is matched to the top-level, unarchived
//! sessions of its directory (a project argument, else its cwd) that were
//! active during its lifetime, the one created closest to its start first: two
//! TUIs in one directory each get the session they created. The database is
//! read with macOS' own `sqlite3`, read-only.

use super::{AgentProc, Harness};
use crate::model::AgentSession;
use crate::procs::Proc;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub struct SqliteHarness {
    name: &'static str,
    display: &'static str,
    bins: &'static [&'static str],
    db: fn() -> Option<PathBuf>,
    resume_flag: &'static str,
    /// Subcommands that are not the interactive TUI.
    not_tui: &'static [&'static str],
    /// Subcommands that are, and take no project directory.
    tui: &'static [&'static str],
}

pub fn opencode() -> SqliteHarness {
    SqliteHarness {
        name: "opencode",
        display: "opencode",
        bins: &["opencode"],
        db: || Some(super::xdg_data("opencode")?.join("opencode.db")),
        resume_flag: "--session",
        // `opencode --help` (2.4), and those of opencode 1.
        not_tui: &[
            "acp",
            "agent",
            "api",
            "auth",
            "debug",
            "export",
            "github",
            "import",
            "machine",
            "mcp",
            "models",
            "pair",
            "plugin",
            "reload",
            "run",
            "serve",
            "service",
            "session",
            "stats",
            "uninstall",
            "update",
            "upgrade",
            "web",
        ],
        tui: &["mini"],
    }
}

pub fn kilo() -> SqliteHarness {
    SqliteHarness {
        name: "kilo",
        display: "Kilo",
        bins: &["kilo", "kilocode"],
        db: || Some(super::xdg_data("kilo")?.join("kilo.db")),
        resume_flag: "--session",
        // `kilo --help` (7.8).
        not_tui: &[
            "acp",
            "agent",
            "auth",
            "auto",
            "cloud",
            "completion",
            "config",
            "console",
            "daemon",
            "db",
            "debug",
            "export",
            "github",
            "help",
            "import",
            "mcp",
            "models",
            "plug",
            "plugin",
            "pr",
            "profile",
            "providers",
            "remote",
            "roll-call",
            "run",
            "serve",
            "session",
            "stats",
            "uninstall",
            "upgrade",
            "worktree",
        ],
        tui: &["attach"],
    }
}

/// Options of either CLI that take a value.
const TAKES_VALUE: &[&str] = &[
    "-s",
    "--session",
    "-m",
    "--model",
    "--prompt",
    "--agent",
    "--log-level",
    "--completions",
    "--server",
    "--replay-limit",
    "--port",
    "--hostname",
    "--mdns-domain",
    "--cors",
    "--worktree",
    "--dir",
    "-p",
    "--password",
    "-u",
    "--username",
];

#[derive(Deserialize)]
struct Row {
    id: String,
    directory: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    time_created: Option<i64>,
    #[serde(default)]
    time_updated: Option<i64>,
}

#[derive(Deserialize)]
struct Column {
    tbl: String,
    col: String,
}

fn sql_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The read-only URI of `db`: `?`, `#` and `%` in the path would end it or
/// start an escape.
fn uri(db: &Path) -> String {
    let path = db
        .display()
        .to_string()
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    format!("file:{path}?mode=ro")
}

fn query(db: &Path, sql: &str) -> Option<String> {
    let out = crate::exec::output(
        Command::new("/usr/bin/sqlite3").args(["-readonly", "-json", &uri(db), sql]),
        None,
        Duration::from_secs(5),
    )
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn json<T: serde::de::DeserializeOwned>(out: Option<String>) -> Vec<T> {
    out.filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Rows of both session tables that pass `filter` (SQL, given a column test:
/// versions differ in what they have), each id once.
fn select(db: &Path, filter: impl Fn(&dyn Fn(&str) -> bool) -> String) -> Vec<Row> {
    let columns: Vec<Column> = json(query(
        db,
        "select m.name as tbl, p.name as col from sqlite_master m \
         join pragma_table_info(m.name) p \
         where m.type = 'table' and m.name in ('session_v2', 'session')",
    ));
    let selects: Vec<String> = ["session_v2", "session"]
        .iter()
        .filter_map(|t| {
            let has = |c: &str| columns.iter().any(|x| x.tbl == *t && x.col == c);
            (has("id") && has("directory")).then(|| {
                let or_null = |c: &'static str| if has(c) { c } else { "null" };
                format!(
                    "select id, directory, {} as title, {} as time_created, {} as time_updated \
                     from {t} where {}",
                    or_null("title"),
                    or_null("time_created"),
                    or_null("time_updated"),
                    filter(&has),
                )
            })
        })
        .collect();
    if selects.is_empty() {
        return Vec::new();
    }
    let rows: Vec<Row> = json(query(db, &selects.join(" union all ")));
    let mut seen = std::collections::HashSet::new();
    rows.into_iter()
        .filter(|r| seen.insert(r.id.clone()))
        .collect()
}

/// Top-level, unarchived sessions of `cwd`, ranked for a process started at
/// `started` (seconds): only those updated since, the one created closest to
/// it first.
fn sessions_in(db: &Path, cwd: &str, started: Option<i64>) -> Vec<(String, Option<String>)> {
    // A little slack: the process may report a start a few ms after the
    // session row it immediately touches.
    let since = started.map(|s| (s - 5) * 1000);
    let mut rows: Vec<Row> = select(db, |has| {
        let mut sql = format!("directory = {}", sql_str(cwd));
        if has("parent_id") {
            sql.push_str(" and parent_id is null");
        }
        if has("time_archived") {
            sql.push_str(" and time_archived is null");
        }
        if let (Some(ms), true) = (since, has("time_updated")) {
            sql.push_str(&format!(" and time_updated >= {ms}"));
        }
        sql
    })
    .into_iter()
    .filter(|r| r.directory == cwd)
    .collect();
    rows.sort_by_key(|r| {
        let distance = match (r.time_created, started) {
            (Some(c), Some(s)) => (c - s * 1000).abs(),
            _ => i64::MAX,
        };
        (distance, std::cmp::Reverse(r.time_updated))
    });
    rows.into_iter()
        .map(|r| (r.id, r.title.filter(|t| !t.is_empty())))
        .collect()
}

impl SqliteHarness {
    /// The project directory on the command line: `--dir` (`kilo attach`),
    /// else the first positional argument (`opencode <dir>`, `kilo <project>`)
    /// unless it is a subcommand of the TUI.
    fn project_dir(&self, argv: &[String]) -> Option<String> {
        super::flag_value(argv, &["--dir"]).or_else(|| {
            super::positionals(argv, TAKES_VALUE)
                .first()
                .filter(|a| !self.tui.contains(a))
                .map(|a| a.to_string())
        })
    }
}

impl Harness for SqliteHarness {
    fn name(&self) -> &'static str {
        self.name
    }

    fn display_name(&self) -> &'static str {
        self.display
    }

    fn is_cli(&self, p: &AgentProc) -> bool {
        self.bins.contains(&p.name.as_str())
            && !p.has_arg(&["--help", "-h", "--version", "-v"])
            && !super::positionals(&p.argv, TAKES_VALUE)
                .first()
                .is_some_and(|a| self.not_tui.contains(a))
    }

    fn sessions(&self, p: &AgentProc, _procs: &[Proc]) -> Vec<AgentSession> {
        let dir = p.workdir(self.project_dir(&p.argv).as_deref());
        let (Some(db), Some(dir)) = ((self.db)(), dir) else {
            return Vec::new();
        };
        if !db.exists() {
            return Vec::new();
        }
        sessions_in(&db, &dir, p.started)
            .into_iter()
            .map(|(id, title)| AgentSession {
                harness: self.name.into(),
                session_id: id,
                cwd: dir.clone(),
                name: title,
            })
            .collect()
    }

    fn session_in_argv(&self, argv: &[String]) -> Option<String> {
        super::flag_value(argv, &["--session", "-s"])
    }

    /// A session of the database, archived or not: `--session` was given it.
    fn known_session(&self, id: &str) -> Option<AgentSession> {
        let db = (self.db)().filter(|db| db.exists())?;
        let row = select(&db, |_| format!("id = {}", sql_str(id)))
            .into_iter()
            .next()?;
        Some(AgentSession {
            harness: self.name.into(),
            session_id: row.id,
            cwd: row.directory,
            name: row.title.filter(|t| !t.is_empty()),
        })
    }

    fn resume_command(&self, s: &AgentSession) -> String {
        format!(
            "{} {} {}",
            self.bins[0],
            self.resume_flag,
            crate::rules::shell_quote(&s.session_id)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_db(dir: &Path, sql: &str) -> PathBuf {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let db = dir.join("opencode.db");
        let ok = Command::new("/usr/bin/sqlite3")
            .arg(&db)
            .arg(sql)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        db
    }

    fn ids(v: Vec<(String, Option<String>)>) -> Vec<String> {
        v.into_iter().map(|(id, _)| id).collect()
    }

    #[test]
    fn reads_recent_top_level_sessions_of_the_directory() {
        let dir = std::env::temp_dir().join(format!("termrevive-sqlite-{}", std::process::id()));
        // As opencode 1 had it: no creation time, nothing archived.
        let db = make_db(
            &dir,
            "
            create table session (id text primary key, directory text, parent_id text, title text, time_updated integer);
            create table session_v2 (id text primary key, directory text, parent_id text, title text, time_updated integer);
            insert into session values ('old', '/w', null, 'old one', 1000);
            insert into session values ('child', '/w', 'v2a', 'subtask', 9000);
            insert into session_v2 values ('v2a', '/w', null, 'fix it''s bug', 5000);
            insert into session_v2 values ('v2b', '/w', null, '', 7000);
            insert into session_v2 values ('elsewhere', '/x', null, 'x', 8000);",
        );
        assert_eq!(
            sessions_in(&db, "/w", Some(7)),
            vec![
                ("v2b".to_string(), None),
                ("v2a".to_string(), Some("fix it's bug".to_string()))
            ]
        );
        assert_eq!(sessions_in(&db, "/w", None).len(), 3);
        assert!(sessions_in(&db, "/w' or '1'='1", None).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_tui_gets_the_session_it_created_and_archived_ones_are_skipped() {
        let dir =
            std::env::temp_dir().join(format!("termrevive-sqlite-rank-{}", std::process::id()));
        // As opencode 2.4 has it (both tables, copied over) and as Kilo has it
        // (`session` only).
        let db = make_db(
            &dir,
            "
            create table session_v2 (id text primary key, directory text, parent_id text, title text, time_created integer, time_updated integer, time_archived integer);
            create table session (id text primary key, directory text, parent_id text, title text, time_created integer, time_updated integer, time_archived integer);
            insert into session_v2 values ('mine', '/w', null, 'a', 100000, 150000, null);
            insert into session_v2 values ('theirs', '/w', null, 'b', 160000, 900000, null);
            insert into session_v2 values ('shelved', '/w', null, 'c', 101000, 950000, 960000);
            insert into session values ('mine', '/w', null, 'a', 100000, 150000, null);",
        );
        // Started at 99 s: its own session first, though the other was
        // updated last; the archived one not at all.
        assert_eq!(
            ids(sessions_in(&db, "/w", Some(99))),
            vec!["mine", "theirs"]
        );
        // The second TUI, started at 158 s, sees only what was active since.
        assert_eq!(ids(sessions_in(&db, "/w", Some(158))), vec!["theirs"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_with_uri_characters_opens() {
        let dir = std::env::temp_dir().join(format!(
            "termrevive-sqlite-uri-{}/a?b#c%d",
            std::process::id()
        ));
        let db = make_db(
            &dir,
            "create table session (id text, directory text); insert into session values ('s', '/w');",
        );
        assert!(uri(&db).ends_with("/a%3Fb%23c%25d/opencode.db?mode=ro"));
        assert_eq!(ids(sessions_in(&db, "/w", None)), vec!["s"]);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    fn p(argv: &[&str]) -> AgentProc {
        AgentProc {
            pid: 1,
            tty: "ttys001".into(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            name: crate::procs::basename(argv[0]).to_string(),
            cwd: Some("/w".into()),
            started: None,
        }
    }

    #[test]
    fn resume_commands_and_tui_detection() {
        let h = kilo();
        assert!(h.is_cli(&p(&[
            "/opt/homebrew/Cellar/kilo/7.8.17/libexec/kilo",
            "--prompt",
            "x"
        ])));
        assert!(h.is_cli(&p(&["kilo", "attach", "http://localhost:4096"])));
        assert!(h.is_cli(&p(&["kilo", "--model", "daemon"])));
        for no in [
            "kilo daemon",
            "kilo worktree list",
            "kilo --log-level DEBUG db",
            "kilo -v",
        ] {
            assert!(!h.is_cli(&p(&no.split(' ').collect::<Vec<_>>())), "{no}");
        }
        assert!(opencode().is_cli(&p(&["opencode", "mini"])));
        assert!(opencode().is_cli(&p(&["opencode", "config"])), "a project");
        for no in [
            "opencode serve --service",
            "opencode service",
            "opencode pair",
        ] {
            assert!(
                !opencode().is_cli(&p(&no.split(' ').collect::<Vec<_>>())),
                "{no}"
            );
        }
        let s = AgentSession {
            harness: "kilo".into(),
            session_id: "ses_1".into(),
            cwd: "/w".into(),
            name: None,
        };
        assert_eq!(h.resume_command(&s), "kilo --session ses_1");
    }

    #[test]
    fn a_project_argument_is_the_directory_matched() {
        let dir = |h: &SqliteHarness, line: &str| {
            let a = p(&line.split(' ').collect::<Vec<_>>());
            a.workdir(h.project_dir(&a.argv).as_deref())
        };
        assert_eq!(dir(&opencode(), "opencode").as_deref(), Some("/w"));
        assert_eq!(
            dir(&opencode(), "opencode -s ses_1 /x/y").as_deref(),
            Some("/x/y")
        );
        assert_eq!(dir(&opencode(), "opencode mini").as_deref(), Some("/w"));
        assert_eq!(
            dir(&kilo(), "kilo --model a/b sub").as_deref(),
            Some("/w/sub")
        );
        assert_eq!(
            dir(&kilo(), "kilo attach http://h --dir /z").as_deref(),
            Some("/z")
        );
        assert_eq!(dir(&kilo(), "kilo attach http://h").as_deref(), Some("/w"));
    }
}
