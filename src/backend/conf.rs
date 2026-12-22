//! Line-based `key value` / `key = value` config files (Ghostty, kitty…),
//! read and edited without touching the lines termrevive does not own. The
//! files they include are followed: Ghostty's `config-file`, kitty's
//! `include`, `globinclude` and `envinclude` (with termrevive's environment,
//! which may differ from the one kitty started with). kitty's `geninclude`
//! is not: it runs a program.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Syntax {
    /// `key = value` (Ghostty).
    Equals,
    /// `key value` (kitty).
    Space,
}

fn split(line: &str, syntax: Syntax) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (k, v) = match syntax {
        Syntax::Equals => line.split_once('=')?,
        Syntax::Space => line.split_once(char::is_whitespace).unwrap_or((line, "")),
    };
    Some((k.trim(), v.trim()))
}

/// `"x"` → `x`.
fn unquote(v: &str) -> &str {
    v.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(v)
}

/// `${VAR}` and `$VAR` replaced by their value; unknown ones are left as
/// they are.
fn expand_vars(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (name, len) = if let Some(braced) = after.strip_prefix('{') {
            match braced.find('}') {
                Some(end) => (&braced[..end], end + 2),
                None => ("", 0),
            }
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], end)
        };
        match std::env::var(name).ok().filter(|_| !name.is_empty()) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[at..at + 1 + len]),
        }
        rest = &after[len..];
    }
    out.push_str(rest);
    out
}

/// The file an include directive in `from` names, if any.
fn included(value: &str, from: &Path, syntax: Syntax) -> Option<PathBuf> {
    let value = match syntax {
        // `?file`: no error if it is missing. The `?` may be inside the
        // quotes too (`"?file"`), as Ghostty 1.4.0 reads it.
        Syntax::Equals => {
            let v = unquote(value);
            unquote(v.strip_prefix('?').unwrap_or(v)).to_string()
        }
        Syntax::Space => expand_vars(value),
    };
    if value.is_empty() {
        return None;
    }
    let path = match value.strip_prefix("~/") {
        Some(rest) => crate::paths::home()?.join(rest),
        None => PathBuf::from(value),
    };
    Some(if path.is_relative() {
        from.parent()?.join(path)
    } else {
        path
    })
}

/// Every assignment of `key` in `files` and in the files they include, in the
/// order the terminal applies them, as (file, value). kitty reads an included
/// file where it is included; Ghostty reads them after every other file, in
/// the order they were named.
fn assignments(files: &[PathBuf], key: &str, syntax: Syntax) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut trail = Trail::default();
    // Every file the terminal loads first, then (Ghostty) the list of files
    // they include, walked by index as Ghostty does: an empty `config-file`
    // empties the list, and what is added after it at an index already
    // passed is never read (checked with Ghostty 1.4.0).
    let mut list: Vec<PathBuf> = Vec::new();
    let apply = |list: &mut Vec<PathBuf>, later: Vec<Later>| {
        for l in later {
            match l {
                Some(file) => list.push(file),
                None => list.clear(),
            }
        }
    };
    for file in files {
        let later = visit(file, false, key, syntax, &mut trail, &mut out);
        apply(&mut list, later);
    }
    let mut i = 0;
    while let Some(file) = list.get(i).cloned() {
        i += 1;
        let later = visit(&file, true, key, syntax, &mut trail, &mut out);
        apply(&mut list, later);
    }
    out
}

/// The files read so far. An included file is read once: Ghostty (1.4) and
/// kitty (0.39) both skip a file included again, cycle or not. A file they
/// load themselves is not among them: one that an include names is read once
/// more.
#[derive(Default)]
struct Trail {
    included: HashSet<PathBuf>,
    /// Files read, capped in case of a runaway tree.
    reads: usize,
}

/// How each terminal tells two includes apart: Ghostty by the file itself
/// (links resolved), kitty by its path once `.` and `..` are folded.
fn identity(file: &Path, syntax: Syntax) -> PathBuf {
    match syntax {
        Syntax::Equals => file.canonicalize().unwrap_or_else(|_| file.to_path_buf()),
        Syntax::Space => {
            let mut out = PathBuf::new();
            for c in file.components() {
                match c {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        out.pop();
                    }
                    c => out.push(c),
                }
            }
            out
        }
    }
}

