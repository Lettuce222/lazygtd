//! Replacing the running TUI with a newer lazygtd installed over it.
//!
//! The TUI watches its own executable. Once another lazygtd is in its place
//! (`scripts/install-local.sh` and `lazygtd update` rename a finished file
//! over it), has stayed the same for a moment, and prints another version,
//! the TUI is ready to run it: it waits until the user is idle, then execs it
//! with the same arguments and the place on screen in [`RESUME_ENV`].

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

/// How often the executable is looked at.
pub const CHECK_EVERY: Duration = Duration::from_secs(5);
/// How long a new executable must stay unchanged before it is run.
pub const SETTLE: Duration = Duration::from_secs(2);
/// How long the user must leave the keys and mouse alone first.
pub const IDLE: Duration = Duration::from_secs(5);
/// The place on screen handed to the new process, as JSON.
pub const RESUME_ENV: &str = "LAZYGTD_RESUME";

/// What tells one file at a path from another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    inode: u64,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some(Stamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        inode,
    })
}

/// The version a lazygtd executable prints, without the `lazygtd ` prefix.
pub fn probe_version(path: &Path) -> Option<String> {
    let output = Command::new(path).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let version = text.trim().strip_prefix("lazygtd ")?.trim();
    (!version.is_empty() && !version.contains(char::is_whitespace)).then(|| version.to_owned())
}

/// Watches the running executable for a newer lazygtd in its place.
pub struct Watcher {
    path: PathBuf,
    /// The version running now.
    version: String,
    /// The file known to be this version (or not newer).
    known: Option<Stamp>,
    /// A changed file and when it was first seen so.
    seen: Option<(Stamp, Instant)>,
    /// A file that could not be run, or whose exec failed: not tried again.
    tried: Option<Stamp>,
    checked: Option<Instant>,
    /// The newer version ready to run.
    ready: Option<String>,
}

