//! Snapshots on disk: `<state>/snapshots/<timestamp>.json`, newest also copied
//! to `<state>/latest.json`, the last one of the previous boot kept as
//! `<state>/previous-boot.json`, plus the small marker files used by auto mode.
//! Snapshots hold command lines, which can carry secrets: they are written
//! readable by their owner only.

use crate::model::{Boot, Snapshot};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const KEEP: usize = 30;
/// Beyond [`KEEP`], the fullest snapshot written within this span is kept too.
const KEEP_FULLEST_FOR: Duration = Duration::from_secs(24 * 3600);
/// A temporary file this old was left by a write that crashed: a write in
/// progress takes well under a second.
const STALE_TMP: Duration = Duration::from_secs(3600);
/// Past this size the agent's log is moved to `agent.log.1`.
const LOG_MAX: u64 = 1 << 20;

/// `$XDG_STATE_HOME/termrevive`, else `~/.local/state/termrevive`.
pub fn state_dir() -> PathBuf {
    crate::paths::env_or_home("XDG_STATE_HOME", ".local/state")
        .unwrap_or_else(|| PathBuf::from("."))
        .join("termrevive")
}

pub fn read(path: &Path) -> Result<Snapshot> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice::<Snapshot>(&bytes)
        .map(Snapshot::normalize)
        .with_context(|| format!("parsing {}", path.display()))
}

fn create_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// Writes `bytes` to `path` (mode 0600) through a temporary file, so that a
/// reader never sees half of it, and flushes it to the disk before and after
/// the rename: a forced reboot right after a save must find the new file, not
/// an empty one or none (APFS may otherwise persist the rename before the
/// data).
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    // Named after the process: a manual save and the agent's can overlap.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        full_sync(&f)
    };
    write().with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    // The rename lives in the directory. Best effort: the file itself is safe.
    if let Some(dir) = path.parent()
        && let Ok(d) = fs::File::open(dir)
    {
        let _ = full_sync(&d);
    }
    Ok(())
}

/// Creates the empty file a snapshot taken at `at` goes into and returns its
/// path: `<timestamp>.json`, or `<timestamp>-2.json` and so on when that one is
/// taken. Two saves can fall in the same second, whose name also comes back
/// when the clocks do.
fn reserve(dir: &Path, at: &DateTime<Local>) -> Result<PathBuf> {
    let stamp = at.format("%Y%m%d-%H%M%S");
    let mut n = 1;
    loop {
        let path = dir.join(match n {
            1 => format!("{stamp}.json"),
            _ => format!("{stamp}-{n}.json"),
        });
        let new = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match new {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e).with_context(|| format!("writing {}", path.display())),
        }
    }
}

/// Fewest characters of an ID shown: enough for the few snapshots kept.
const ID_LEN: usize = 4;

/// The whole ID of a snapshot, a hash of its file name (FNV-1a): it never
/// changes, whereas a position in the list would at each automatic save.
fn id(path: &Path) -> String {
    let name = path.file_stem().unwrap_or_default().as_encoded_bytes();
    let hash = name.iter().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(*b)).wrapping_mul(0x0100_0193)
    });
    format!("{hash:08x}")
}

/// The IDs of `paths`, cut to the shortest length that tells them apart.
pub fn ids(paths: &[PathBuf]) -> Vec<String> {
    let whole: Vec<String> = paths.iter().map(|p| id(p)).collect();
    let distinct = |len: usize| {
        let cut: HashSet<&str> = whole.iter().map(|i| &i[..len]).collect();
        cut.len() == whole.len()
    };
    let len = (ID_LEN..8).find(|l| distinct(*l)).unwrap_or(8);
    whole.iter().map(|i| i[..len].to_string()).collect()
}

/// What orders two snapshots written at the same instant: the time in their
/// name, then the number [`reserve`] added to it.
fn name_order(path: &Path) -> (String, u32) {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let number = stem
        .get(16..)
        .and_then(|n| Some((stem.get(..15)?.to_string(), n.parse().ok()?)));
    number.unwrap_or_else(|| (stem.into_owned(), 1))
}

/// Flushes `f` to the disk itself. On macOS `fsync` only hands the data to
/// the drive, whose cache a power loss empties; `F_FULLFSYNC` asks the drive
/// to write it out. Some file systems refuse it: then `fsync`.
fn full_sync(f: &fs::File) -> std::io::Result<()> {
    // SAFETY: the descriptor stays open for the duration of the call.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC) } == 0 {
        return Ok(());
    }
    f.sync_all()
}