/// A file read later (Ghostty's `config-file`); `None`: an empty one, which
/// empties the list of files to read.
type Later = Option<PathBuf>;

/// Reads `file` (`included` by another, or loaded by the terminal itself)
/// into `out`; returns the files it includes that are read later.
fn visit(
    file: &Path,
    included: bool,
    key: &str,
    syntax: Syntax,
    trail: &mut Trail,
    out: &mut Vec<(PathBuf, String)>,
) -> Vec<Later> {
    let mut later = Vec::new();
    if trail.reads >= 256 || (included && !trail.included.insert(identity(file, syntax))) {
        return later;
    }
    // A stray byte that is not UTF-8 (a comment in Latin-1) does not stop the
    // terminal from reading the rest.
    let Ok(bytes) = fs::read(file) else {
        return later;
    };
    let text = String::from_utf8_lossy(&bytes);
    trail.reads += 1;
    read_lines(&text, file, key, syntax, trail, out, &mut later);
    later
}

/// The lines of `text`, read as if they were in `file`.
fn read_lines(
    text: &str,
    file: &Path,
    key: &str,
    syntax: Syntax,
    trail: &mut Trail,
    out: &mut Vec<(PathBuf, String)>,
    later: &mut Vec<Later>,
) {
    for l in text.lines() {
        let Some((k, v)) = split(l, syntax) else {
            continue;
        };
        if k == key {
            let v = match syntax {
                Syntax::Equals => unquote(v),
                Syntax::Space => v,
            };
            out.push((file.to_path_buf(), v.to_string()));
            continue;
        }
        match (syntax, k) {
            (Syntax::Equals, "config-file") if unquote(v).is_empty() => later.push(None),
            (Syntax::Equals, "config-file") => later.extend(included(v, file, syntax).map(Some)),
            (Syntax::Space, "include") => {
                if let Some(inc) = included(v, file, syntax) {
                    later.extend(visit(&inc, true, key, syntax, trail, out));
                }
            }
            // Every file matching a pattern, in order of name.
            (Syntax::Space, "globinclude") => {
                for inc in included(v, file, syntax)
                    .map(|p| glob(&p))
                    .unwrap_or_default()
                {
                    later.extend(visit(&inc, true, key, syntax, trail, out));
                }
            }
            // The contents of every variable whose name matches, in order of
            // name, read as lines of this file.
            (Syntax::Space, "envinclude") => {
                let mut vars: Vec<(String, String)> = std::env::vars()
                    .filter(|(name, _)| wildcard(v, name))
                    .collect();
                vars.sort();
                for (_, text) in vars {
                    read_lines(&text, file, key, syntax, trail, out, later);
                }
            }
            // `geninclude` runs a program to produce its lines: doctor does
            // not run programs from a config file.
            _ => {}
        }
    }
}

