//! The Agents pane: which agents work now, on which item, and how far.
//!
//! Rows come from the store first: the item a worker is bound to (the first
//! line of its instructions is `worker: <name>`), whose turn it is, and the
//! words not yet handed over. That much shows at once, without any outside
//! command. With `--watch-agents` naming the Claude Code CLI, the TUI also
//! reads `claude agents --json` off the screen's thread and each running
//! session's task list, so a row tells whether the session is busy and which
//! step it is on.
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{
    agent_log::{Log, Stamp},
    store::Item,
};

/// The session name of the orchestrator, the user's single point of contact.
pub const ORCHESTRATOR: &str = "orchestrator";

/// How long one listing may take before it is given up.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
const LIST_LIMIT: u64 = 1024 * 1024;

/// The worker an item is bound to: the first line of its instructions,
/// `worker: <name>`. Only plain session names are accepted.
pub fn bound_worker(instructions: &str) -> Option<&str> {
    let name = instructions
        .lines()
        .next()?
        .trim()
        .strip_prefix("worker:")?
        .trim();
    valid_name(name).then_some(name)
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A session as the CLI lists it, with the step its task list is on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub name: String,
    /// The session's native id, which names its task list and transcript.
    pub id: Option<String>,
    /// The process is alive (the list gives it a pid).
    pub running: bool,
    /// It is in the middle of a turn, not waiting for a message.
    pub busy: bool,
    /// The step in progress, and how many of how many steps are done.
    pub step: Option<String>,
    /// The goal its task list names (the work it was given), if any.
    pub goal: Option<String>,
    pub done: usize,
    pub total: usize,
    /// Its whole task list, for Details.
    pub progress: Option<crate::progress::Progress>,
}

/// One row of `claude agents --json`. Unknown fields are ignored.
#[derive(Deserialize)]
struct Listed {
    name: Option<String>,
    pid: Option<u64>,
    status: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

/// The CLI to list sessions with, and where its task lists are kept.
#[derive(Clone, Debug)]
pub struct Watch {
    executable: PathBuf,
    home: Option<PathBuf>,
}

impl Watch {
    /// `executable` must be an absolute path to a file, as with the other
    /// watchers; nothing is looked up on `PATH`.
    pub fn new(executable: &Path) -> Result<Self, String> {
        if !executable.is_absolute() || executable.to_string_lossy().chars().any(char::is_control) {
            return Err("--watch-agents needs an absolute path to the claude CLI".into());
        }
        if !std::fs::metadata(executable).is_ok_and(|m| m.is_file()) {
            return Err(format!(
                "--watch-agents: {} is not a file",
                executable.display()
            ));
        }
        let home = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                    .map(|home| PathBuf::from(home).join(".claude"))
            })
            .filter(|path| path.is_absolute());
        Ok(Self {
            executable: executable.to_owned(),
            home,
        })
    }

    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            executable: PathBuf::from("/nonexistent/claude"),
            home: None,
        }
    }

    /// List the sessions. Blocks for up to a few seconds; call it off the
    /// screen's thread.
    pub fn poll(&self) -> Result<Vec<Session>, String> {
        let mut cmd = Command::new(&self.executable);
        cmd.args(["agents", "--json"]);
        let out = run(&mut cmd).map_err(|e| e.to_string())?;
        let mut sessions = parse(&out)?;
        if let Some(home) = &self.home {
            for session in &mut sessions {
                if let Some(id) = session.id.as_deref()
                    && session.running
                    && let Some(progress) = crate::progress::read(home, id)
                {
                    session.goal = progress.goal.clone();
                    session.total = progress.steps.len();
                    session.done = progress
                        .steps
                        .iter()
                        .filter(|s| s.status == "completed")
                        .count();
                    session.step = progress
                        .steps
                        .iter()
                        .find(|s| s.status == "in_progress")
                        .map(|s| s.subject.clone());
                    session.progress = Some(progress);
                }
            }
        }
        Ok(sessions)
    }

    /// What the session said, or `None` when it has not changed since
    /// `known`. Reads the disk; call it off the screen's thread.
    pub fn log(&self, id: &str, name: &str, known: Stamp) -> Result<Option<Log>, String> {
        let home = self.home.as_deref().ok_or("~/.claude が分かりません")?;
        crate::agent_log::read(home, id, name, known)
    }
}