/// Removes the temporary files of `dir` older than [`STALE_TMP`], left by a
/// write that crashed. A fresh one may be another process' write in progress.
fn remove_stale_tmp(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for p in entries.flatten().map(|e| e.path()) {
        let stale = p.extension().is_some_and(|x| x == "tmp")
            && fs::metadata(&p)
                .and_then(|m| m.modified())
                .is_ok_and(|at| now.duration_since(at).is_ok_and(|d| d > STALE_TMP));
        if stale {
            let _ = fs::remove_file(&p);
        }
    }
}

/// Makes `path` readable by its owner only, if it exists.
pub fn make_private(path: &Path) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

/// A snapshot read back, with its bytes as they are on disk.
pub struct Readable {
    pub snap: Snapshot,
    bytes: Vec<u8>,
    path: PathBuf,
    /// Read from `snapshots/`, as `latest.json` is missing or does not parse.
    pub fallback: bool,
}

/// Among `old`, the snapshots past [`KEEP`], the one to keep anyway: the one
/// with the most panes written within [`KEEP_FULLEST_FOR`], if it has more
/// than the snapshot just written (`panes`). A terminal that stays half
/// readable, or windows closed by a crash, would otherwise push the last
/// complete snapshot out after 30 saves. Only those old files are parsed, and
/// at most one survives each write, so the directory stays at 31.
fn fullest_recent(old: &[PathBuf], panes: usize, now: SystemTime) -> Option<&PathBuf> {
    let recent = |p: &Path| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|at| now.duration_since(at).is_ok_and(|d| d < KEEP_FULLEST_FOR))
    };
    let mut best: Option<(usize, &PathBuf)> = None;
    for p in old.iter().filter(|p| recent(p)) {
        let Ok(n) = read(p).map(|s| s.pane_count()) else {
            continue;
        };
        // Newest first: a later one only wins with strictly more panes.
        if n > panes && best.is_none_or(|(b, _)| n > b) {
            best = Some((n, p));
        }
    }
    best.map(|(_, p)| p)
}

/// The state directory: snapshots, markers, the restore lock and the logs.
pub struct Store {
    dir: PathBuf,
    /// A test's own directory, removed with the store.
    #[cfg(test)]
    scratch: bool,
}

impl Store {
    /// The user's own, [`state_dir`].
    pub fn open() -> Store {
        Store::at(state_dir())
    }

    pub fn at(dir: impl Into<PathBuf>) -> Store {
        Store {
            dir: dir.into(),
            #[cfg(test)]
            scratch: false,
        }
    }

    fn snapshots_dir(&self) -> PathBuf {
        self.dir.join("snapshots")
    }

    pub fn latest_path(&self) -> PathBuf {
        self.dir.join("latest.json")
    }

    pub fn previous_boot_path(&self) -> PathBuf {
        self.dir.join("previous-boot.json")
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join("logs/agent.log")
    }

    pub fn latest(&self) -> Result<Option<Snapshot>> {
        let p = self.latest_path();
        if p.exists() {
            read(&p).map(Some)
        } else {
            Ok(None)
        }
    }

    /// The newest snapshot that can be read: `latest.json`, or, when it is
    /// missing or does not parse (a disk that lost it, a hand edit), the
    /// newest file of `snapshots/` that does. Saves compare with it and carry
    /// unreadable terminals over from it; a damaged `latest.json` must not
    /// make them forget what was saved.
    pub fn latest_readable(&self) -> Option<Readable> {
        let parse = |bytes: Vec<u8>| {
            let snap = serde_json::from_slice::<Snapshot>(&bytes).ok()?.normalize();
            Some((bytes, snap))
        };
        let path = self.latest_path();
        if let Some((bytes, snap)) = fs::read(&path).ok().and_then(parse) {
            return Some(Readable {
                snap,
                bytes,
                path,
                fallback: false,
            });
        }
        self.list().ok()?.into_iter().find_map(|path| {
            let (bytes, snap) = fs::read(&path).ok().and_then(parse)?;
            Some(Readable {
                snap,
                bytes,
                path,
                fallback: true,
            })
        })
    }

    /// The file of the last snapshot taken before `boot`: `previous-boot.json`,
    /// or, as long as `boot` has saved nothing, the latest one.
    pub fn previous_path(&self, boot: &Boot) -> PathBuf {
        match self.latest_readable() {
            Some(l) if !l.snap.boot().same(boot) => l.path,
            _ => self.previous_boot_path(),
        }
    }