impl Watcher {
    pub fn new(path: PathBuf, version: String) -> Self {
        Self {
            known: stamp(&path),
            path,
            version,
            seen: None,
            tried: None,
            checked: None,
            ready: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The newer version in place of the running one, once it is ready.
    /// Looks at the file at most every [`CHECK_EVERY`]; `probe` reads the
    /// version of a file that changed and then stayed the same for
    /// [`SETTLE`].
    pub fn poll(
        &mut self,
        now: Instant,
        probe: impl FnOnce(&Path) -> Option<String>,
    ) -> Option<&str> {
        if self.ready.is_some() {
            return self.ready.as_deref();
        }
        if self
            .checked
            .is_some_and(|at| now.saturating_duration_since(at) < CHECK_EVERY)
        {
            return None;
        }
        self.checked = Some(now);
        let current = stamp(&self.path);
        let Some(current) = current.filter(|s| Some(*s) != self.known && Some(*s) != self.tried)
        else {
            self.seen = None;
            return None;
        };
        match self.seen {
            Some((seen, since)) if seen == current => {
                if now.saturating_duration_since(since) < SETTLE {
                    return None;
                }
            }
            _ => {
                self.seen = Some((current, now));
                return None;
            }
        }
        self.seen = None;
        match probe(&self.path) {
            Some(version) if version != self.version => self.ready = Some(version),
            // The same version (only touched, say): nothing to do.
            Some(_) => self.known = Some(current),
            None => self.tried = Some(current),
        }
        self.ready.as_deref()
    }

    /// Running the ready version failed: leave this file alone.
    pub fn failed(&mut self) {
        self.ready = None;
        self.tried = stamp(&self.path);
    }
}

/// Where the user was, for the new process to put back.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    /// The version the new process was started as, for its notice.
    pub version: String,
    pub selected_box: usize,
    /// The item at the cursor, and the row as a fallback.
    pub item: Option<i64>,
    pub row: usize,
    /// The question focused in Next Actions.
    pub question: Option<i64>,
    /// The Agents pane had the focus, on this agent (`Who` as text).
    pub agents: bool,
    pub agent: Option<String>,
    pub detail_scroll: u16,
    pub query: String,
    pub mouse: bool,
    pub read_order: Vec<i64>,
}

static RESUME: OnceLock<Option<String>> = OnceLock::new();

/// Takes [`RESUME_ENV`] out of the environment, so neither a child process
/// nor a later exec sees it. Call it first thing in `main`, before any
/// thread starts.
pub fn take_env() {
    let value = std::env::var(RESUME_ENV).ok();
    if value.is_some() {
        // SAFETY: called at the start of `main`, while it is the only thread.
        unsafe { std::env::remove_var(RESUME_ENV) };
    }
    let _ = RESUME.set(value);
}

/// The place handed over by the process this one replaced.
pub fn resume() -> Option<Resume> {
    serde_json::from_str(RESUME.get()?.as_deref()?).ok()
}

/// The arguments to run the new executable with: the ones this run got.
pub fn args() -> Vec<OsString> {
    std::env::args_os().skip(1).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, body: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, body).unwrap();
        (dir, path)
    }

    /// Puts another file in place the way install-local.sh does: write a
    /// new file, then rename it over the old one.
    fn replace(path: &Path, body: &[u8]) {
        let staged = path.with_extension("staged");
        fs::write(&staged, body).unwrap();
        fs::rename(&staged, path).unwrap();
    }

    #[test]
    fn a_newer_executable_is_ready_once_it_settles_and_prints_another_version() {
        let (_dir, path) = temp_file("lazygtd", b"old");
        let mut w = Watcher::new(path.clone(), "1.0.0+main.aaaaaaa".into());
        let t0 = Instant::now();
        let never = |_: &Path| -> Option<String> { panic!("nothing changed") };
        assert_eq!(w.poll(t0, never), None);

        replace(&path, b"newer binary");
        // Checked at most every CHECK_EVERY.
        assert_eq!(w.poll(t0 + Duration::from_secs(1), never), None);
        // Seen changed: it must stay so for SETTLE first.
        let t1 = t0 + CHECK_EVERY;
        assert_eq!(w.poll(t1, never), None);
        let t2 = t1 + CHECK_EVERY;
        let ready = w.poll(t2, |_| Some("1.0.0+main.bbbbbbb".into()));
        assert_eq!(ready, Some("1.0.0+main.bbbbbbb"));
        // It stays ready without looking again.
        assert_eq!(w.poll(t2 + CHECK_EVERY, never), Some("1.0.0+main.bbbbbbb"));
    }

    #[test]
    fn the_same_version_or_a_file_that_does_not_run_is_left_alone() {
        let (_dir, path) = temp_file("lazygtd", b"old");
        let mut w = Watcher::new(path.clone(), "1.0.0".into());
        let mut t = Instant::now();
        let mut step = || {
            t += CHECK_EVERY;
            t
        };
        let never = |_: &Path| -> Option<String> { panic!("already looked at") };

        // Touched, same version: remembered, not run, not looked at again.
        replace(&path, b"same version, new file");
        assert_eq!(w.poll(step(), never), None);
        assert_eq!(w.poll(step(), |_| Some("1.0.0".into())), None);
        assert_eq!(w.poll(step(), never), None);

        // A file that does not print a version is not tried again.
        replace(&path, b"broken");
        assert_eq!(w.poll(step(), never), None);
        assert_eq!(w.poll(step(), |_| None), None);
        assert_eq!(w.poll(step(), never), None);

        // A failed exec leaves that file alone too.
        replace(&path, b"newer");
        assert_eq!(w.poll(step(), never), None);
        assert!(w.poll(step(), |_| Some("2.0.0".into())).is_some());
        w.failed();
        assert_eq!(w.poll(step(), never), None);

        // A file still being changed waits until it settles.
        replace(&path, b"one");
        assert_eq!(w.poll(step(), never), None);
        replace(&path, b"two, longer");
        assert_eq!(w.poll(step(), never), None);
        assert!(w.poll(step(), |_| Some("3.0.0".into())).is_some());
    }

    #[test]
    fn a_version_is_read_only_from_a_lazygtd_that_runs() {
        let missing = Path::new("/nonexistent/lazygtd-synthetic");
        assert_eq!(probe_version(missing), None);
    }

    #[test]
    fn the_resume_state_round_trips_as_json() {
        let resume = Resume {
            version: "1.0.0+main.bbbbbbb".into(),
            selected_box: 2,
            item: Some(7),
            row: 3,
            question: None,
            agents: true,
            agent: Some("worker:impl-x".into()),
            detail_scroll: 4,
            query: "検索".into(),
            mouse: true,
            read_order: vec![9, 8],
        };
        let json = serde_json::to_string(&resume).unwrap();
        assert_eq!(serde_json::from_str::<Resume>(&json).unwrap(), resume);
    }
}