/// The sessions in the CLI's JSON, one per name: sessions that stopped stay
/// listed, so the running one wins, else the one listed last.
fn parse(json: &[u8]) -> Result<Vec<Session>, String> {
    let listed: Vec<Listed> =
        serde_json::from_slice(json).map_err(|e| format!("could not read the list: {e}"))?;
    let mut sessions: Vec<Session> = Vec::new();
    for l in listed {
        let Some(name) = l.name.filter(|n| valid_name(n)) else {
            continue;
        };
        let session = Session {
            name,
            id: l.session_id.filter(|id| crate::sessions::valid_id(id)),
            running: l.pid.is_some(),
            busy: l.pid.is_some() && l.status.as_deref() == Some("busy"),
            ..Session::default()
        };
        match sessions.iter_mut().find(|s| s.name == session.name) {
            Some(known) if known.running && !session.running => {}
            Some(known) => *known = session,
            None => sessions.push(session),
        }
    }
    Ok(sessions)
}

/// Run a listing command with a short deadline and a size limit.
fn run(cmd: &mut Command) -> io::Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let reader = thread::spawn(move || {
        let mut out = Vec::new();
        stdout
            .take(LIST_LIMIT + 1)
            .read_to_end(&mut out)
            .map(|_| out)
    });
    let deadline = Instant::now() + LIST_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the agent list timed out",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let out = reader
        .join()
        .map_err(|_| io::Error::other("could not read the agent list"))??;
    if !status.success() {
        return Err(io::Error::other(format!(
            "the agent list failed ({status})"
        )));
    }
    if out.len() as u64 > LIST_LIMIT {
        return Err(io::Error::other("the agent list was too long"));
    }
    Ok(out)
}

/// Where an agent stands on its item, in the order the pane lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// It is moving: the user's words reached it, or it is mid-turn.
    Working,
    /// The user wrote; the orchestrator has not handed the words over yet.
    Queued,
    /// It replied and the reply is unread.
    Replied,
    /// Alive, waiting for a message.
    Idle,
}

/// Who a row is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Who {
    Orchestrator,
    Worker(String),
    /// A run lazygtd started itself (`--agent-config`).
    Run,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub who: Who,
    pub phase: Phase,
    /// The item the row is about, and how many more the agent holds.
    pub item: Option<i64>,
    pub more: usize,
    /// The live session, when the list was read.
    pub session: Option<Session>,
}

/// Whether the pane lists this item: it is open, and an agent holds it —
/// the user's words wait to be handed over, it is the agent's turn, a run
/// works on it, or the worker bound to it is running. The TUI leaves these
/// out of Waiting For, so each item shows in one of the two.
pub fn holds(item: &Item, sessions: Option<&[Session]>) -> bool {
    !item.done
        && !item.archived
        && (item.pending_message
            || item.agent_turn
            || item.agent_active
            || worker_session(item, sessions).is_some_and(|s| s.running))
}

/// The listed session of the worker the item is bound to, if any.
fn worker_session<'a>(item: &Item, sessions: Option<&'a [Session]>) -> Option<&'a Session> {
    let worker = bound_worker(&item.instructions).filter(|w| *w != ORCHESTRATOR)?;
    sessions?.iter().find(|s| s.name == worker)
}