    /// The last snapshot of the boot before the one that saved last.
    pub fn previous_boot(&self) -> Result<Option<Snapshot>> {
        let p = self.previous_boot_path();
        if p.exists() {
            read(&p).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Writes `snap`, updates `latest.json` and prunes old snapshots. The
    /// first snapshot of a boot keeps the latest one of the previous boot as
    /// `previous-boot.json` before replacing it: pruning, or saves of fresh
    /// windows after a reboot, never take it away.
    pub fn write(&self, snap: &Snapshot) -> Result<PathBuf> {
        let dir = self.snapshots_dir();
        create_dir(&dir)?;
        // Directories made by termrevive ≤ 1.3.1 were readable by everyone.
        for d in [&self.dir, &dir] {
            let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o700));
            remove_stale_tmp(d, SystemTime::now());
        }
        // Read once: the bytes kept are those of the boot compared.
        if let Some(latest) = self.latest_readable()
            && !latest.snap.boot().same(&snap.boot())
        {
            atomic_write(&self.previous_boot_path(), &latest.bytes)?;
        }
        let json = serde_json::to_vec_pretty(snap)?;
        let path = reserve(&dir, &snap.taken_at)?;
        if let Err(e) = atomic_write(&path, &json) {
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        atomic_write(&self.latest_path(), &json)?;
        let all = self.list()?;
        let (kept, old) = all.split_at(all.len().min(KEEP));
        let fullest = fullest_recent(old, snap.pane_count(), SystemTime::now());
        for p in old.iter().filter(|p| Some(*p) != fullest) {
            let _ = fs::remove_file(p);
        }
        for p in kept.iter().chain(fullest) {
            if fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
                make_private(p);
            }
        }
        Ok(path)
    }

    /// How long ago `previous-boot.json` was kept: since the first save of
    /// the current boot.
    pub fn previous_boot_age(&self) -> Option<std::time::Duration> {
        let at = fs::metadata(self.previous_boot_path())
            .and_then(|m| m.modified())
            .ok()?;
        SystemTime::now().duration_since(at).ok()
    }

    /// The boot during which the user saved by hand: what is open then is
    /// what they want to keep.
    pub fn saved_by_hand(&self) -> Option<Boot> {
        self.read_boot("saved-by-hand")
    }

    pub fn mark_saved_by_hand(&self, boot: &Boot) -> Result<()> {
        self.write_boot("saved-by-hand", boot)
    }

    /// The boot whose restore at login started: it is not tried again during
    /// that boot, whether it failed or was cut short (the agent killed half
    /// way and restarted by launchd would otherwise open every window twice).
    /// The boot only counts as restored once [`Store::mark_restored`] says so.
    /// The file keeps the name it had when only a failure wrote it, so that
    /// an agent upgraded during the boot still finds it.
    pub fn login_restore_tried(&self) -> Option<Boot> {
        self.read_boot("login-restore-failed")
    }

    pub fn mark_login_restore_tried(&self, boot: &Boot) -> Result<()> {
        self.write_boot("login-restore-failed", boot)
    }

    /// A boot in a marker file: its time, then its session on a second line.
    fn read_boot(&self, name: &str) -> Option<Boot> {
        let text = fs::read_to_string(self.dir.join(name)).ok()?;
        let mut lines = text.lines();
        let time = lines.next()?.trim().parse().ok()?;
        let session = lines.next().map(str::trim).filter(|s| !s.is_empty());
        Some(Boot {
            time,
            session: session.map(String::from),
        })
    }

    fn write_boot(&self, name: &str, boot: &Boot) -> Result<()> {
        create_dir(&self.dir)?;
        let text = format!("{}\n{}\n", boot.time, boot.session.as_deref().unwrap_or(""));
        fs::write(self.dir.join(name), text)?;
        Ok(())
    }

    /// Saved snapshots, newest first. They are ordered by when they were
    /// written, not by name: names are local times, which repeat for an hour
    /// when the clocks go back.
    pub fn list(&self) -> Result<Vec<PathBuf>> {
        let Ok(entries) = fs::read_dir(self.snapshots_dir()) else {
            return Ok(Vec::new());
        };
        let mut paths: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .map(|p| {
                let at = fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                (at, p)
            })
            .collect();
        paths.sort_by_cached_key(|(at, p)| Reverse((*at, name_order(p))));
        Ok(paths.into_iter().map(|(_, p)| p).collect())
    }

