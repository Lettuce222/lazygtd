//! Plan from local identities only. No Git calls or directory creation in preview.
use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Plan {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
}

impl Plan {
    pub fn new(repo: &Path, db: &Path, item: i64) -> Result<Self> {
        let db = db.canonicalize()?;
        let identity = serde_json::to_vec(&(&db, repo))?;
        let hash: String = Sha256::digest(identity)
            .iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect();
        let name = format!("lazygtd-{item}-{}", &hash[..12]);
        let root = if db.starts_with(repo) {
            repo.parent()
        } else {
            db.parent()
        }
        .ok_or("no parent for worktree")?
        .join("worktrees");
        if root.starts_with(repo) || !local_launch_path(&root) {
            return Err("worktree root must be outside the selected repository".into());
        }
        Ok(Self {
            repo: repo.to_owned(),
            path: root.join(&name),
            branch: format!("codex/{name}"),
        })
    }

    pub fn prepare(&self, db: &Path, item: i64, resume: bool) -> Result<()> {
        let expected = Self::new(&self.repo, db, item)?;
        if self.path != expected.path
            || self.branch != expected.branch
            || self.repo.canonicalize()? != self.repo
            || git_path(&self.repo, "--show-toplevel")? != self.repo
        {
            return Err("worker requires the configured Git repository root".into());
        }
        let root = self.path.parent().ok_or("missing worktree parent")?;
        crate::db_file::create_profile_dir(root)?;
        if root.canonicalize()? != root {
            return Err("worktree root changed".into());
        }
        if !self.path.try_exists()? {
            if resume || self.path.is_symlink() {
                return Err("saved worktree missing or replaced; refusing to recreate".into());
            }
            let path = self.path.to_str().ok_or("worktree must be UTF-8")?;
            git(
                &self.repo,
                &["worktree", "add", "-b", &self.branch, "--", path, "HEAD"],
            )?;
        }
        self.verify()
    }

    pub fn verify(&self) -> Result<()> {
        if self.path.canonicalize()? != self.path
            || !fs::symlink_metadata(self.path.join(".git"))?.is_file()
            || git_path(&self.path, "--show-toplevel")? != self.path
            || git_path(&self.path, "--git-common-dir")?
                != git_path(&self.repo, "--git-common-dir")?
            || git(&self.path, &["symbolic-ref", "HEAD"])? != format!("refs/heads/{}", self.branch)
        {
            return Err(
                "worktree path, repository or branch mismatch; refusing to overwrite".into(),
            );
        }
        // A copied .git file pointing at another checkout is not a worktree.
        let admin = git_path(&self.path, "--git-dir")?;
        let link = fs::read_to_string(admin.join("gitdir"))?;
        if Path::new(link.trim_end()).canonicalize()? != self.path.join(".git") {
            return Err("worktree registration does not match checkout".into());
        }
        Ok(())
    }

    pub fn report(&self) -> String {
        format!("worktree: {}\nbranch: {}", self.path.display(), self.branch)
    }
}

fn git_path(dir: &Path, key: &str) -> Result<PathBuf> {
    Ok(Path::new(&git(dir, &["rev-parse", "--path-format=absolute", key])?).canonicalize()?)
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    for (name, _) in env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    let out = cmd
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed in {} ({})",
            args[0],
            dir.display(),
            out.status
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}
