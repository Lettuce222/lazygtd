//! A point-in-time copy of the database (SQLite online backup) taken while
//! lazygtd may still be running, and optionally of its artifact folders.
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, backup::Backup};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn assets_of(db: &Path) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(".assets");
    db.with_file_name(name)
}

fn create_private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Copy `source` (an open lazygtd DB) to `target`, which must not exist.
/// The copy and its assets are readable by the owner only. Returns the
/// number of artifact files copied.
pub fn backup(source: &Path, target: &Path, assets: bool) -> Result<usize> {
    if !target.is_absolute() {
        return Err("backup PATH must be an absolute path".into());
    }
    if fs::symlink_metadata(target).is_ok() {
        return Err("backup PATH already exists; choose a new file".into());
    }
    let target_assets = assets_of(target);
    if assets && fs::symlink_metadata(&target_assets).is_ok() {
        return Err("the backup's .assets folder already exists".into());
    }
    let parent = target.parent().ok_or("backup PATH has no parent folder")?;
    if !parent.is_dir() {
        return Err("backup PATH's folder does not exist".into());
    }
    // Create the file owner-only before SQLite writes any page to it.
    drop(create_private_file(target)?);
    let result = (|| -> Result<()> {
        let from = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        from.busy_timeout(Duration::from_secs(5))?;
        let mut to = Connection::open(target)?;
        Backup::new(&from, &mut to)?.run_to_completion(256, Duration::from_millis(10), None)?;
        // One self-contained file: no -wal or -shm next to the copy.
        let _: String = to.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
        let check: String = to.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(format!("the copy failed its check: {check}").into());
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(target);
        return Err(e);
    }
    if !assets {
        return Ok(0);
    }
    let from_assets = assets_of(&source.canonicalize()?);
    match fs::symlink_metadata(&from_assets) {
        Ok(meta) if meta.is_dir() => copy_tree(&from_assets, &target_assets),
        Ok(_) => Err("the .assets folder is not a plain folder; not copied".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

/// Copy folders and regular files only; links are skipped, never followed.
fn copy_tree(from: &Path, to: &Path) -> Result<usize> {
    create_private_dir(to)?;
    let mut copied = 0;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        let target = to.join(entry.file_name());
        if meta.is_dir() {
            copied += copy_tree(&entry.path(), &target)?;
        } else if meta.is_file() {
            let mut bytes = Vec::new();
            fs::File::open(entry.path())?.read_to_end(&mut bytes)?;
            create_private_file(&target)?.write_all(&bytes)?;
            copied += 1;
        }
    }
    Ok(copied)
}
