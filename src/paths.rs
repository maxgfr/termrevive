//! Where files live: a directory named by an environment variable, else one
//! under the home directory.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The home directory: `$HOME`, else the user database's.
pub fn home() -> Option<PathBuf> {
    std::env::home_dir().filter(|h| !h.as_os_str().is_empty())
}

/// `$VAR`, else `~/<default>`. A variable set to nothing counts as unset, as
/// the XDG specification asks.
pub fn env_or_home(var: &str, default: &str) -> Option<PathBuf> {
    pick(std::env::var_os(var), home(), default)
}

/// `path` for a message, with the home directory written `~`.
pub fn tilde(path: &Path) -> String {
    shorten(path, home().as_deref())
}

fn shorten(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn pick(value: Option<OsString>, home: Option<PathBuf>, default: &str) -> Option<PathBuf> {
    match value {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => Some(home?.join(default)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_variable_counts_as_unset() {
        let home = || Some(PathBuf::from("/h"));
        assert_eq!(
            pick(Some("/x".into()), home(), ".local/state"),
            Some(PathBuf::from("/x"))
        );
        assert_eq!(
            pick(Some("".into()), home(), ".local/state"),
            Some(PathBuf::from("/h/.local/state"))
        );
        assert_eq!(
            pick(None, home(), ".config"),
            Some(PathBuf::from("/h/.config"))
        );
        assert_eq!(pick(None, None, ".config"), None);
    }

    #[test]
    fn the_home_directory_is_written_as_a_tilde() {
        let home = Some(Path::new("/Users/me"));
        assert_eq!(shorten(Path::new("/Users/me/.zshrc"), home), "~/.zshrc");
        assert_eq!(shorten(Path::new("/Users/me"), home), "~");
        assert_eq!(
            shorten(Path::new("/Users/meow/.zshrc"), home),
            "/Users/meow/.zshrc"
        );
        assert_eq!(shorten(Path::new("/etc/zshrc"), None), "/etc/zshrc");
    }
}
