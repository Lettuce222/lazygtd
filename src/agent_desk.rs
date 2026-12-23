//! The Agents pane with the focus (`0`): j/k pick an agent, Details shows
//! what was said with it and what it does now, and Enter writes to it.
//!
//! Words go through the store like any reply: onto the item the agent holds,
//! or onto a new one. Direct runs require the same confirmation as in the
//! boxes. An external orchestrator can also collect messages from the store.
use super::*;
use agent_log::Voice;
use agent_pane::{ORCHESTRATOR, Row, Who, bound_worker};

/// How often the picked agent's transcript is checked for changes.
const LOG_POLL: Duration = Duration::from_secs(2);
/// `source` of the item that keeps what the user writes to the orchestrator
/// itself, so the next message goes onto the same one while it is open.
const TALK_SOURCE: &str = "lazygtd:orchestrator-talk";
const TALK_BODY: &str = "エージェントの欄（0）から窓口に直接書いた会話です。窓口は `lazygtd reply` でここに答えます。仕事になるものは新しい項目を作って worker を結び、この項目には worker を結びません。";

/// The Agents pane's focus and the log of the agent picked there.
#[derive(Default)]
pub(super) struct AgentFocus {
    pub on: bool,
    /// The picked agent, by who it is: rows move as agents start and stop.
    pub who: Option<Who>,
    /// Its place in the list, to pick a neighbour when it leaves.
    slot: usize,
    /// The session whose transcript was read, and what it said.
    log: Option<(String, Result<agent_log::Log, String>)>,
    reading: Option<(String, LogReceiver)>,
    polled: Option<Instant>,
    /// An unread reply whose first line Details shows: (item, message).
    pub seen: Option<(i64, i64)>,
}

type LogReceiver = mpsc::Receiver<Result<Option<agent_log::Log>, String>>;

/// A turn of Details: whether the user wrote it, who, and what.
type Said = (bool, String, String);

/// What Details shows for an agent.
pub(super) struct AgentDetail {
    pub title: String,
    pub turns: Vec<Said>,
    /// The last unread reply: its item, its message, and its turn.
    pub unread: Option<(i64, i64, usize)>,
}

impl Desk {
    /// Only the optional external session view groups items by worker.
    pub(super) fn direct_dispatch(&self) -> bool {
        self.agent_config.is_some() || self.agent_watch.is_none()
    }

    pub(super) fn agent_rows(&self) -> Vec<Row> {
        let sessions = match &self.agent_list {
            Some(Ok(list)) => Some(list.as_slice()),
            _ => None,
        };
        let mut rows = agent_pane::rows(&self.open, sessions, self.direct_dispatch());
        if self.agent_config.is_some() {
            rows.push(Row {
                who: Who::Intake,
                phase: agent_pane::Phase::Idle,
                item: None,
                more: 0,
                session: None,
            });
        }
        rows
    }

    /// The agent picked in the pane, while the pane has the focus.
    pub(super) fn picked_agent(&self) -> Option<Row> {
        let who = self.agents.who.as_ref().filter(|_| self.agents.on)?;
        self.agent_rows().into_iter().find(|row| row.who == *who)
    }

    /// Give the pane the focus, on the agent it was on or the first one.
    pub(super) fn focus_agents(&mut self) {
        if !self.agents.on {
            self.focus_question(None);
            self.agents.on = true;
        }
        let rows = self.agent_rows();
        let who = self.agents.who.take();
        let slot = rows.iter().position(|row| Some(&row.who) == who.as_ref());
        self.pick_agent(&rows, slot.unwrap_or(0));
    }

    /// Back to the boxes, where the selection was left.
    pub(super) fn leave_agents(&mut self) {
        if self.agents.on {
            self.agents.on = false;
            self.agents.seen = None;
            self.detail_scroll = 0;
        }
    }

    /// Pick the agent at `slot`; its log opens at the end, on the latest.
    fn pick_agent(&mut self, rows: &[Row], slot: usize) {
        let slot = slot.min(rows.len().saturating_sub(1));
        let who = rows.get(slot).map(|row| row.who.clone());
        self.agents.slot = slot;
        if self.agents.who != who {
            self.agents.who = who;
            self.agents.polled = None;
            self.agents.seen = None;
            self.detail_scroll = u16::MAX;
        }
    }

    pub(super) fn move_agent(&mut self, down: bool, wrap: bool) {
        let rows = self.agent_rows();
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        let at = rows
            .iter()
            .position(|row| Some(&row.who) == self.agents.who.as_ref())
            .unwrap_or(self.agents.slot.min(last));
        let to = match (down, wrap) {
            (true, true) if at == last => 0,
            (false, true) if at == 0 => last,
            (true, _) => (at + 1).min(last),
            (false, _) => at.saturating_sub(1),
        };
        self.pick_agent(&rows, to);
    }

