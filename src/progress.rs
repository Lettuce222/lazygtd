//! Read a Claude Code session's task list (goal, steps, which one is in
//! progress) from `<claude home>/tasks/<session>/<n>.json`. Anything that
//! cannot be read is skipped; the caller falls back to the run's activity.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub id: u32,
    pub subject: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub goal: Option<String>,
    pub steps: Vec<Step>,
}

#[derive(Deserialize)]
struct TaskFile {
    id: String,
    subject: String,
    status: String,
    #[serde(default)]
    metadata: serde_json::Value,
}

pub fn claude_home(inherit_env: bool) -> Option<PathBuf> {
    inherit_env
        .then(|| std::env::var_os("CLAUDE_CONFIG_DIR"))
        .flatten()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|home| PathBuf::from(home).join(".claude"))
        })
        .filter(|path| path.is_absolute())
}

fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

pub fn read(home: &Path, session: &str) -> Option<Progress> {
    if !crate::sessions::valid_id(session) {
        return None;
    }
    let dir = home.join("tasks").join(session);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let mut tasks = Vec::new();
    for entry in fs::read_dir(&dir).ok()?.flatten().take(500) {
        let name = entry.file_name();
        let Some(number) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".json"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if !fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let mut bytes = Vec::new();
        if fs::File::open(entry.path())
            .and_then(|f| f.take(65_537).read_to_end(&mut bytes))
            .is_err()
            || bytes.len() > 65_536
        {
            continue;
        }
        if let Ok(task) = serde_json::from_slice::<TaskFile>(&bytes)
            && task.id == number.to_string()
            && task.status != "deleted"
        {
            tasks.push((number, task));
        }
    }
    if tasks.is_empty() {
        return None;
    }
    tasks.sort_by_key(|(number, _)| *number);
    let goal = tasks
        .iter()
        .find_map(|(_, t)| t.metadata["goal"].as_str())
        .map(|g| clean(g, 200));
    Some(Progress {
        goal,
        steps: tasks
            .into_iter()
            .take(50)
            .map(|(id, t)| Step {
                id,
                subject: clean(&t.subject, 200),
                status: clean(&t.status, 20),
            })
            .collect(),
    })
}

/// Lines for the details pane.
pub fn render(progress: &Progress) -> String {
    let mut text = String::from("## 進み具合");
    if let Some(goal) = &progress.goal {
        text.push_str(&format!("\nゴール: {goal}"));
    }
    for step in &progress.steps {
        let mark = match step.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[>]",
            _ => "[ ]",
        };
        text.push_str(&format!("\n- {mark} {}", step.subject));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_numbered_tasks_in_order_and_skips_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let session = "01892af6-8270-7ced-86c1-929b50dadcb5";
        let dir = home.path().join("tasks").join(session);
        fs::create_dir_all(&dir).unwrap();
        let task = |id: u32, status: &str| {
            serde_json::json!({"id": id.to_string(), "subject": format!("Synthetic step {id}"),
                "description": "", "status": status, "blocks": [], "blockedBy": [],
                "metadata": {"goal": "Synthetic goal"}})
            .to_string()
        };
        fs::write(dir.join("10.json"), task(10, "pending")).unwrap();
        fs::write(dir.join("2.json"), task(2, "in_progress")).unwrap();
        fs::write(dir.join("1.json"), task(1, "completed")).unwrap();
        fs::write(dir.join("3.json"), task(3, "deleted")).unwrap();
        fs::write(dir.join("4.json"), "not json").unwrap();
        fs::write(dir.join("5.json"), task(6, "pending")).unwrap();
        fs::write(dir.join(".lock"), "").unwrap();
        let progress = read(home.path(), session).unwrap();
        assert_eq!(progress.goal.as_deref(), Some("Synthetic goal"));
        assert_eq!(
            progress
                .steps
                .iter()
                .map(|s| (s.id, s.status.as_str()))
                .collect::<Vec<_>>(),
            [(1, "completed"), (2, "in_progress"), (10, "pending")]
        );
        let text = render(&progress);
        assert!(
            text.contains(
                "- [x] Synthetic step 1\n- [>] Synthetic step 2\n- [ ] Synthetic step 10"
            )
        );
        assert!(read(home.path(), "../escape").is_none());
        assert!(read(home.path(), "361bf867-7c96-4097-9b3f-01cc00f12629").is_none());
    }
}