    /// The file of the snapshot the user calls `name`: an ID of
    /// [`Store::list`] or the start of one, `previous`, a file name of the
    /// snapshots directory, or a path.
    pub fn find(&self, name: &Path) -> Result<PathBuf> {
        let text = name.to_string_lossy();
        if text.contains('/') {
            return Ok(name.to_path_buf());
        }
        if text == "previous" {
            let path = self.previous_path(&crate::procs::boot());
            if !path.exists() {
                bail!("no snapshot of the previous boot is kept");
            }
            return Ok(path);
        }
        let all = self.list()?;
        let stem = text.strip_suffix(".json").unwrap_or(&text);
        if let Some(p) = all
            .iter()
            .find(|p| p.file_stem().is_some_and(|s| s == stem))
        {
            return Ok(p.clone());
        }
        let wanted = text.to_ascii_lowercase();
        let found: Vec<&PathBuf> = match wanted.len() {
            ID_LEN.. => all.iter().filter(|p| id(p).starts_with(&wanted)).collect(),
            _ => Vec::new(),
        };
        match found[..] {
            [one] => Ok(one.clone()),
            [] if name.exists() => Ok(name.to_path_buf()),
            [] => bail!("no snapshot `{text}`: `termrevive list` shows the IDs"),
            _ => bail!("several snapshots start with `{text}`: `termrevive list` shows longer IDs"),
        }
    }