    /// A click on an agent's row picks it; one on the picked row opens its
    /// item.
    pub(super) fn click_agent(&mut self, who: Option<Who>) {
        let again = self.agents.on && who.is_some() && who == self.agents.who;
        if again {
            return self.open_agent_item();
        }
        if who.is_some() && who != self.agents.who {
            self.agents.who = who;
            self.agents.polled = None;
        }
        self.focus_agents();
        self.detail_scroll = u16::MAX;
    }

    /// Keys of the focused pane; false leaves the key to the desk, where
    /// keys that change a task find none picked.
    pub(super) fn agent_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Char('j') | KeyCode::Down => self.move_agent(true, true),
            KeyCode::Char('k') | KeyCode::Up => self.move_agent(false, true),
            KeyCode::Char(' ') => self.scroll_detail(true, self.detail_page),
            KeyCode::Char('g') => self.open_agent_item(),
            KeyCode::Char('N') if self.agent_config.is_some() => {
                self.mode = Mode::Tell(Who::Intake, Draft::default());
            }
            KeyCode::Char('s') if self.agent_config.is_some() => {
                if let Some(row) = self.picked_agent()
                    && let Some(item) = self.talk_item(&row)
                {
                    self.confirm_send(item.id);
                }
            }
            KeyCode::Enter => self.write_to_agent(),
            KeyCode::Esc => self.leave_agents(),
            // The pane sits before the first box.
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Tab => self.select(0),
            KeyCode::Char('h') | KeyCode::Left | KeyCode::BackTab => self.select(BOXES.len() - 1),
            KeyCode::Char('/') => {
                self.leave_agents();
                return false;
            }
            _ => return false,
        }
        true
    }

    /// Select the item the picked agent works on, in its box.
    fn open_agent_item(&mut self) {
        match self.picked_agent().and_then(|row| row.item) {
            Some(id) => self.focus_held(id),
            None => self.status = "このエージェントに結ばれた項目はありません".into(),
        }
    }

    /// The item whose conversation is the one with this agent: the one a
    /// worker or run holds, or the orchestrator's own. The other items the
    /// orchestrator holds are about something else.
    fn talk_item(&self, row: &Row) -> Option<&Item> {
        if row.who == Who::Orchestrator {
            return self.open.iter().rev().find(|item| {
                item.planning.source.as_deref() == Some(TALK_SOURCE)
                    && bound_worker(&item.instructions).is_none()
            });
        }
        let id = row.item?;
        self.open.iter().find(|item| item.id == id)
    }

    fn write_to_agent(&mut self) {
        let Some(row) = self.picked_agent() else {
            return;
        };
        self.mode = match self.talk_item(&row) {
            Some(item) => Mode::Compose(item.clone(), Draft::default()),
            None => Mode::Tell(row.who, Draft::default()),
        };
    }

    /// Create a standalone request, or bind a conversation to a watched session.
    pub(super) fn tell_agent(&mut self, who: &Who, text: &str) -> Result<Item, StoreError> {
        let (title, talk): (String, String);
        let new = match who {
            Who::Run(_) => return Err(StoreError::Invalid("項目が見つかりません")),
            Who::Intake => {
                let request = text.trim();
                let (meta, text) = match request
                    .split_once(char::is_whitespace)
                    .unwrap_or((request, ""))
                {
                    ("/work", rest) => {
                        let (name, task) = rest.trim().split_once(char::is_whitespace).ok_or(
                            StoreError::Invalid("/work 作業場所名 依頼文 の順で入力してください"),
                        )?;
                        if !self
                            .agent_config
                            .as_ref()
                            .is_some_and(|config| config.worker_names().any(|n| n == name))
                        {
                            return Err(StoreError::Invalid(
                                "登録済みの実装用 worktree を指定してください",
                            ));
                        }
                        ((planning::PlanField::Workspace, name), task.trim())
                    }
                    _ => ((planning::PlanField::Source, "lazygtd:request"), text),
                };
                title = text
                    .trim()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(60)
                    .collect();
                store::NewTalk {
                    title: &title,
                    body: "",
                    box_id: "waiting",
                    assignee: "agent",
                    instructions: "",
                    meta,
                    text,
                }
            }
            Who::Worker(name) => {
                let first = text.trim().lines().next().unwrap_or_default();
                let first: String = first.chars().filter(|c| !c.is_control()).collect();
                title = format!(
                    "{name} への指示: {}",
                    first.chars().take(60).collect::<String>()
                );
                talk = format!("worker: {name}");
                store::NewTalk {
                    title: title.trim(),
                    body: "",
                    box_id: "waiting",
                    assignee: "agent",
                    instructions: &talk,
                    meta: (planning::PlanField::Who, name),
                    text,
                }
            }
            // Kept out of Next Actions and Waiting For: a reply brings it up
            // there until it is read.
            Who::Orchestrator => store::NewTalk {
                title: "窓口との会話",
                body: TALK_BODY,
                box_id: "reference",
                assignee: "me",
                instructions: "",
                meta: (planning::PlanField::Source, TALK_SOURCE),
                text,
            },
        };
        self.store.start_talk(&new, "user")
    }

    /// After the rows changed: an agent that left hands the focus to the one
    /// in its place. Not while typing, so the words keep their agent.
    pub(super) fn settle_agent(&mut self) {
        if !self.agents.on || self.mode != Mode::Desk || self.picked_agent().is_some() {
            return;
        }
        // Follow a completed direct run to its reply instead of silently
        // selecting the next queued task in the middle of a conversation.
        if let Some(Who::Run(id)) = self.agents.who
            && self
                .open
                .iter()
                .any(|item| item.id == id && item.agent_review)
        {
            self.focus_held(id);
            return;
        }
        let rows = self.agent_rows();
        if let Some(who) = &self.agents.who {
            self.status = format!("{}は一覧から外れました", agent_name(who));
        }
        self.pick_agent(&rows, self.agents.slot);
    }

    /// Read the picked agent's transcript when it changed, on its own thread;
    /// a slow disk or a missing file only shows in Details.
    pub(super) fn poll_log(&mut self, now: Instant) {
        let session = self.picked_agent().and_then(|row| {
            let session = row.session?;
            Some((session.id?, session.name))
        });
        let (Some(watch), Some((id, name))) = (&self.agent_watch, session) else {
            self.agents.reading = None;
            return;
        };
        if let Some((reading, rx)) = &self.agents.reading
            && *reading == id
        {
            let read = match rx.try_recv() {
                Ok(read) => read,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("読み取りが止まりました".into()),
            };
            if let Some(read) = read.transpose() {
                self.agents.log = Some((id.clone(), read));
            }
        }
        self.agents.reading = None;
        if self
            .agents
            .polled
            .is_some_and(|last| now.duration_since(last) < LOG_POLL)
        {
            return;
        }
        self.agents.polled = Some(now);
        let known = match &self.agents.log {
            Some((known, Ok(log))) if *known == id => log.stamp,
            _ => Default::default(),
        };
        let watch = watch.clone();
        let (tx, rx) = mpsc::channel();
        self.agents.reading = Some((id.clone(), rx));
        std::thread::spawn(move || {
            let _ = tx.send(watch.log(&id, &name, known));
        });
    }

    /// The row's two parts: who with its item, and what it does now.
    pub(super) fn describe_agent(&self, row: &Row, now: Option<i64>) -> (String, String) {
        let item = row
            .item
            .and_then(|id| self.open.iter().find(|item| item.id == id));
        let messages = item
            .map(|item| self.store.conversation(item.id).unwrap_or_default())
            .unwrap_or_default();
        let run = item
            .filter(|item| item.agent_active)
            .and_then(|item| self.store.latest_run(item.id).ok().flatten());
        let name = match (self.agent_config.as_ref(), run.as_ref()) {
            (Some(config), Some(run)) => config.run_name(run),
            (None, Some(run)) => &run.provider,
            (Some(config), None) => config.display_name(),
            (None, None) => "エージェント",
        };
        agent_row(row, item, &messages, run.as_ref(), name, now, self.spin)
    }

    /// The conversation with an agent: what the store keeps of it (with where
    /// the user's words stand) and what its session said, in order, then what
    /// it does now.
    pub(super) fn agent_detail(&self, row: &Row) -> AgentDetail {
        if row.who == Who::Intake
            && let Some(config) = &self.agent_config
        {
            let names = config.worker_names().collect::<Vec<_>>();
            let how = if let Some(first) = names.first() {
                format!(
                    "実装は /work {first} 依頼文 の形式で入力します。\n作業場所: {}\n専用の Git worktree で実装します。通常の相談は依頼文だけで送れます。",
                    names.join("、")
                )
            } else {
                "Enter で依頼を書き、送信前に内容を確認します。続きはその項目で Enter を押します。"
                    .into()
            };
            return AgentDetail {
                title: format!(
                    "{} に新しく依頼する\n\n{}",
                    config.display_name(),
                    config.destination()
                ),
                turns: vec![(false, "依頼の書き方".into(), how)],
                unread: None,
            };
        }
        let now = unix_now();
        let name = agent_name(&row.who);
        let session = row.session.as_ref();
        let item = self.talk_item(row);
        let mut title = name.clone();
        if let Some(held) = row
            .item
            .and_then(|id| self.open.iter().find(|i| i.id == id))
        {
            title.push_str(&format!(
                "\n\n項目: #{} {}（g で開く）",
                held.id, held.title
            ));
            if row.more > 0 {
                title.push_str(&format!("\nほか {} 件", row.more));
            }
        }
        if let Some(progress) = session.and_then(|s| s.progress.as_ref()) {
            title.push_str(&format!("\n\n{}", progress::render(progress)));
        }
        let id = session.and_then(|s| s.id.as_deref());
        let log = self
            .agents
            .log
            .as_ref()
            .filter(|(read, _)| Some(read.as_str()) == id)
            .map(|(_, log)| log);
        let note = match (&self.agent_watch, id, log) {
            _ if matches!(row.who, Who::Run(_)) => None,
            (_, _, Some(Ok(_))) => None,
            (_, _, Some(Err(e))) => Some(format!("セッションの会話を読めません: {e}")),
            (None, ..) => {
                Some("--watch-agents が無いので、lazygtd に残る会話だけを出しています".into())
            }
            (Some(_), None, _) => {
                Some("セッションが見つからないので、lazygtd に残る会話だけを出しています".into())
            }
            (Some(_), Some(_), None) => Some("セッションの会話を読んでいます…".into()),
        };
        if let Some(note) = note {
            title.push_str(&format!("\n\n{note}"));
        }
        title.push_str("\n\n## エージェントとの会話");

        let messages = item
            .map(|item| self.store.conversation(item.id).unwrap_or_default())
            .unwrap_or_default();
        let last_words = messages.iter().rev().find(|m| m.role == "user");
        let last_words = last_words.map(|m| m.id);
        let state = item.and_then(handling);
        let mut said: Vec<(String, Said, Option<i64>)> = messages
            .iter()
            .map(|m| {
                let user = m.role != "agent";
                let waiting = m.delivered_to.is_none() && m.run_id.is_none();
                let mark = match state {
                    _ if !user && !m.read => Handling::Replied.mark(self.spin),
                    _ if user && waiting => Handling::Queued.mark(self.spin),
                    Some(Handling::Working) if last_words == Some(m.id) => {
                        Handling::Working.mark(self.spin)
                    }
                    _ => "",
                };
                let turn = (user, format!("{mark}{}", speaker(m)), m.body.clone());
                (
                    m.written_at.clone(),
                    turn,
                    (!user && !m.read).then_some(m.id),
                )
            })
            .collect();
        let log = log.and_then(|log| log.as_ref().ok());
        for turn in log.iter().flat_map(|log| &log.turns) {
            let label = match &turn.voice {
                // The store's copy tells where the words went.
                Voice::User if turn.item.is_some() && turn.item == item.map(|i| i.id) => continue,
                Voice::User => match turn.item {
                    Some(id) => format!("自分（#{id} から）"),
                    None => "自分".into(),
                },
                Voice::Agent(None) => name.clone(),
                Voice::Agent(Some(to)) => format!("{name} → {}", session_label(to)),
                Voice::Other(from) => format!("{} → {name}", session_label(from)),
            };
            let words = (turn.voice == Voice::User, label, turn.body.clone());
            said.push((turn.at.clone(), words, None));
        }
        said.sort_by(|a, b| a.0.cmp(&b.0));
        let unread = said
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, (_, _, id))| Some((item?.id, (*id)?, i)));
        let mut turns: Vec<_> = said.into_iter().map(|(_, turn, _)| turn).collect();

        let (head, doing) = self.describe_agent(row, now);
        let mark = head.split(' ').next().unwrap_or_default();
        let mut state = format!("{mark} {doing}");
        if let Some((at, tool)) = log.and_then(|log| log.last.as_ref())
            && let Some(ago) = now.and_then(|now| ago(at, now))
        {
            state.push_str(&format!("\n最後の動き: {ago}前"));
            if let Some(tool) = tool {
                state.push_str(&format!("（{tool}）"));
            }
        }
        turns.push((false, format!("{name}（いま）"), state));
        AgentDetail {
            title,
            turns,
            unread,
        }
    }

    /// The reply field while the pane has the focus: its text and recipient.
    pub(super) fn agent_reply_hint(&self) -> (String, Option<String>) {
        let Some(row) = self.picked_agent() else {
            return ("エージェントを選ぶと入力できます".into(), None);
        };
        let how = match (&row.who, self.talk_item(&row)) {
            (Who::Intake, _) => "依頼ごとに新しい項目を作ります".to_owned(),
            (Who::Orchestrator, _) => "項目「窓口との会話」に入り、窓口が受け取ります".to_owned(),
            (Who::Run(_), Some(item)) if item.pending_message => self.queue_hint().into(),
            (Who::Run(_), _) => "項目の会話に入ります".to_owned(),
            (_, Some(item)) => format!("#{} の会話に入り、窓口が届けます", item.id),
            (_, None) => "新しい項目を作り、窓口が届けます".to_owned(),
        };
        (
            format!("Enter: メッセージを書く（承認にはなりません）\n{how}"),
            Some(agent_name(&row.who)),
        )
    }
}

