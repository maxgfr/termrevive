//! The shell hook (`install --shell`): a marked block in the user's shell
//! startup file that starts the agent, detached, when an interactive shell
//! starts and no agent runs yet. Nothing is registered with macOS, so it shows
//! no "background item" notice; the agent starts with the first terminal
//! instead of at login. The block is the only part of the file termrevive
//! writes: installing again replaces it in place, uninstalling takes it out,
//! and everything around it stays byte for byte.

use crate::launchd::{self, AgentConfig};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const BEGIN: &str = "# >>> termrevive >>>";
pub const END: &str = "# <<< termrevive <<<";
const NOTE: &str = "# Starts the termrevive agent when a terminal opens; `termrevive uninstall` removes this block.";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shell {
    Zsh,
    Bash,
    Fish,
}

impl Shell {
    /// The shell at `path` (`$SHELL`), by its file name.
    pub fn from_path(path: &str) -> Result<Shell> {
        let name = path
            .rsplit('/')
            .next()
            .unwrap_or(path)
            .trim_start_matches('-');
        match name {
            "zsh" => Ok(Shell::Zsh),
            "bash" => Ok(Shell::Bash),
            "fish" => Ok(Shell::Fish),
            _ => bail!(
                "the shell hook supports zsh, bash and fish, not `{name}` ($SHELL is {path}); \
                 `termrevive install` sets up a LaunchAgent instead"
            ),
        }
    }

    /// The user's login shell, from `$SHELL`.
    pub fn from_env() -> Result<Shell> {
        match std::env::var("SHELL") {
            Ok(s) if !s.is_empty() => Shell::from_path(&s),
            _ => bail!("$SHELL is not set: cannot tell which startup file gets the hook"),
        }
    }
}

/// Where the startup files are: from the environment, or a test's directory.
pub struct Dirs {
    pub home: PathBuf,
    /// zsh reads its files from `$ZDOTDIR` when set.
    pub zdotdir: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME`, else `~/.config`: fish's `conf.d` is under it.
    pub config: PathBuf,
}

impl Dirs {
    pub fn from_env() -> Result<Dirs> {
        let home = crate::paths::home().context("no home directory")?;
        let config = crate::paths::env_or_home("XDG_CONFIG_HOME", ".config")
            .unwrap_or_else(|| home.join(".config"));
        let zdotdir = std::env::var_os("ZDOTDIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from);
        Ok(Dirs {
            home,
            zdotdir,
            config,
        })
    }

    fn zshrc(&self) -> PathBuf {
        self.zdotdir.as_ref().unwrap_or(&self.home).join(".zshrc")
    }

    /// A file of its own, which fish reads at every start.
    fn fish(&self) -> PathBuf {
        self.config.join("fish/conf.d/termrevive.fish")
    }

    /// What a login bash reads: the first of these that exists, and only it.
    fn bash_logins(&self) -> [PathBuf; 3] {
        [".bash_profile", ".bash_login", ".profile"].map(|f| self.home.join(f))
    }
}

/// Whether a bash startup file sources `.bashrc` (`. ~/.bashrc`, `source
/// "$HOME/.bashrc"`), outside comments.
fn sources_bashrc(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .any(|l| {
            let words: Vec<&str> = l
                .split(|c: char| c.is_whitespace() || ";&|()".contains(c))
                .filter(|w| !w.is_empty())
                .collect();
            words
                .windows(2)
                .any(|w| (w[0] == "." || w[0] == "source") && w[1].contains(".bashrc"))
        })
}

/// The files that get the hook for `shell`. bash reads `.bashrc` in
/// interactive shells, but terminals on macOS start login shells, which read
/// `.bash_profile` (or `.bash_login`, or `.profile`: the first that exists)
/// instead; both get it unless that file already sources `.bashrc`. With
/// none of them, the hook creates `.bash_profile`.
pub fn rc_files(shell: Shell, dirs: &Dirs) -> Vec<PathBuf> {
    match shell {
        Shell::Zsh => vec![dirs.zshrc()],
        Shell::Fish => vec![dirs.fish()],
        Shell::Bash => {
            let rc = dirs.home.join(".bashrc");
            match dirs.bash_logins().into_iter().find(|p| p.exists()) {
                Some(login) if fs::read_to_string(&login).is_ok_and(|t| sources_bashrc(&t)) => {
                    vec![rc]
                }
                Some(login) => vec![rc, login],
                None => vec![rc, dirs.home.join(".bash_profile")],
            }
        }
    }
}

/// Every file a hook may be in, whichever shell put it there.
pub fn candidates(dirs: &Dirs) -> Vec<(Shell, PathBuf)> {
    let mut all = vec![
        (Shell::Zsh, dirs.zshrc()),
        (Shell::Zsh, dirs.home.join(".zshrc")),
        (Shell::Bash, dirs.home.join(".bashrc")),
    ];
    all.extend(dirs.bash_logins().map(|p| (Shell::Bash, p)));
    all.push((Shell::Fish, dirs.fish()));
    let mut seen = std::collections::HashSet::new();
    all.retain(|(_, p)| seen.insert(p.clone()));
    all
}

/// `s` as one word for sh, zsh and bash: always single-quoted, so that the
/// block reads the same for every path.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `s` as one word for fish, whose single quotes take `\'` and `\\`.
fn fish_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', r"\\").replace('\'', r"\'"))
}