    /// The boot for which a restore already ran.
    pub fn restored_boot(&self) -> Option<Boot> {
        let time = fs::read_to_string(self.dir.join("restored-boot"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        // In a file of its own: agents of termrevive ≤ 1.3.1 read the first.
        let session = fs::read_to_string(self.dir.join("restored-boot-session"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Some(Boot { time, session })
    }

    pub fn mark_restored(&self, boot: &Boot) -> Result<()> {
        create_dir(&self.dir)?;
        let session = self.dir.join("restored-boot-session");
        match &boot.session {
            Some(s) => fs::write(&session, s)?,
            None => {
                let _ = fs::remove_file(&session);
            }
        }
        fs::write(self.dir.join("restored-boot"), boot.time.to_string())?;
        Ok(())
    }

    /// Moves the agent's log to `agent.log.1` once it passes 1 MB, and keeps
    /// both readable by their owner only. The log is copied, then emptied in
    /// place: launchd keeps it open for appending, so it goes on in the same
    /// file.
    pub fn rotate_log(&self) {
        let log = self.log_path();
        make_private(&log);
        if fs::metadata(&log).is_ok_and(|m| m.len() > LOG_MAX) {
            let old = log.with_extension("log.1");
            if fs::copy(&log, &old).is_ok() {
                make_private(&old);
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .open(&log)
                    .and_then(|f| f.set_len(0));
            }
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.dir.join("restoring.pid")
    }

    /// Takes the restore lock, or fails when another restore holds it.
    pub fn lock(&self) -> Result<RestoreLock> {
        create_dir(&self.dir)?;
        let path = self.lock_path();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        // An auto-save checking the lock holds it for an instant: retry briefly.
        let mut tries = 0;
        while !try_lock(&file) {
            tries += 1;
            if tries == 10 {
                bail!("another restore is running ({})", path.display());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The pid is informative; agents of termrevive ≤ 1.3.0 still read it.
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(RestoreLock(file))
    }

    /// Whether a restore is running right now.
    pub fn restoring(&self) -> bool {
        // Taking the lock proves nobody holds it; closing the file gives it back.
        fs::File::open(self.lock_path()).is_ok_and(|file| !try_lock(&file))
    }

    fn agent_lock_path(&self) -> PathBuf {
        self.dir.join("agent.lock")
    }

    /// Takes the agent lock for the life of the process, writing into it the
    /// pid and `stamp` (the binary it runs, see `launchd::binary_stamp`);
    /// `None` when another agent holds it. One agent at a time, whoever
    /// started it: launchd, or the shell hook of every terminal that opens.
    pub fn agent_lock(&self, stamp: &str) -> Result<Option<AgentLock>> {
        create_dir(&self.dir)?;
        let path = self.agent_lock_path();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        // A shell checking whether an agent runs, or `status`, holds it for
        // an instant: retry briefly. An agent holds it for good.
        for _ in 0..10 {
            if try_lock(&file) {
                file.set_len(0)?;
                write!(file, "{}\n{stamp}\n", std::process::id())?;
                return Ok(Some(AgentLock { _file: file }));
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(None)
    }

    /// The agent that holds the lock, if one runs. Its pid is only trusted
    /// while the lock is held: a pid left in the file by an agent that ended
    /// may name another process by now.
    pub fn running_agent(&self) -> Option<RunningAgent> {
        let path = self.agent_lock_path();
        let file = fs::File::open(&path).ok()?;
        if try_lock(&file) {
            return None;
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut lines = text.lines();
        Some(RunningAgent {
            // Empty for the instant between its lock and its write.
            pid: lines.next().and_then(|l| l.trim().parse().ok()),
            stamp: lines.next().unwrap_or_default().to_string(),
        })
    }
}

/// What the agent holding the lock wrote into it.
#[derive(Debug, PartialEq)]
pub struct RunningAgent {
    pub pid: Option<i32>,
    pub stamp: String,
}

/// Held by the agent for its whole life (see [`Store::agent_lock`]); the
/// kernel releases it when the process ends, however it ends.
pub struct AgentLock {
    _file: fs::File,
}

/// Held while a restore runs, so auto-save does not record a half-built layout
/// and two restores never run at once. It is an advisory lock (`flock`) on
/// `restoring.pid`: the kernel releases it when the process ends, however it
/// ends, so an interrupted restore cannot leave it behind.
pub struct RestoreLock(fs::File);

fn try_lock(file: &fs::File) -> bool {
    // SAFETY: the descriptor stays open for the duration of the call.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

impl Drop for RestoreLock {
    fn drop(&mut self) {
        // Emptied, not removed: unlinking a lock file would let another
        // process lock a new file of the same name while this one is held.
        let _ = self.0.set_len(0);
    }
}

/// A store in a new directory of its own, for tests.
#[cfg(test)]
pub fn scratch(name: &str) -> Store {
    let dir = std::env::temp_dir().join(format!("termrevive-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    Store { dir, scratch: true }
}

#[cfg(test)]
impl Drop for Store {
    fn drop(&mut self) {
        if self.scratch {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// A snapshot with nothing in it, for tests.
#[cfg(test)]
pub fn empty_snapshot(boot: &Boot) -> Snapshot {
    Snapshot {
        version: crate::model::SNAPSHOT_VERSION,
        taken_at: chrono::Local::now(),
        boot_time: boot.time,
        boot_session: boot.session.clone(),
        backend: String::new(),
        windows: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boot(time: i64, session: &str) -> Boot {
        Boot {
            time,
            session: Some(session.into()),
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Empty files called `names`, as snapshots of `store`.
    fn files(store: &Store, names: &[&str]) {
        fs::create_dir_all(store.snapshots_dir()).unwrap();
        for n in names {
            fs::write(store.snapshots_dir().join(format!("{n}.json")), "").unwrap();
        }
    }

    #[test]
    fn a_snapshot_keeps_its_id_when_others_come_and_go() {
        let store = scratch("ids");
        files(&store, &["20261222-191111", "20261222-190411"]);
        let ids = |store: &Store| {
            let all = store.list().unwrap();
            let ids = super::ids(&all);
            all.into_iter().zip(ids).collect::<Vec<_>>()
        };
        let before = ids(&store);
        assert_eq!(before.len(), 2);
        for (path, id) in &before {
            assert_eq!(id.len(), ID_LEN);
            assert_eq!(store.find(Path::new(id)).unwrap(), *path);
            assert_eq!(store.find(Path::new(&id.to_uppercase())).unwrap(), *path);
        }
        let (kept, removed) = (before[0].clone(), before[1].clone());
        fs::remove_file(&removed.0).unwrap();
        files(&store, &["20261222-200615", "20261222-200615-2"]);
        assert!(ids(&store).contains(&kept));
        let err = store.find(Path::new(&removed.1)).unwrap_err().to_string();
        assert!(err.contains("termrevive list"), "{err}");
    }

    #[test]
    fn ids_that_start_alike_are_shown_longer_and_never_guessed() {
        // Two names whose hashes share their first characters.
        let mut seen = std::collections::HashMap::new();
        let (a, b) = (0..)
            .find_map(|n| {
                let name = format!("20261222-{n:06}");
                let start = id(Path::new(&name))[..ID_LEN].to_string();
                seen.insert(start, name.clone()).map(|other| (other, name))
            })
            .unwrap();
        let store = scratch("ids-alike");
        files(&store, &[&a, &b]);
        let all = store.list().unwrap();
        let ids = super::ids(&all);
        assert!(ids[0].len() > ID_LEN && ids[0] != ids[1], "{ids:?}");
        for (path, id) in all.iter().zip(&ids) {
            assert_eq!(store.find(Path::new(id)).unwrap(), *path);
        }
        let err = store.find(Path::new(&ids[0][..ID_LEN])).unwrap_err();
        assert!(err.to_string().contains("several"), "{err}");
    }

    #[test]
    fn a_snapshot_is_found_by_name_path_or_previous() {
        let store = scratch("find");
        files(&store, &["20261222-191111"]);
        let file = store.snapshots_dir().join("20261222-191111.json");
        for name in ["20261222-191111", "20261222-191111.json"] {
            assert_eq!(store.find(Path::new(name)).unwrap(), file);
        }
        assert_eq!(store.find(&file).unwrap(), file);
        // A file of the current directory, as `--snapshot` always took.
        let here = Path::new("Cargo.toml");
        assert_eq!(store.find(here).unwrap(), here);
        // Too short to mean one snapshot.
        assert!(store.find(Path::new("")).is_err());
        assert!(store.find(Path::new(&id(&file)[..3])).is_err());

        assert!(store.find(Path::new("previous")).is_err());
        fs::write(store.previous_boot_path(), "").unwrap();
        assert_eq!(
            store.find(Path::new("previous")).unwrap(),
            store.previous_boot_path()
        );
    }

    #[test]
    fn restore_lock_is_exclusive_and_ends_with_its_holder() {
        let store = scratch("lock");
        assert!(!store.restoring(), "no lock file yet");

        // What an interrupted restore of termrevive ≤ 1.3.0 leaves behind: a
        // file naming a pid that is alive (here, ours). It is not a lock.
        fs::create_dir_all(&store.dir).unwrap();
        fs::write(store.lock_path(), std::process::id().to_string()).unwrap();
        assert!(!store.restoring());

        let lock = store.lock().unwrap();
        assert!(store.restoring());
        assert!(store.lock().is_err(), "a second restore is refused");
        drop(lock);
        assert!(!store.restoring());
        assert!(store.lock().is_ok());
    }

    #[test]
    fn one_agent_at_a_time() {
        let store = scratch("agent-lock");
        assert_eq!(store.running_agent(), None, "no lock file yet");
        let lock = store.agent_lock("termrevive 9").unwrap().unwrap();
        assert_eq!(
            store.running_agent(),
            Some(RunningAgent {
                pid: Some(std::process::id() as i32),
                stamp: "termrevive 9".into(),
            })
        );
        assert!(
            store.agent_lock("termrevive 9").unwrap().is_none(),
            "a second agent exits"
        );
        assert_eq!(mode(&store.agent_lock_path()), 0o600);
        drop(lock);
        // The pid stays in the file, but nobody holds the lock any more.
        assert_eq!(store.running_agent(), None);
        assert!(store.agent_lock("termrevive 10").unwrap().is_some());
    }

    #[test]
    fn the_last_snapshot_of_the_previous_boot_is_kept() {
        let store = scratch("previous-boot");
        let mut before = empty_snapshot(&boot(1, "A"));
        before.taken_at -= chrono::Duration::days(1);
        store.write(&before).unwrap();
        store.write(&empty_snapshot(&boot(1, "A"))).unwrap();
        assert!(store.previous_boot().unwrap().is_none(), "same boot");

        // After the reboot: more saves than are kept.
        for i in 0..KEEP + 5 {
            let mut s = empty_snapshot(&boot(2, "B"));
            s.taken_at += chrono::Duration::seconds(i as i64);
            store.write(&s).unwrap();
        }
        let kept = store.previous_boot().unwrap().unwrap();
        assert_eq!(kept.boot(), boot(1, "A"));
        assert_eq!(store.list().unwrap().len(), KEEP);
        assert_eq!(store.latest().unwrap().unwrap().boot(), boot(2, "B"));
        for p in [
            store.latest_path(),
            store.previous_boot_path(),
            store.list().unwrap()[0].clone(),
        ] {
            assert_eq!(mode(&p), 0o600, "{}", p.display());
        }
        assert_eq!(mode(&store.dir), 0o700);
        assert!(store.previous_boot_age().unwrap() < Duration::from_secs(60));
    }

    fn set_mtime(p: &Path, at: SystemTime) {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    #[test]
    fn writes_leave_no_temporary_file_and_clear_stale_ones() {
        let store = scratch("tmp");
        let dir = store.snapshots_dir();
        fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        let crashed = dir.join("20260101-000000.json.123.tmp");
        let crashed_latest = store.dir.join("latest.json.123.tmp");
        let in_progress = store.dir.join("latest.json.456.tmp");
        for p in [&crashed, &crashed_latest, &in_progress] {
            fs::write(p, "{").unwrap();
        }
        for p in [&crashed, &crashed_latest] {
            set_mtime(p, now - Duration::from_secs(2 * 3600));
        }
        store.write(&empty_snapshot(&boot(1, "A"))).unwrap();
        assert!(!crashed.exists() && !crashed_latest.exists());
        assert!(in_progress.exists(), "another writer's, still fresh");
        let tmp: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
            .collect();
        assert!(tmp.is_empty(), "{tmp:?}");
        assert!(store.latest().unwrap().is_some());
    }

    #[test]
    fn a_damaged_latest_falls_back_to_the_newest_readable_snapshot() {
        let store = scratch("damaged");
        assert!(store.latest_readable().is_none(), "nothing saved yet");
        let mut before = empty_snapshot(&boot(1, "A"));
        before.taken_at -= chrono::Duration::days(1);
        let written = store.write(&before).unwrap();
        // A newer file that does not parse either.
        let newer = store.snapshots_dir().join("29991231-000000.json");
        fs::write(&newer, "garbage").unwrap();
        fs::write(store.latest_path(), "{ not json").unwrap();

        let r = store.latest_readable().unwrap();
        assert!(r.fallback);
        assert_eq!(r.snap.boot(), boot(1, "A"));
        assert_eq!(r.bytes, fs::read(&written).unwrap());

        // The first save after the reboot still keeps the previous boot.
        store.write(&empty_snapshot(&boot(2, "B"))).unwrap();
        assert_eq!(store.previous_boot().unwrap().unwrap().boot(), boot(1, "A"));
        let r = store.latest_readable().unwrap();
        assert!(!r.fallback, "latest.json was written anew");
        assert_eq!(r.snap.boot(), boot(2, "B"));
    }

    fn with_panes(boot: &Boot, n: usize) -> Snapshot {
        use crate::model::{Pane, Tab, Window};
        let pane = Pane {
            title: String::new(),
            cwd: "/".into(),
            program: None,
        };
        Snapshot {
            windows: vec![Window {
                backend: "ghostty".into(),
                orphans: false,
                tabs: vec![Tab {
                    title: String::new(),
                    selected: true,
                    panes: vec![pane; n],
                }],
            }],
            ..empty_snapshot(boot)
        }
    }

    #[test]
    fn degraded_saves_do_not_push_out_the_fullest_recent_snapshot() {
        let store = scratch("fullest");
        let now = SystemTime::now();
        // A complete layout, then a terminal that stays half readable.
        let mut full = with_panes(&boot(1, "A"), 8);
        full.taken_at -= chrono::Duration::hours(2);
        let full_path = store.write(&full).unwrap();
        set_mtime(&full_path, now - Duration::from_secs(2 * 3600));
        for i in 0..KEEP + 5 {
            let mut s = with_panes(&boot(1, "A"), 2);
            s.taken_at -= chrono::Duration::seconds(100 - i as i64);
            store.write(&s).unwrap();
        }
        let list = store.list().unwrap();
        assert_eq!(list.len(), KEEP + 1);
        assert!(list.contains(&full_path));
        assert_eq!(mode(&full_path), 0o600);

        // A snapshot with as many panes again: the old one goes like any other.
        store.write(&with_panes(&boot(1, "A"), 8)).unwrap();
        assert!(!store.list().unwrap().contains(&full_path));
        assert_eq!(store.list().unwrap().len(), KEEP);

        // Past a day, a fuller snapshot is not kept either.
        store.write(&full).unwrap();
        let old = [full_path.clone()];
        set_mtime(&full_path, now - Duration::from_secs(2 * 24 * 3600));
        assert_eq!(fullest_recent(&old, 2, now), None);
        set_mtime(&full_path, now - Duration::from_secs(3600));
        assert_eq!(fullest_recent(&old, 2, now), Some(&full_path));
        assert_eq!(fullest_recent(&old, 8, now), None, "not fuller");
    }

    #[test]
    fn files_of_older_versions_become_private() {
        let store = scratch("private");
        let dir = store.snapshots_dir();
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("20260101-000000.json");
        fs::write(&old, "{}").unwrap();
        for p in [&store.dir, &dir] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();
        store.write(&empty_snapshot(&boot(1, "A"))).unwrap();
        assert_eq!(
            (mode(&store.dir), mode(&dir), mode(&old)),
            (0o700, 0o700, 0o600)
        );
    }

    #[test]
    fn a_save_by_hand_is_recorded_with_its_boot() {
        let store = scratch("by-hand");
        assert_eq!(store.saved_by_hand(), None);
        store.mark_saved_by_hand(&boot(3, "C")).unwrap();
        assert_eq!(store.saved_by_hand(), Some(boot(3, "C")));
        let no_session = Boot {
            time: 4,
            session: None,
        };
        store.mark_saved_by_hand(&no_session).unwrap();
        assert_eq!(store.saved_by_hand(), Some(no_session));
        assert_eq!(store.login_restore_tried(), None);
        store.mark_login_restore_tried(&boot(5, "E")).unwrap();
        assert_eq!(store.login_restore_tried(), Some(boot(5, "E")));
    }

    #[test]
    fn snapshots_taken_in_the_same_second_are_all_kept() {
        let store = scratch("same-second");
        let at = chrono::Local::now();
        let save = |panes: usize| {
            let mut s = with_panes(&boot(1, "A"), panes);
            s.taken_at = at;
            store.write(&s).unwrap()
        };
        let written: Vec<PathBuf> = (1..=11).map(save).collect();
        let stamp = at.format("%Y%m%d-%H%M%S");
        let dir = store.snapshots_dir();
        assert_eq!(written[0], dir.join(format!("{stamp}.json")));
        assert_eq!(written[1], dir.join(format!("{stamp}-2.json")));
        // Also on a file system whose times cannot tell them apart.
        let now = SystemTime::now();
        for p in &written {
            set_mtime(p, now);
        }
        let listed = store.list().unwrap();
        assert!(listed.iter().eq(written.iter().rev()), "{listed:?}");
        let panes: Vec<usize> = written
            .iter()
            .map(|p| read(p).unwrap().pane_count())
            .collect();
        assert_eq!(panes, (1..=11).collect::<Vec<_>>());
    }

    #[test]
    fn snapshots_are_listed_by_when_they_were_written() {
        let store = scratch("order");
        let dir = store.snapshots_dir();
        fs::create_dir_all(&dir).unwrap();
        // 02:59 then, the clocks gone back, 02:01.
        let now = SystemTime::now();
        for (name, ago) in [("20261025-025900.json", 120), ("20261025-020100.json", 0)] {
            let p = dir.join(name);
            fs::write(&p, "{}").unwrap();
            set_mtime(&p, now - Duration::from_secs(ago));
        }
        let names: Vec<String> = store
            .list()
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["20261025-020100.json", "20261025-025900.json"]);
    }

    #[test]
    fn the_restored_boot_keeps_its_session_apart() {
        let store = scratch("restored");
        assert_eq!(store.restored_boot(), None);
        store.mark_restored(&boot(7, "U")).unwrap();
        assert_eq!(store.restored_boot(), Some(boot(7, "U")));
        // What termrevive ≤ 1.3.1 reads: the boot time alone.
        assert_eq!(
            fs::read_to_string(store.dir.join("restored-boot")).unwrap(),
            "7"
        );
        store
            .mark_restored(&Boot {
                time: 8,
                session: None,
            })
            .unwrap();
        assert_eq!(store.restored_boot().unwrap().session, None);
    }

    #[test]
    fn the_log_is_capped_and_private() {
        let store = scratch("log");
        let log = store.log_path();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "short\n").unwrap();
        store.rotate_log();
        assert_eq!(fs::read_to_string(&log).unwrap(), "short\n");
        assert_eq!(mode(&log), 0o600);

        let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(&vec![b'x'; LOG_MAX as usize]).unwrap();
        store.rotate_log();
        let old = log.with_extension("log.1");
        assert_eq!(fs::metadata(&old).unwrap().len(), LOG_MAX + 6);
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        // A writer that appends goes on at the start of the emptied file.
        f.write_all(b"next\n").unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "next\n");
        assert_eq!(mode(&old), 0o600);
    }
}