pub(super) fn agent_name(who: &Who) -> String {
    match who {
        Who::Intake => "新しい依頼".into(),
        Who::Orchestrator => "窓口".into(),
        Who::Worker(name) => name.clone(),
        Who::Run(_) => "エージェント".into(),
    }
}

fn session_label(name: &str) -> &str {
    if name == ORCHESTRATOR { "窓口" } else { name }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{press, view_text};

    const ID: &str = "01892af6-8270-7ced-86c1-929b50dadcb5";

    fn session(name: &str, busy: bool) -> agent_pane::Session {
        agent_pane::Session {
            name: name.into(),
            id: Some(ID.into()),
            running: true,
            busy,
            ..Default::default()
        }
    }

    fn said(at: &str, voice: Voice, item: Option<i64>, body: &str) -> agent_log::Turn {
        agent_log::Turn {
            at: at.into(),
            voice,
            item,
            body: body.into(),
        }
    }

    fn write(desk: &mut Desk, text: &str) {
        desk.key(KeyEvent::from(KeyCode::Enter));
        for c in text.chars() {
            press(desk, c);
        }
        desk.key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(desk.mode, Mode::Desk, "{}", desk.status);
    }

    #[cfg(unix)]
    #[test]
    fn standalone_desk_previews_new_requests_and_inbox_without_a_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.json");
        let mut store = Sqlite::open(&dir.path().join("test.db")).unwrap();
        store.add_with_body("existing", "", "user").unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        assert!(agent::Config::work_default(&path).unwrap().is_none());
        std::fs::write(
            &path,
            serde_json::json!({
                "provider":"codex", "executable":std::env::current_exe().unwrap(),
                "workspace":dir.path(), "inbox_review":true, "background":true,
                "workspaces":[{"name":"app","path":dir.path().join("project"),"worktree":true,"worker":true}]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("project")).unwrap();
        desk.agent_config = agent::Config::work_default(&path).unwrap();
        for invalid in ["/work", "/work app", "/work missing do something"] {
            assert!(desk.tell_agent(&Who::Intake, invalid).is_err());
        }
        desk.tick(Instant::now());
        assert_eq!(desk.mode, Mode::Desk);
        press(&mut desk, '0');
        assert_eq!(desk.picked_agent().unwrap().who, Who::Intake);
        press(&mut desk, 'N');
        desk.paste("new request");
        desk.key(KeyEvent::from(KeyCode::Enter));
        let Mode::SendConfirm(item, prompt) = &desk.mode else {
            panic!("{}", desk.status)
        };
        let request = item.id;
        assert_eq!(item.planning.source.as_deref(), Some("lazygtd:request"));
        assert!(prompt.contains("new request"));
        desk.key(KeyEvent::from(KeyCode::Esc));
        assert!(desk.store.show(request).unwrap().pending_message);
        assert_eq!(desk.picked_agent().unwrap().who, Who::Run(request));
        desk.key(KeyEvent::from(KeyCode::Esc));
        let body = format!("{}last note", "context\n".repeat(50));
        let inbox = desk
            .store
            .add_with_body("new inbox", &body, "user")
            .unwrap();
        desk.reload().unwrap();
        desk.tick(Instant::now());
        let Mode::SendConfirm(item, prompt) = &desk.mode else {
            panic!("{}", desk.status)
        };
        assert_eq!(item.id, inbox.id);
        assert!(prompt.contains(dispatcher::INBOX_REVIEW) && prompt.contains(&body));
        let expected = prompt.clone();
        view_text(&mut desk, 80, 32);
        assert!(!desk.can_confirm);
        for _ in 0..6 {
            press(&mut desk, ' ');
            let screen = view_text(&mut desk, 80, 32).join("\n");
            if desk.can_confirm {
                assert!(screen.contains("last note"), "{screen}");
                break;
            }
        }
        assert!(desk.can_confirm);
        view_text(&mut desk, 78, 30);
        assert!(!desk.can_confirm);
        desk.key(KeyEvent::from(KeyCode::Esc));
        desk.tick(Instant::now());
        assert_eq!(desk.mode, Mode::Desk);
        assert!(desk.store.conversation(inbox.id).unwrap().is_empty());
        let run = desk
            .store
            .start_run(inbox.id, inbox.revision, "codex")
            .unwrap();
        assert_eq!(desk.store.run_input(run).unwrap(), expected);
        desk.store.finish_run(run, "review", "suggestion").unwrap();
        let turns = desk.store.conversation(inbox.id).unwrap();
        assert_eq!(turns[0].body, dispatcher::INBOX_REVIEW);
        assert_eq!(turns[1].body, "suggestion");
        desk.reload().unwrap();
        press(&mut desk, '0');
        press(&mut desk, 'N');
        desk.paste("/work app add a test");
        desk.key(KeyEvent::from(KeyCode::Enter));
        let Mode::SendConfirm(item, prompt) = &desk.mode else {
            panic!("{}", desk.status)
        };
        assert_eq!(item.planning.workspace.as_deref(), Some("app"));
        assert_eq!(item.title, "add a test");
        assert!(!prompt.contains("/work"));
        let screen = view_text(&mut desk, 135, 50).join("\n");
        assert!(
            screen.contains("codex/lazygtd-") && screen.contains("workspace-write"),
            "{screen}"
        );
        assert!(!dir.path().join("worktrees").exists());
    }

    #[cfg(unix)]
    #[test]
    fn written_words_skip_the_confirmation_only_when_configured() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let exe = dir.path().join("codex");
        fs::write(
            &exe,
            r#"#!/bin/sh
cat > prompt
echo '{"type":"item.completed","item":{"type":"agent_message","text":"answer"}}'
echo '{"type":"turn.completed"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("agent.json");
        let mut config =
            serde_json::json!({"provider":"codex","executable":exe,"workspace":dir.path()});
        fs::write(&path, config.to_string()).unwrap();
        assert!(agent::Config::load(&path).unwrap().confirm_send);
        config["confirm_send"] = false.into();
        fs::write(&path, config.to_string()).unwrap();

        let mut store = Sqlite::open(&db).unwrap();
        let item = store.add_with_body("task", "", "user").unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.profile_path = Some(db);
        desk.agent_config = Some(agent::Config::load(&path).unwrap());
        desk.focus_item(item.id);
        // Asking to see the text still shows it and sends nothing.
        press(&mut desk, 's');
        assert!(matches!(desk.mode, Mode::SendConfirm(..)));
        desk.key(KeyEvent::from(KeyCode::Esc));
        assert!(desk.outgoing.is_none());

        write(&mut desk, "direct request");
        let start = Instant::now();
        assert!(desk.outgoing.is_some(), "{}", desk.status);
        while desk.outgoing.is_some() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
            desk.tick(Instant::now());
        }
        let prompt = fs::read_to_string(dir.path().join("prompt")).unwrap();
        assert!(prompt.contains("direct request"), "{prompt}");
        assert!(!desk.store.show(item.id).unwrap().pending_message);
    }

    #[cfg(unix)]
    #[test]
    fn inbox_auto_starts_only_items_the_user_added_once_each() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let exe = dir.path().join("codex");
        fs::write(
            &exe,
            r#"#!/bin/sh
cat >> prompt
echo '{"type":"item.completed","item":{"type":"agent_message","text":"answer"}}'
echo '{"type":"turn.completed"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("agent.json");
        let mut config = serde_json::json!({"provider":"codex","executable":exe,
            "workspace":dir.path(),"inbox_auto":true,"inbox_review":true});
        fs::write(&path, config.to_string()).unwrap();
        assert!(agent::Config::load(&path).is_err());
        config.as_object_mut().unwrap().remove("inbox_review");
        fs::write(&path, config.to_string()).unwrap();

        let mut store = Sqlite::open(&db).unwrap();
        let mut add = |title: &str, actor: &str| {
            let body = format!("{title} body");
            store.add_with_body(title, &body, actor).unwrap()
        };
        let watched = add("from outside", "agent:lazygtd-watch");
        let first = add("first", "user");
        let second = add("second", "user");
        let later = add("later", "user");
        store
            .move_to(later.id, later.revision, "someday", "user")
            .unwrap();
        // A busy slot leaves the items untouched.
        assert!(store.queue_inbox_start(0).unwrap().is_none());
        assert!(store.conversation(first.id).unwrap().is_empty());

        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.profile_path = Some(db);
        desk.agent_config = Some(agent::Config::load(&path).unwrap());
        let mut now = Instant::now();
        for _ in 0..4 {
            now += BACKGROUND_POLL;
            desk.tick(now);
            assert_eq!(desk.mode, Mode::Desk);
            let start = Instant::now();
            while desk.outgoing.is_some() {
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(10));
                desk.tick(now);
            }
        }
        for id in [first.id, second.id] {
            let turns = desk.store.conversation(id).unwrap();
            assert_eq!(turns.len(), 2, "{}", desk.status);
            assert_eq!(turns[0].body, dispatcher::INBOX_START);
            assert_eq!(turns[1].body, "answer");
        }
        for id in [watched.id, later.id] {
            assert!(desk.store.conversation(id).unwrap().is_empty());
        }
        let prompt = fs::read_to_string(dir.path().join("prompt")).unwrap();
        assert!(prompt.contains("first body") && prompt.contains("second body"));
        assert_eq!(prompt.matches(dispatcher::INBOX_START).count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn pending_items_can_be_picked_and_sent_directly_after_reopening_with_codex() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let mut store = Sqlite::open(&db).unwrap();
        let first = store.add_with_body("first", "", "user").unwrap();
        let second = store.add_with_body("second", "", "user").unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        for id in [first.id, second.id] {
            desk.focus_item(id);
            write(&mut desk, &format!("request {id}"));
            assert!(desk.status.contains("未送信") && desk.status.contains("--agent-config"));
        }
        assert_eq!(desk.agent_rows().len(), 2);
        drop(desk);

        let exe = dir.path().join("codex");
        fs::write(
            &exe,
            r#"#!/bin/sh
test "$LAZYGTD_ITEM" = 2 || exit 1
cat > prompt
echo '{"type":"item.completed","item":{"type":"agent_message","text":"answer"}}'
echo '{"type":"turn.completed"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("agent.json");
        fs::write(
            &path,
            serde_json::json!({"provider":"codex","executable":exe,"workspace":dir.path()})
                .to_string(),
        )
        .unwrap();
        let mut desk = Desk::new(Box::new(Sqlite::open(&db).unwrap()), false).unwrap();
        desk.profile_path = Some(db);
        desk.agent_config = Some(agent::Config::load(&path).unwrap());
        press(&mut desk, '0');
        press(&mut desk, 'j');
        let screen = view_text(&mut desk, 150, 50).join("\n");
        assert!(
            screen.contains("codex #2") && screen.contains("request 2"),
            "{screen}"
        );
        assert!(!screen.contains("窓口") && !screen.contains("--watch-agents"));
        press(&mut desk, 's');
        desk.key(KeyEvent::from(KeyCode::Esc));
        assert!(desk.store.show(2).unwrap().pending_message);
        assert!(!dir.path().join("prompt").exists());
        press(&mut desk, 's');
        let screen = view_text(&mut desk, 150, 50).join("\n");
        assert!(desk.can_confirm && screen.contains("request 2"), "{screen}");
        press(&mut desk, 'y');
        let start = Instant::now();
        while desk.outgoing.is_some() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
            desk.tick(Instant::now());
        }
        assert!(desk.store.show(1).unwrap().pending_message);
        assert_eq!(desk.picked().map(|item| item.id), Some(2));
        assert!(desk.status.contains("返事が届きました"), "{}", desk.status);
        assert_eq!(
            desk.store.conversation(2).unwrap().last().unwrap().body,
            "answer"
        );
    }

    /// A desk with a worker on an item, a busy one on none, and the
    /// orchestrator.
    fn desk() -> (Desk, i64) {
        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic job", "", "user").unwrap();
        let item = store
            .move_to(item.id, item.revision, "next", "user")
            .unwrap();
        let item = store
            .instruct(item.id, item.revision, "worker: impl-a", "user")
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_watch = Some(agent_pane::Watch::for_test());
        // Keep the supplied listing for the next ticks instead of polling a real CLI.
        desk.agent_polled = Some(Instant::now());
        desk.agent_list = Some(Ok(vec![
            session(ORCHESTRATOR, false),
            session("impl-a", true),
            session("impl-b", true),
        ]));
        desk.reload().unwrap();
        (desk, item.id)
    }

    fn pick(desk: &mut Desk, name: &str) {
        for _ in 0..4 {
            if desk.agents.who.as_ref().map(agent_name).as_deref() == Some(name) {
                return;
            }
            press(desk, 'j');
        }
        panic!("{name} is not listed");
    }

    #[test]
    fn zero_focuses_the_agents_and_task_keys_find_no_task() {
        let (mut desk, item) = desk();
        desk.select(NEXT);
        press(&mut desk, '0');
        let mut names = Vec::new();
        for _ in 0..4 {
            names.push(agent_name(desk.agents.who.as_ref().unwrap()));
            press(&mut desk, 'j');
        }
        assert_eq!(names, ["impl-a", "impl-b", "窓口", "impl-a"]);
        press(&mut desk, 'k');
        let before = desk.store.show(item).unwrap().revision;
        for key in ['x', 'a', 'f', 'e', 'i', 't', 'y', 'n', 'o', 'm'] {
            press(&mut desk, key);
            assert_eq!(desk.mode, Mode::Desk, "{key}");
        }
        assert_eq!(desk.store.show(item).unwrap().revision, before);
        // Esc goes back to the box; a number picks one.
        desk.key(KeyEvent::from(KeyCode::Esc));
        assert!(!desk.agents.on && desk.selected_box == NEXT && desk.picked().is_some());
        press(&mut desk, '0');
        press(&mut desk, '4');
        assert!(!desk.agents.on && desk.selected_box == WAITING);
        // g opens the item of the picked agent.
        press(&mut desk, '0');
        pick(&mut desk, "impl-a");
        press(&mut desk, 'g');
        assert_eq!(desk.picked().map(|i| i.id), Some(item));
    }

    #[test]
    fn details_shows_the_log_and_the_stores_words_once_in_order() {
        let (mut desk, item) = desk();
        press(&mut desk, '0');
        pick(&mut desk, "impl-a");
        write(&mut desk, "Use the synthetic way");
        assert!(desk.agents.on, "the focus stays on the agents");
        let screen = view_text(&mut desk, 160, 50).join("\n");
        assert!(screen.contains("▌ ◌ 自分（未送信）"), "{screen}");

        let through = desk.store.conversation(item).unwrap()[0].id;
        desk.store.deliver(item, through, "impl-a").unwrap();
        let to = Voice::Agent(Some(ORCHESTRATOR.into()));
        let log = agent_log::Log {
            turns: vec![
                said(
                    "2020-01-01T00:00:00Z",
                    Voice::Other(ORCHESTRATOR.into()),
                    None,
                    "The request",
                ),
                said(
                    "2999-01-01T00:00:00Z",
                    Voice::User,
                    Some(item),
                    "Use the synthetic way",
                ),
                said("2999-01-01T00:00:01Z", to, None, "A report"),
            ],
            last: Some(("2020-01-01T00:00:00Z".into(), Some("Bash".into()))),
            ..Default::default()
        };
        desk.agents.log = Some((ID.into(), Ok(log)));
        desk.reload().unwrap();
        let row = desk.picked_agent().unwrap();
        let detail = desk.agent_detail(&row);
        let spin = Handling::Working.mark(desk.spin);
        let labels: Vec<_> = detail
            .turns
            .iter()
            .map(|(user, l, _)| (*user, l.as_str()))
            .collect();
        let mine = format!("{spin}自分（impl-a に届けた）");
        assert_eq!(
            labels,
            [
                (false, "窓口 → impl-a"),
                (true, mine.as_str()),
                (false, "impl-a → 窓口"),
                (false, "impl-a（いま）"),
            ]
        );
        assert!(
            detail.turns[3].2.contains("（Bash）"),
            "{:?}",
            detail.turns[3]
        );

        // A reply on screen counts as read once the user moves off it, at
        // least READ_AFTER later; staying on it does not read it.
        let rev = desk.store.show(item).unwrap().revision;
        desk.store
            .reply(item, rev, "Synthetic reply", "agent")
            .unwrap();
        desk.reload().unwrap();
        let screen = view_text(&mut desk, 160, 50).join("\n");
        assert!(screen.contains("│ ● エージェント"), "{screen}");
        let now = Instant::now();
        desk.observe_read(now);
        desk.observe_read(now + Duration::from_secs(60));
        assert!(desk.store.show(item).unwrap().unread_reply);
        // Scrolled out of the log, the reply is still open: its agent is.
        desk.agents.seen = None;
        desk.observe_read(now + Duration::from_secs(61));
        assert!(desk.store.show(item).unwrap().unread_reply);
        desk.leave_agents();
        desk.observe_read(now + Duration::from_secs(62));
        assert!(!desk.store.show(item).unwrap().unread_reply);

        // A log that cannot be read leaves the store's words.
        desk.agents.log = Some((ID.into(), Err("synthetic failure".into())));
        let detail = desk.agent_detail(&row);
        assert!(detail.title.contains("synthetic failure"));
        assert_eq!(detail.turns.len(), 3);
    }

    #[test]
    fn a_reply_scrolled_out_of_the_log_stays_unread() {
        let (mut desk, item) = desk();
        let rev = desk.store.show(item).unwrap().revision;
        desk.store
            .reply(item, rev, "Synthetic reply", "agent")
            .unwrap();
        desk.reload().unwrap();
        press(&mut desk, '0');
        pick(&mut desk, "impl-a");
        let log = agent_log::Log {
            turns: vec![said(
                "2999-01-01T00:00:00Z",
                Voice::Agent(None),
                None,
                &"- row\n".repeat(200),
            )],
            ..Default::default()
        };
        desk.agents.log = Some((ID.into(), Ok(log)));
        view_text(&mut desk, 160, 50);
        assert_eq!(desk.agents.seen, None);
        assert_eq!(desk.detail_scroll, desk.detail_max, "opens at the end");
        desk.detail_scroll = 0;
        view_text(&mut desk, 160, 50);
        assert!(desk.agents.seen.is_some());
        assert_eq!(desk.detail_scroll, 0, "scrolled up, it stays there");
    }

    #[test]
    fn words_to_an_agent_without_an_item_make_one_the_orchestrator_can_forward() {
        let (mut desk, _) = desk();
        press(&mut desk, '0');
        pick(&mut desk, "impl-b");
        write(&mut desk, "Stop there");
        write(&mut desk, "and report");
        let item = desk.open.last().unwrap().clone();
        assert_eq!(item.title, "impl-b への指示: Stop there");
        assert_eq!(bound_worker(&item.instructions), Some("impl-b"));
        assert_eq!(
            (item.box_id.as_str(), item.assignee.as_str()),
            ("waiting", "agent")
        );
        assert!(item.pending_message && item.agent_turn);
        assert_eq!(desk.store.conversation(item.id).unwrap().len(), 2);

        // The orchestrator's words go onto one item of its own, bound to no
        // worker, until that is closed.
        pick(&mut desk, "窓口");
        write(&mut desk, "Hello");
        write(&mut desk, "Again");
        let talk = desk.open.last().unwrap().clone();
        assert_ne!(talk.id, item.id);
        assert_eq!(
            (talk.title.as_str(), talk.box_id.as_str()),
            ("窓口との会話", "reference")
        );
        assert_eq!(talk.instructions, "");
        assert_eq!(desk.store.conversation(talk.id).unwrap().len(), 2);
        desk.store.done(talk.id, talk.revision, "user").unwrap();
        desk.reload().unwrap();
        write(&mut desk, "New");
        assert!(desk.open.last().unwrap().id > talk.id);
    }

    #[test]
    fn an_agent_that_leaves_hands_over_the_focus_but_not_while_typing() {
        let (mut desk, _) = desk();
        press(&mut desk, '0');
        pick(&mut desk, "impl-b");
        desk.key(KeyEvent::from(KeyCode::Enter));
        desk.agent_list = Some(Ok(vec![session("impl-a", true)]));
        desk.tick(Instant::now());
        assert_eq!(
            desk.mode,
            Mode::Tell(Who::Worker("impl-b".into()), Draft::default())
        );
        desk.key(KeyEvent::from(KeyCode::Esc));
        desk.tick(Instant::now());
        assert_eq!(desk.agents.who, Some(Who::Worker("impl-a".into())));
        assert!(desk.status.contains("impl-b"), "{}", desk.status);
    }
}