fn unquote(shell: Shell, s: &str) -> String {
    let s = s.trim();
    let Some(inner) = s.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) else {
        return s.to_string();
    };
    match shell {
        Shell::Fish => inner.replace(r"\'", "'").replace(r"\\", r"\"),
        _ => inner.replace(r"'\''", "'"),
    }
}

/// The arguments the hook passes: the agent's, with `--detach`.
fn hook_args(config: &AgentConfig) -> String {
    let mut args = launchd::agent_args(config);
    args.insert(1, "--detach".into());
    args.join(" ")
}

/// The block for `shell`, running `exe`. It costs one short process at each
/// shell start (the agent's lock answers at once), never prints anything and
/// never fails the shell: not interactive, over ssh (no GUI session whose
/// terminals it could drive), with `TERMREVIVE_NO_AGENT` set, or with the
/// binary gone, it does nothing. sh syntax, for whichever of zsh, bash or sh
/// (`.profile`) reads it.
pub fn block(shell: Shell, exe: &Path, config: &AgentConfig) -> String {
    let exe = exe.to_string_lossy();
    let args = hook_args(config);
    match shell {
        Shell::Fish => {
            let q = fish_quote(&exe);
            format!(
                "{BEGIN}\n{NOTE}\n\
                 if status is-interactive; and not set -q SSH_CONNECTION; and not set -q TERMREVIVE_NO_AGENT; and test -x {q}\n\
                 \x20   {q} {args} >/dev/null 2>&1\n\
                 end\n\
                 {END}\n"
            )
        }
        Shell::Zsh | Shell::Bash => {
            let q = sh_quote(&exe);
            format!(
                "{BEGIN}\n{NOTE}\n\
                 case $- in\n\
                 *i*)\n\
                 \x20   if [ -z \"${{SSH_CONNECTION-}}\" ] && [ -z \"${{TERMREVIVE_NO_AGENT-}}\" ] && [ -x {q} ]; then\n\
                 \x20       {q} {args} >/dev/null 2>&1 || true\n\
                 \x20   fi\n\
                 \x20   ;;\n\
                 esac\n\
                 {END}\n"
            )
        }
    }
}

/// The byte range of the first block in `text`, its last newline included.
/// A begin line without its end is an error: anything written then could
/// duplicate the block or cut into the user's lines.
fn span(text: &str) -> Result<Option<Range<usize>>> {
    let mut start = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let l = line.trim_end();
        match start {
            None if l == BEGIN => start = Some(at),
            Some(s) if l == END => return Ok(Some(s..at + line.len())),
            _ => {}
        }
        at += line.len();
    }
    if start.is_some() {
        bail!("a `{BEGIN}` line has no `{END}` line after it; fix the file by hand");
    }
    Ok(None)
}

/// `text` with `block` in place of its block, or appended after a blank
/// line when it has none. Extra blocks (a copy pasted twice) go.
pub fn with_block(text: &str, block: &str) -> Result<String> {
    if let Some(r) = span(text)? {
        let rest = without_block(&text[r.end..])?;
        return Ok(format!("{}{block}{rest}", &text[..r.start]));
    }
    let mut out = text.to_string();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    Ok(out + block)
}

/// `text` without its blocks. A block at the end takes the blank line
/// [`with_block`] put before it, so that the file is as it was.
pub fn without_block(text: &str) -> Result<String> {
    let mut out = text.to_string();
    while let Some(r) = span(&out)? {
        let at_end = r.end == out.len();
        out.replace_range(r.clone(), "");
        if at_end && out.ends_with("\n\n") {
            out.pop();
        }
    }
    Ok(out)
}

/// What a hook runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    pub exe: PathBuf,
    pub config: AgentConfig,
}