/// Whether `name` matches `pattern`: `*` is any run of characters, `?` one.
fn wildcard(pattern: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', rest)) => (0..=n.len()).any(|i| go(rest, &n[i..])),
            Some(('?', rest)) => !n.is_empty() && go(rest, &n[1..]),
            Some((c, rest)) => n.first() == Some(c) && go(rest, &n[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    go(&p, &n)
}

/// The files matching `pattern`, sorted: `*` and `?` within a path segment,
/// `**` for any number of directories.
fn glob(pattern: &Path) -> Vec<PathBuf> {
    let segments: Vec<String> = pattern
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let literal = segments
        .iter()
        .take_while(|s| !s.contains(['*', '?']))
        .count();
    let root: PathBuf = segments[..literal].iter().collect();
    let mut out = Vec::new();
    walk(&root, &segments[literal..], &mut out);
    out.sort();
    out.dedup();
    out
}

fn walk(dir: &Path, pattern: &[String], out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = pattern.split_first() else {
        if dir.is_file() {
            out.push(dir.to_path_buf());
        }
        return;
    };
    if first == "**" {
        // No directory at all, or one more and `**` again.
        walk(dir, rest, out);
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        if first == "**" {
            if path.is_dir() {
                walk(&path, pattern, out);
            }
        } else if wildcard(first, &name) {
            walk(&path, rest, out);
        }
    }
}

fn line(key: &str, value: &str, syntax: Syntax) -> String {
    match syntax {
        Syntax::Equals => format!("{key} = {value}"),
        Syntax::Space => format!("{key} {value}"),
    }
}

/// Value of `key` across `files` (in load order) and the files they include,
/// the last assignment winning.
pub fn read_key(files: &[PathBuf], key: &str, syntax: Syntax) -> Option<String> {
    assignments(files, key, syntax).pop().map(|(_, v)| v)
}

/// `text` with every `key` line set to `value`, or one appended.
pub fn set_key(text: &str, key: &str, value: &str, syntax: Syntax) -> String {
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| match split(l, syntax) {
            Some((k, _)) if k == key => {
                found = true;
                line(key, value, syntax)
            }
            _ => l.to_string(),
        })
        .collect();
    if !found {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.push("# Set by termrevive, which restores windows and programs itself.".into());
        out.push(line(key, value, syntax));
    }
    out.join("\n") + "\n"
}

/// Sets `key` in the file that decides it: the one with the winning
/// assignment (an included file, maybe), else the first existing file, else a
/// new `files[0]`. Returns the file written.
pub fn write_key(files: &[PathBuf], key: &str, value: &str, syntax: Syntax) -> Result<PathBuf> {
    let target = assignments(files, key, syntax)
        .pop()
        .map(|(f, _)| f)
        .or_else(|| files.iter().find(|f| f.exists()).cloned())
        .or_else(|| files.first().cloned())
        .context("no config file location")?;
    let text = match fs::read(&target) {
        Ok(bytes) => String::from_utf8(bytes).with_context(|| {
            format!(
                "{} is not UTF-8: set `{}` in it by hand",
                target.display(),
                line(key, value, syntax)
            )
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
    };
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&target, set_key(&text, key, value, syntax))
        .with_context(|| format!("writing {}", target.display()))?;
    Ok(target)
}

/// `$XDG_CONFIG_HOME/<app>` or `~/.config/<app>`.
pub fn xdg_dir(app: &str) -> Option<PathBuf> {
    Some(crate::paths::env_or_home("XDG_CONFIG_HOME", ".config")?.join(app))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "window-save-state";

    #[test]
    fn rewrites_or_appends_equals() {
        assert_eq!(
            set_key(
                "a = 1\nwindow-save-state = always\n# window-save-state = x\n",
                KEY,
                "never",
                Syntax::Equals
            ),
            "a = 1\nwindow-save-state = never\n# window-save-state = x\n"
        );
        assert_eq!(
            set_key("a = 1\n", KEY, "never", Syntax::Equals),
            "a = 1\n\n# Set by termrevive, which restores windows and programs itself.\nwindow-save-state = never\n"
        );
        assert!(set_key("", KEY, "never", Syntax::Equals).starts_with("# Set by termrevive"));
    }

    #[test]
    fn rewrites_or_appends_space() {
        assert_eq!(
            set_key(
                "font_size 13\nallow_remote_control no\n#allow_remote_control yes\n",
                "allow_remote_control",
                "socket-only",
                Syntax::Space
            ),
            "font_size 13\nallow_remote_control socket-only\n#allow_remote_control yes\n"
        );
        assert!(
            set_key("", "listen_on", "unix:/tmp/kitty", Syntax::Space)
                .ends_with("listen_on unix:/tmp/kitty\n")
        );
    }

    #[test]
    fn follows_included_files_the_way_each_terminal_does() {
        let dir = std::env::temp_dir().join(format!("termrevive-include-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        let write = |name: &str, text: &str| fs::write(dir.join(name), text).unwrap();

        // Ghostty: an included file is read after the one including it, so
        // it wins over what follows the directive; `?` and quotes allowed.
        // The main file named again from it is read once more (checked with
        // Ghostty 1.4.0: `always`); its own includes are not.
        write(
            "config",
            "config-file = ?\"sub/theme\"\nconfig-file = ?missing\nwindow-save-state = always\n",
        );
        write(
            "sub/theme",
            "window-save-state = \"never\"\nconfig-file = ../config\n",
        );
        let files = [dir.join("config")];
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("always")
        );
        write("sub/theme", "window-save-state = \"never\"\n");
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("never")
        );
        // The fix goes where it decides: the included file.
        write("sub/theme", "window-save-state = always\n");
        assert_eq!(
            write_key(&files, KEY, "never", Syntax::Equals).unwrap(),
            dir.join("sub/theme")
        );
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("never")
        );

        // kitty: read where it is included; variables expanded.
        write(
            "kitty.conf",
            "allow_remote_control no\ninclude sub/a.conf\nlisten_on unix:/x\n",
        );
        write(
            "sub/a.conf",
            "allow_remote_control yes\nlisten_on unix:/y\ninclude ${HOME}/../nowhere.conf\n",
        );
        let files = [dir.join("kitty.conf")];
        let remote = "allow_remote_control";
        assert_eq!(
            read_key(&files, remote, Syntax::Space).as_deref(),
            Some("yes")
        );
        assert_eq!(
            read_key(&files, "listen_on", Syntax::Space).as_deref(),
            Some("unix:/x")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn follows_kittys_glob_and_environment_includes() {
        let dir = std::env::temp_dir().join(format!("termrevive-glob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("kitty.d/deep/er")).unwrap();
        let write = |name: &str, text: &str| fs::write(dir.join(name), text).unwrap();
        write(
            "kitty.conf",
            "listen_on unix:/0\nglobinclude kitty.d/**/*.conf\n",
        );
        write("kitty.d/a.conf", "listen_on unix:/a\n");
        write("kitty.d/deep/er/b.conf", "listen_on unix:/b\n");
        write("kitty.d/deep/c.txt", "listen_on unix:/c\n");
        let files = [dir.join("kitty.conf")];
        let all: Vec<String> = assignments(&files, "listen_on", Syntax::Space)
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        assert_eq!(all, ["unix:/0", "unix:/a", "unix:/b"]);
        // Included again: skipped, as kitty and Ghostty do.
        write(
            "twice.conf",
            "include kitty.d/a.conf\nlisten_on unix:/t\ninclude kitty.d/a.conf\n",
        );
        let files = [dir.join("twice.conf")];
        assert_eq!(
            read_key(&files, "listen_on", Syntax::Space).as_deref(),
            Some("unix:/t")
        );
        // kitty's glob (pathlib) matches hidden files too, in order of name.
        write("kitty.d/.hidden.conf", "listen_on unix:/h\n");
        write("hidden.conf", "globinclude kitty.d/*.conf\n");
        let files = [dir.join("hidden.conf")];
        let all: Vec<String> = assignments(&files, "listen_on", Syntax::Space)
            .into_iter()
            .map(|(_, v)| v)
            .collect();
        assert_eq!(all, ["unix:/h", "unix:/a"]);
        // An environment include: HOME is set in every test run.
        write("env.conf", "allow_remote_control no\nenvinclude HOM?\n");
        let files = [dir.join("env.conf")];
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            read_key(&files, &home, Syntax::Space).as_deref(),
            Some(""),
            "the variable's contents are read as a line"
        );
        assert!(wildcard("KITTY_CONF_*", "KITTY_CONF_X") && !wildcard("KITTY_*", "KIT"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_main_file_named_by_an_include_is_read_once_more() {
        // Checked against Ghostty 1.4.0's +show-config: `always`.
        let dir = std::env::temp_dir().join(format!("termrevive-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config"),
            "window-save-state = always\nconfig-file = a\nconfig-file = config\n",
        )
        .unwrap();
        fs::write(dir.join("a"), "window-save-state = never\n").unwrap();
        let files = [dir.join("config")];
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("always")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_optional_mark_may_be_inside_the_quotes() {
        let dir = std::env::temp_dir().join(format!("termrevive-optional-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), "window-save-state = always\n").unwrap();
        let files = [dir.join("config")];
        for line in [
            "config-file = \"?a\"",
            "config-file = ?\"a\"",
            "config-file = ?a",
        ] {
            fs::write(&files[0], format!("{line}\nwindow-save-state = never\n")).unwrap();
            assert_eq!(
                read_key(&files, KEY, Syntax::Equals).as_deref(),
                Some("always"),
                "{line}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghosttys_includes_load_after_every_default_file() {
        let dir = std::env::temp_dir().join(format!("termrevive-order-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("first"), "config-file = inc\n").unwrap();
        fs::write(dir.join("inc"), "window-save-state = never\n").unwrap();
        fs::write(dir.join("second"), "window-save-state = always\n").unwrap();
        let files = [dir.join("first"), dir.join("second")];
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("never")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_config_file_empties_ghosttys_list() {
        // Each layout checked with Ghostty 1.4.0's +show-config.
        let dir = std::env::temp_dir().join(format!("termrevive-reset-{}", std::process::id()));
        let cases = [
            ("config-file = b\nconfig-file =\n", "", None),
            (
                "config-file = a\nconfig-file =\nwindow-save-state = always\n",
                "",
                Some("always"),
            ),
            (
                "config-file = b\nconfig-file = \"\"\nconfig-file = a\n",
                "",
                Some("never"),
            ),
            // From an included file: b is dropped, and c, added at an index
            // already passed, is never read.
            (
                "config-file = a\nconfig-file = b\n",
                "config-file =\nconfig-file = c\n",
                None,
            ),
        ];
        for (config, a, want) in cases {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("config"), config).unwrap();
            let a = if a.is_empty() {
                "window-save-state = never\n"
            } else {
                a
            };
            fs::write(dir.join("a"), a).unwrap();
            fs::write(dir.join("b"), "window-save-state = always\n").unwrap();
            fs::write(dir.join("c"), "window-save-state = never\n").unwrap();
            let files = [dir.join("config")];
            assert_eq!(
                read_key(&files, KEY, Syntax::Equals).as_deref(),
                want,
                "{config:?} / {a:?}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ghostty_reads_a_repeated_config_file_once() {
        // Checked against Ghostty 1.4.0's +show-config: `always`.
        let dir = std::env::temp_dir().join(format!("termrevive-repeat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config"),
            "config-file = a\nconfig-file = b\nconfig-file = a\n",
        )
        .unwrap();
        fs::write(dir.join("a"), "window-save-state = never\n").unwrap();
        fs::write(dir.join("b"), "window-save-state = always\n").unwrap();
        let files = [dir.join("config")];
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("always")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expands_variables_like_kitty() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_vars("${HOME}/a"), format!("{home}/a"));
        assert_eq!(expand_vars("$HOME/a"), format!("{home}/a"));
        assert_eq!(
            expand_vars("${TERMREVIVE_UNSET_VAR}/a $ b"),
            "${TERMREVIVE_UNSET_VAR}/a $ b"
        );
        assert_eq!(expand_vars("${unclosed"), "${unclosed");
    }

    #[test]
    fn writes_the_deciding_file() {
        let dir = std::env::temp_dir().join(format!("termrevive-conf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let files = [dir.join("a/config"), dir.join("b/config")];
        // Nothing exists: a new first file.
        assert_eq!(
            write_key(&files, KEY, "never", Syntax::Equals).unwrap(),
            files[0]
        );
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("never")
        );
        // A later file overrides it: that one gets rewritten.
        fs::create_dir_all(files[1].parent().unwrap()).unwrap();
        fs::write(&files[1], "font-size = 13\nwindow-save-state = always\n").unwrap();
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("always")
        );
        assert_eq!(
            write_key(&files, KEY, "never", Syntax::Equals).unwrap(),
            files[1]
        );
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("never")
        );
        assert!(
            fs::read_to_string(&files[1])
                .unwrap()
                .starts_with("font-size = 13\n")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_config_that_cannot_be_read_as_text_is_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("termrevive-latin1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let files = [dir.join("config")];
        // A comment saved in Latin-1.
        let mine = b"# caf\xe9\nfont-size = 13\nwindow-save-state = always\n";
        fs::write(&files[0], mine).unwrap();
        assert_eq!(
            read_key(&files, KEY, Syntax::Equals).as_deref(),
            Some("always"),
            "the terminal reads it all the same"
        );
        let err = write_key(&files, KEY, "never", Syntax::Equals).unwrap_err();
        assert!(
            err.to_string().contains("window-save-state = never"),
            "{err}"
        );
        assert_eq!(fs::read(&files[0]).unwrap(), mine);
        let _ = fs::remove_dir_all(&dir);
    }
}