/// The rows of the pane: the orchestrator when it has something or is
/// listed, and each worker that holds the turn, waits for its words, or is
/// running, busiest first (the orchestrator first among equals). `sessions` is `None` while the CLI is not read.
pub fn rows(items: &[Item], sessions: Option<&[Session]>) -> Vec<Row> {
    let listed = |name: &str| sessions.and_then(|s| s.iter().find(|s| s.name == name));
    let mut rows: Vec<Row> = Vec::new();
    let mut add = |who: Who, phase: Phase, item: i64, session: Option<&Session>| {
        if let Some(row) = rows.iter_mut().find(|r| r.who == who) {
            row.more += 1;
            if phase < row.phase {
                row.phase = phase;
                row.item = Some(item);
            }
            return;
        }
        rows.push(Row {
            who,
            phase,
            item: Some(item),
            more: 0,
            session: session.cloned(),
        });
    };
    for item in items.iter().filter(|i| holds(i, sessions)) {
        let worker = bound_worker(&item.instructions).filter(|w| *w != ORCHESTRATOR);
        let session = worker_session(item, sessions);
        let phase = if item.pending_message {
            Phase::Queued
        } else if item.agent_turn || item.agent_active || session.is_some_and(|s| s.busy) {
            Phase::Working
        } else if item.unread_reply {
            Phase::Replied
        } else {
            Phase::Idle
        };
        let who = match worker {
            Some(name) => Who::Worker(name.to_owned()),
            None if item.agent_active => Who::Run,
            None => Who::Orchestrator,
        };
        add(who, phase, item.id, session);
    }
    // Busy sessions bound to no open item still show they are working.
    for session in sessions.into_iter().flatten() {
        if session.busy
            && session.name != ORCHESTRATOR
            && !rows
                .iter()
                .any(|r| r.who == Who::Worker(session.name.clone()))
        {
            rows.push(Row {
                who: Who::Worker(session.name.clone()),
                phase: Phase::Working,
                item: None,
                more: 0,
                session: Some(session.clone()),
            });
        }
    }
    let orchestrator = listed(ORCHESTRATOR).filter(|s| s.running);
    match rows.iter_mut().find(|r| r.who == Who::Orchestrator) {
        Some(row) => row.session = orchestrator.cloned(),
        None if orchestrator.is_some() => rows.push(Row {
            who: Who::Orchestrator,
            phase: Phase::Idle,
            item: None,
            more: 0,
            session: orchestrator.cloned(),
        }),
        None => {}
    }
    // The busiest first; an idle orchestrator goes below the agents at work.
    rows.sort_by_key(|r| (r.phase, r.who != Who::Orchestrator));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, instructions: &str) -> Item {
        Item {
            id,
            revision: 1,
            title: format!("synthetic {id}"),
            box_id: "next".into(),
            done: false,
            archived: false,
            assignee: "agent".into(),
            instructions: instructions.into(),
            body: String::new(),
            pending_message: false,
            unread_reply: false,
            planning: Default::default(),
            project_id: None,
            agent_review: false,
            agent_active: false,
            agent_turn: false,
        }
    }

    fn session(name: &str, running: bool, busy: bool) -> Session {
        Session {
            name: name.into(),
            running,
            busy,
            ..Session::default()
        }
    }

    #[test]
    fn a_worker_is_bound_by_the_first_line_only() {
        assert_eq!(bound_worker("worker: impl-x\nmore"), Some("impl-x"));
        assert_eq!(bound_worker("  worker:impl_x.2  "), Some("impl_x.2"));
        for bad in [
            "",
            "do it\nworker: impl-x",
            "worker: ",
            "worker: -rf",
            "worker: a b",
        ] {
            assert_eq!(bound_worker(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_store_alone_shows_who_holds_the_turn() {
        let mut queued = item(1, "worker: impl-a");
        queued.pending_message = true;
        queued.agent_turn = true;
        let mut working = item(2, "worker: impl-b");
        working.agent_turn = true;
        let mut asked = item(3, "");
        asked.agent_turn = true;
        let idle = item(4, "worker: impl-c");
        let mut run = item(5, "plain instructions");
        run.agent_active = true;
        let rows = rows(&[queued, working, asked, idle, run], None);
        assert_eq!(
            rows.iter()
                .map(|r| (r.who.clone(), r.phase, r.item))
                .collect::<Vec<_>>(),
            [
                (Who::Orchestrator, Phase::Working, Some(3)),
                (Who::Worker("impl-b".into()), Phase::Working, Some(2)),
                (Who::Run, Phase::Working, Some(5)),
                (Who::Worker("impl-a".into()), Phase::Queued, Some(1)),
            ]
        );
    }

    #[test]
    fn the_session_list_adds_running_workers_and_the_orchestrator() {
        let bound = item(7, "worker: impl-a");
        let mut replied = item(8, "worker: impl-b");
        replied.unread_reply = true;
        let mut done = item(9, "worker: impl-c");
        done.done = true;
        done.agent_turn = true;
        let sessions = [
            session(ORCHESTRATOR, true, true),
            Session {
                step: Some("Write the pane".into()),
                done: 1,
                total: 3,
                ..session("impl-a", true, true)
            },
            session("impl-b", true, false),
            session("impl-c", false, false),
            session("chore-watch", true, false),
            session("chore-busy", true, true),
        ];
        let rows = rows(&[bound, replied, done], Some(&sessions));
        assert_eq!(
            rows.iter()
                .map(|r| (r.who.clone(), r.phase, r.item))
                .collect::<Vec<_>>(),
            [
                (Who::Worker("impl-a".into()), Phase::Working, Some(7)),
                (Who::Worker("chore-busy".into()), Phase::Working, None),
                (Who::Worker("impl-b".into()), Phase::Replied, Some(8)),
                (Who::Orchestrator, Phase::Idle, None),
            ]
        );
        assert_eq!(
            rows[0].session.as_ref().and_then(|s| s.step.as_deref()),
            Some("Write the pane")
        );
    }

    #[test]
    fn one_worker_on_two_items_shows_the_busier_one() {
        let first = item(1, "worker: impl-a");
        let mut second = item(2, "worker: impl-a");
        second.agent_turn = true;
        let sessions = [session("impl-a", true, false)];
        let rows = rows(&[first, second], Some(&sessions));
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].item, rows[0].more), (Some(2), 1));
    }

    #[test]
    fn parses_the_list_and_skips_odd_names() {
        let json = br#"[
            {"pid": 1, "name": "orchestrator", "status": "busy", "state": "done",
             "sessionId": "01892af6-8270-7ced-86c1-929b50dadcb5"},
            {"name": "impl-a", "state": "blocked", "sessionId": "not-a-uuid"},
            {"pid": 2, "name": "bad name", "status": "busy"},
            {"pid": 3, "status": "idle"}
        ]"#;
        let parsed = parse(json).unwrap();
        assert_eq!(
            parsed,
            [
                Session {
                    id: Some("01892af6-8270-7ced-86c1-929b50dadcb5".into()),
                    ..session(ORCHESTRATOR, true, true)
                },
                session("impl-a", false, false),
            ]
        );
        // A stopped session of the same name does not hide the running one.
        let twice = br#"[{"name": "a"}, {"name": "a", "pid": 1}, {"name": "a"}]"#;
        assert_eq!(parse(twice).unwrap(), [session("a", true, false)]);
        assert!(parse(b"not json").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_watch_reads_steps_and_survives_a_failing_cli() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let id = "01892af6-8270-7ced-86c1-929b50dadcb5";
        let tasks = root.path().join("home/tasks").join(id);
        std::fs::create_dir_all(&tasks).unwrap();
        for (n, status) in [(1, "completed"), (2, "in_progress"), (3, "pending")] {
            std::fs::write(
                tasks.join(format!("{n}.json")),
                serde_json::json!({"id": n.to_string(), "subject": format!("Step {n}"),
                    "status": status})
                .to_string(),
            )
            .unwrap();
        }
        let exe = root.path().join("claude");
        let script = |body: &str| {
            std::fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        script(&format!(
            "[ \"$*\" = 'agents --json' ] || exit 9\necho '[{{\"pid\":1,\"name\":\"impl-a\",\"status\":\"busy\",\"sessionId\":\"{id}\"}}]'"
        ));
        let watch = Watch {
            executable: exe.clone(),
            home: Some(root.path().join("home")),
        };
        let mut sessions = watch.poll().unwrap();
        assert_eq!(sessions[0].progress.take().unwrap().steps.len(), 3);
        assert_eq!(
            sessions,
            [Session {
                id: Some(id.into()),
                step: Some("Step 2".into()),
                done: 1,
                total: 3,
                ..session("impl-a", true, true)
            }]
        );
        script("exit 1");
        assert!(watch.poll().is_err());
        assert!(Watch::new(Path::new("claude")).is_err());
        assert!(Watch::new(&root.path().join("missing")).is_err());
    }
}