/// Reads back the block in `text`, if it has one.
pub fn parse(shell: Shell, text: &str) -> Option<Hook> {
    let r = span(text).ok()??;
    let line = text[r]
        .lines()
        .map(str::trim)
        .find(|l| !l.starts_with('#') && l.contains(" agent --detach"))?;
    let (exe, rest) = line.split_once(" agent --detach")?;
    // The agent's arguments, up to the redirections.
    let mut args = vec!["agent".to_string()];
    args.extend(
        rest.split_whitespace()
            .take_while(|w| !w.starts_with('>') && *w != "||")
            .map(String::from),
    );
    Some(Hook {
        exe: PathBuf::from(unquote(shell, exe)),
        config: launchd::parse_agent_args(&args)?,
    })
}

/// The file a write goes to: `path`, or, when it is a symbolic link (dotfiles
/// kept in a repository), the file it points to, so that the link stays.
fn target(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            fs::canonicalize(path).with_context(|| format!("following the link {}", path.display()))
        }
        _ => Ok(path.to_path_buf()),
    }
}

/// The text of `path`; `None` when it does not exist.
fn read(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("{} is not UTF-8; add the hook by hand", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replaces `path` with `text` through a temporary file in the same
/// directory: a shell starting meanwhile reads the old file or the new one,
/// never half of it. The file keeps its permissions.
fn write(path: &Path, text: &str) -> Result<()> {
    let mode = fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    let dir = path.parent().context("no parent directory")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.termrevive-{}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

/// Puts `block` into `path` (created if missing); whether the file changed.
pub fn install(path: &Path, block: &str) -> Result<bool> {
    let target = target(path)?;
    let text = read(&target)?.unwrap_or_default();
    let new = with_block(&text, block).with_context(|| path.display().to_string())?;
    if new == text {
        return Ok(false);
    }
    write(&target, &new)?;
    Ok(true)
}

/// Takes the hook out of `path`; whether it had one. A file left empty is
/// removed when it is the hook's own (fish's `conf.d/termrevive.fish`).
pub fn uninstall(path: &Path, own_file: bool) -> Result<bool> {
    let Ok(target) = target(path) else {
        return Ok(false);
    };
    let Ok(bytes) = fs::read(&target) else {
        return Ok(false);
    };
    if !bytes.windows(BEGIN.len()).any(|w| w == BEGIN.as_bytes()) {
        return Ok(false);
    }
    let text = String::from_utf8(bytes)
        .with_context(|| format!("{} is not UTF-8; remove the hook by hand", path.display()))?;
    let new = without_block(&text).with_context(|| path.display().to_string())?;
    if new == text {
        return Ok(false);
    }
    if own_file && new.trim().is_empty() && target == path {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    } else {
        write(&target, &new)?;
    }
    Ok(true)
}

/// Whether `path` is the file fish reads the hook from, which holds nothing else.
pub fn own_file(dirs: &Dirs, path: &Path) -> bool {
    path == dirs.fish()
}

/// The hooks installed: each file holding one, with what it runs.
pub fn installed(dirs: &Dirs) -> Vec<(Shell, PathBuf, Hook)> {
    candidates(dirs)
        .into_iter()
        .filter_map(|(shell, path)| {
            let text = read(&target(&path).ok()?).ok()??;
            let hook = parse(shell, &text)?;
            Some((shell, path, hook))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(restore: bool, save_every: Option<u64>, on_pressure: bool) -> AgentConfig {
        AgentConfig {
            restore,
            save_every,
            on_pressure,
        }
    }

    fn dirs(name: &str) -> (Dirs, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("termrevive-shell-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        (
            Dirs {
                home: root.clone(),
                zdotdir: None,
                config: root.join(".config"),
            },
            root,
        )
    }

    const EXE: &str = "/opt/homebrew/bin/termrevive";

    #[test]
    fn the_shell_comes_from_its_path() {
        assert_eq!(Shell::from_path("/bin/zsh").unwrap(), Shell::Zsh);
        assert_eq!(
            Shell::from_path("/opt/homebrew/bin/bash").unwrap(),
            Shell::Bash
        );
        assert_eq!(Shell::from_path("-fish").unwrap(), Shell::Fish);
        let err = Shell::from_path("/bin/tcsh").unwrap_err().to_string();
        assert!(
            err.contains("zsh, bash and fish") && err.contains("tcsh"),
            "{err}"
        );
    }

    #[test]
    fn the_block_runs_the_agent_detached_and_quietly() {
        let b = block(Shell::Zsh, Path::new(EXE), &config(true, Some(600), true));
        assert_eq!(
            b,
            "# >>> termrevive >>>\n\
             # Starts the termrevive agent when a terminal opens; `termrevive uninstall` removes this block.\n\
             case $- in\n\
             *i*)\n    \
             if [ -z \"${SSH_CONNECTION-}\" ] && [ -z \"${TERMREVIVE_NO_AGENT-}\" ] && [ -x '/opt/homebrew/bin/termrevive' ]; then\n        \
             '/opt/homebrew/bin/termrevive' agent --detach --restore --save-every 600 --on-pressure >/dev/null 2>&1 || true\n    \
             fi\n    \
             ;;\n\
             esac\n\
             # <<< termrevive <<<\n"
        );
        let f = block(Shell::Fish, Path::new(EXE), &config(false, Some(60), false));
        assert!(f.contains("if status is-interactive; and not set -q SSH_CONNECTION;"));
        assert!(f.contains("    '/opt/homebrew/bin/termrevive' agent --detach --save-every 60 >/dev/null 2>&1\nend\n"));
    }

    #[test]
    fn the_block_reads_back_what_it_runs() {
        for shell in [Shell::Zsh, Shell::Bash, Shell::Fish] {
            for c in [
                config(true, Some(600), true),
                config(false, Some(45), false),
                config(true, None, false),
            ] {
                for exe in [
                    EXE,
                    "/Users/me/my tools/it's/termrevive",
                    r"/a\b/termrevive",
                ] {
                    let text =
                        with_block("export A=1\n", &block(shell, Path::new(exe), &c)).unwrap();
                    assert_eq!(
                        parse(shell, &text),
                        Some(Hook {
                            exe: exe.into(),
                            config: c.clone(),
                        }),
                        "{shell:?} {exe}"
                    );
                }
            }
        }
        assert_eq!(parse(Shell::Zsh, "export A=1\n"), None);
    }

    /// The block, run by the shells themselves: quiet, and only when it should.
    #[test]
    fn shells_run_the_block_only_when_interactive_and_local() {
        let (_, root) = dirs("run");
        let fake = root.join("fake termrevive");
        let marker = root.join("ran");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\necho noise\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let b = block(Shell::Zsh, &fake, &config(true, Some(600), true));
        let rc = root.join("rc");
        fs::write(&rc, format!("set -eu\n{b}")).unwrap();
        for sh in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
            let run = |interactive: bool, env: &[(&str, &str)]| {
                let _ = fs::remove_file(&marker);
                let mut cmd = std::process::Command::new(sh);
                if interactive {
                    cmd.arg("-i");
                }
                cmd.arg("-c")
                    .arg(format!(". '{}'; echo done", rc.display()))
                    .env_remove("SSH_CONNECTION")
                    .env_remove("TERMREVIVE_NO_AGENT")
                    .env("HOME", &root)
                    .env("ZDOTDIR", &root)
                    .envs(env.iter().copied());
                let out = cmd.output().unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    "done\n",
                    "{sh}: prints nothing"
                );
                fs::read_to_string(&marker).ok()
            };
            assert_eq!(
                run(true, &[]).as_deref(),
                Some("agent --detach --restore --save-every 600 --on-pressure\n"),
                "{sh}"
            );
            assert_eq!(run(false, &[]), None, "{sh}: not interactive");
            assert_eq!(
                run(true, &[("SSH_CONNECTION", "1.2.3.4 5 6.7.8.9 22")]),
                None,
                "{sh}: ssh"
            );
            assert_eq!(
                run(true, &[("TERMREVIVE_NO_AGENT", "1")]),
                None,
                "{sh}: opted out"
            );
        }
        // The binary gone: nothing, and the shell goes on.
        fs::remove_file(&fake).unwrap();
        let out = std::process::Command::new("/bin/zsh")
            .args(["-i", "-c", &format!(". '{}'; echo done", rc.display())])
            .env("HOME", &root)
            .env("ZDOTDIR", &root)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installing_again_replaces_the_block_in_place() {
        let old = block(Shell::Zsh, Path::new(EXE), &config(true, Some(600), true));
        let new = block(Shell::Zsh, Path::new(EXE), &config(false, Some(60), false));
        let user = "# my zshrc\nexport PATH=/x:$PATH\n";

        let once = with_block(user, &old).unwrap();
        assert_eq!(
            once,
            format!("{user}\n{old}"),
            "appended after a blank line"
        );
        assert_eq!(with_block(&once, &old).unwrap(), once, "unchanged");

        // Lines added after the block by the user stay where they are.
        let edited = format!("{once}alias x=y\n");
        let replaced = with_block(&edited, &new).unwrap();
        assert_eq!(replaced, format!("{user}\n{new}alias x=y\n"));
        assert_eq!(replaced.matches(BEGIN).count(), 1);

        // No newline at the end, an empty file, a block pasted twice.
        assert_eq!(with_block("a=1", &old).unwrap(), format!("a=1\n\n{old}"));
        assert_eq!(with_block("", &old).unwrap(), old);
        let twice = format!("{old}x\n{old}");
        assert_eq!(with_block(&twice, &new).unwrap(), format!("{new}x\n"));

        // A begin line without its end: refused, nothing guessed.
        assert!(with_block(&format!("{BEGIN}\nfoo\n"), &new).is_err());
    }

    #[test]
    fn removing_the_block_leaves_the_rest_as_it_was() {
        let b = block(Shell::Bash, Path::new(EXE), &config(true, Some(600), true));
        for user in ["", "# rc\nexport A=1\n", "a=1\n\n\n"] {
            let with = with_block(user, &b).unwrap();
            assert_eq!(without_block(&with).unwrap(), user, "{user:?}");
        }
        let middle = format!("a=1\n{b}b=2\n");
        assert_eq!(without_block(&middle).unwrap(), "a=1\nb=2\n");
        assert_eq!(without_block("nothing\n").unwrap(), "nothing\n");
    }

    #[test]
    fn bash_gets_the_login_file_unless_it_sources_bashrc() {
        let (d, root) = dirs("bash");
        let rc = root.join(".bashrc");
        let profile = root.join(".bash_profile");
        assert_eq!(
            rc_files(Shell::Bash, &d),
            [rc.clone(), profile.clone()],
            "none yet"
        );
        fs::write(root.join(".profile"), "export A=1\n").unwrap();
        assert_eq!(
            rc_files(Shell::Bash, &d),
            [rc.clone(), root.join(".profile")]
        );
        fs::write(&profile, "# . ~/.bashrc\nexport B=1\n").unwrap();
        assert_eq!(
            rc_files(Shell::Bash, &d),
            [rc.clone(), profile.clone()],
            "a comment"
        );
        for sourcing in [
            "[ -f ~/.bashrc ] && . ~/.bashrc\n",
            "if [ -f \"$HOME/.bashrc\" ]; then\n  source \"$HOME/.bashrc\"\nfi\n",
            "[[ -r ~/.bashrc ]]&&. ~/.bashrc\n",
        ] {
            fs::write(&profile, sourcing).unwrap();
            assert_eq!(
                rc_files(Shell::Bash, &d),
                std::slice::from_ref(&rc),
                "{sourcing}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zsh_follows_zdotdir_and_fish_its_config_dir() {
        let (mut d, root) = dirs("zdotdir");
        assert_eq!(rc_files(Shell::Zsh, &d), [root.join(".zshrc")]);
        d.zdotdir = Some(root.join("zsh"));
        assert_eq!(rc_files(Shell::Zsh, &d), [root.join("zsh/.zshrc")]);
        assert_eq!(
            rc_files(Shell::Fish, &d),
            [root.join(".config/fish/conf.d/termrevive.fish")]
        );
        let all = candidates(&d);
        assert!(
            all.iter().any(|(_, p)| p == &root.join(".zshrc")),
            "both zshrc"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn files_are_written_through_links_keeping_their_mode() {
        let (d, root) = dirs("files");
        let b = block(Shell::Zsh, Path::new(EXE), &config(true, Some(600), true));

        // A dotfile kept elsewhere, linked from the home directory.
        let real = root.join("dotfiles/zshrc");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(&real, "export A=1\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        let link = root.join(".zshrc");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert!(install(&link, &b).unwrap());
        assert!(!install(&link, &b).unwrap(), "the same block again");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "still a link"
        );
        assert_eq!(
            fs::read_to_string(&real).unwrap(),
            format!("export A=1\n\n{b}")
        );
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let found = installed(&d);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, link);
        assert_eq!(found[0].2.config, config(true, Some(600), true));

        assert!(uninstall(&link, false).unwrap());
        assert!(!uninstall(&link, false).unwrap(), "nothing left");
        assert_eq!(fs::read_to_string(&real).unwrap(), "export A=1\n");
        assert!(installed(&d).is_empty());

        // fish's file is the hook's own: created, then removed.
        let fish = rc_files(Shell::Fish, &d).remove(0);
        assert!(
            install(
                &fish,
                &block(Shell::Fish, Path::new(EXE), &config(false, Some(60), false))
            )
            .unwrap()
        );
        assert_eq!(installed(&d)[0].0, Shell::Fish);
        assert!(uninstall(&fish, own_file(&d, &fish)).unwrap());
        assert!(!fish.exists());

        // No temporary file left behind.
        let left: Vec<_> = fs::read_dir(real.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = fs::remove_dir_all(&root);
    }
}
