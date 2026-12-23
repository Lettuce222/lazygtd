mod agent;
mod agent_desk;
mod agent_log;
mod agent_pane;
mod approval_hook;
mod approval_server;
mod background;
mod backup;
mod claude_review;
mod cli;
mod clipboard;
mod db_file;
mod dispatcher;
mod draft;
mod float_term;
mod links;
mod local_files;
mod planning;
mod pr_watch;
mod progress;
mod pty;
mod questions;
mod reexec;
mod render;
mod review_agent;
mod sessions;
mod store;
mod talk;
mod update;

use draft::Draft;
#[cfg(test)]
use store::Sqlite;
use store::{Item, Store, StoreError};

use std::{
    collections::BTreeMap,
    env, io,
    path::PathBuf,
    process::ExitCode,
    sync::mpsc,
    time::{Duration, Instant},
};

use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, Borders, Clear, List, ListItem, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
};

const BOXES: [&str; 6] = [
    "Inbox",
    "次の行動",
    "プロジェクト",
    "連絡待ち",
    "いつか",
    "資料",
];
const DISPLAY_BOX_IDS: [&str; BOXES.len()] = [
    "inbox",
    "next",
    "projects",
    "waiting",
    "someday",
    "reference",
];
const INBOX: usize = 0;
const NEXT: usize = 1;
const WAITING: usize = 3;
/// The width of most popups.
const POPUP_WIDTH: u16 = 64;
/// The size of the large popups (Add Inbox item, a question and its typed
/// answer): twice as wide and three times as tall as the others, so a long
/// item is typed and a long question read without cramped wrapping.
const LARGE_POPUP: (u16, u16) = (POPUP_WIDTH * 2, 33);

/// Whether the user is the one to move this open item next. Writing to the
/// agent passes the turn to it until it replies or hands back.
/// `awaiting_approval`: a live approval or a waiting question is on it, for
/// the user to answer even while the agent has the turn.
fn users_turn(item: &Item, today: &str, awaiting_approval: bool) -> bool {
    if awaiting_approval {
        return true;
    }
    if item.agent_turn {
        return false;
    }
    item.box_id == "review"
        || item.agent_review
        || item.planning.your_turn.is_some()
        || item.unread_reply
        || !planning::review_reasons(&item.planning, &item.box_id, today).is_empty()
        || (display_box(&item.box_id) == NEXT && item.assignee != "agent")
}

fn display_box(id: &str) -> usize {
    if matches!(id, "review" | "desk") {
        return NEXT;
    }
    DISPLAY_BOX_IDS
        .iter()
        .position(|box_id| *box_id == id)
        .unwrap_or(INBOX)
}

const BG: Color = Color::Rgb(36, 40, 59);
const TEXT: Color = Color::Rgb(192, 202, 245);
const BLUE: Color = Color::Rgb(122, 162, 247);
const GREEN: Color = Color::Rgb(158, 206, 106);
const FOCUS: Style = Style::new().fg(GREEN).add_modifier(Modifier::BOLD);
const SELECTED: Style = Style::new().fg(BG).bg(TEXT);
const BASE: Style = Style::new().fg(TEXT).bg(BG);
const DIM: Style = Style::new().fg(Color::Rgb(115, 122, 162)).bg(BG);
const MIN_WIDTH: u16 = 66;
const MIN_HEIGHT: u16 = 27;

#[derive(Default, PartialEq, Debug)]
enum Mode {
    #[default]
    Desk,
    Help,
    Add(Draft),
    Move(Item),
    Instruct(Item, Draft),
    EditBody(Item, Draft),
    Filter(Draft),
    Compose(Item, Draft),
    /// A message to an agent that holds no item to write it on.
    Tell(agent_pane::Who, Draft),
    Plan(Item, Draft),
    Steps(i64, usize),
    StepInput(i64, usize, bool, Draft),
    Question(i64),
    LiveReview,
    /// A typed answer: the question, whether it is a permission's reason,
    /// whether Esc goes back to the question popup, and the text.
    QuestionText(i64, bool, bool, Draft),
    SendConfirm(Item, String),
    Artifacts,
    /// Done and archived items, newest first, read-only.
    Closed(Vec<Item>, usize),
    /// The code in Details, to pick one for the floating terminal.
    Commands(Vec<String>, usize),
    /// The floating terminal (`Desk::terminal`) has the keys.
    Terminal,
}

/// How long the TUI waits for input before it looks around and redraws.
const REDRAW: Duration = Duration::from_millis(250);
/// How often the TUI checks background sessions.
const BACKGROUND_POLL: Duration = Duration::from_secs(10);
/// How often the Agents pane reads the agent CLI's session list.
const AGENT_POLL: Duration = Duration::from_secs(5);
/// How long an unread reply must stay open before moving off it reads it.
const READ_AFTER: Duration = Duration::from_secs(5);

/// Rows one notch of the mouse wheel scrolls Details or a question.
const WHEEL_ROWS: u16 = 3;

/// What a row of a box list is, for a click on it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum RowTarget {
    /// A live approval: a click opens it.
    LiveReview,
    /// A waiting question in Next Actions: a click focuses it.
    Question(i64),
    /// The task at this index of the box.
    Item(usize),
}

/// A place the cursor stops on in a box: a question on its own row, a task
/// row, or one of the questions asked on the task at that row (Next
/// Actions shows them in that task's row, one stop each).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Question(i64),
    Row(usize),
    Asked(usize, i64),
}

/// Where the last frame drew what a click can land on, so a mouse event
/// maps to what was on screen. Empty while the terminal is too small.
#[derive(Default)]
struct Hits {
    boxes: [Rect; BOXES.len()],
    /// Per box: what each row inside its border is.
    lists: [Vec<RowTarget>; BOXES.len()],
    detail: Rect,
    /// What Details showed, to find the link under a click.
    detail_text: DetailText,
    /// The question in the popup, to find the link under a click.
    question: Option<QuestionText>,
    compose: Rect,
    /// The popup on top; a click outside it does nothing.
    popup: Option<Rect>,
    /// The input field being typed in.
    field: Option<Rect>,
    /// The Agents pane, and the agent on each of its rows.
    agents: Rect,
    agent_rows: Vec<agent_pane::Who>,
}

/// The text Details shows: the item's summary, then its conversation.
#[derive(Default)]
struct DetailText {
    title: String,
    /// Per message: whether the user wrote it, who, and what.
    turns: Vec<(bool, String, String)>,
    /// A focused question, drawn above its item, if any.
    question: Option<QuestionText>,
    /// The explanation in that question, for the code in it.
    question_body: String,
}

/// A question's screen as it is drawn, and once more with each link and each
/// piece of code in a colour of its own, to tell what was clicked.
#[derive(Clone)]
struct QuestionText {
    lines: Vec<Line<'static>>,
    tagged: Vec<Line<'static>>,
    links: render::Links,
    /// The question and the sha256 of the draft it shows.
    shown: Option<(i64, String)>,
}

impl QuestionText {
    /// What is drawn at `at` inside an `area` scrolled by `scroll` rows.
    fn target_at(&self, area: Rect, scroll: u16, at: Position) -> Option<render::Target> {
        let paragraph = Paragraph::new(self.tagged.clone())
            .style(BASE)
            .wrap(Wrap { trim: false });
        target_under(paragraph, &self.links, area, scroll, at)
    }
}

/// What a `paragraph` drawn with tagging `links` has at `at` inside an
/// `area` scrolled by `scroll` rows.
fn target_under(
    paragraph: Paragraph<'static>,
    links: &render::Links,
    area: Rect,
    scroll: u16,
    at: Position,
) -> Option<render::Target> {
    if !area.contains(at) {
        return None;
    }
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    ratatui::widgets::Widget::render(paragraph.scroll((scroll, 0)), area, &mut buffer);
    links.target(buffer.cell(at)?.fg).cloned()
}

impl DetailText {
    /// The code Details shows, once each: the latest message first, and
    /// from its top within a message.
    fn codes(&self) -> Vec<String> {
        // A focused question's code first, then its task's, if shown.
        let question = self
            .question
            .is_some()
            .then_some(self.question_body.as_str());
        let turns = self.turns.iter().rev().map(|(_, _, body)| body.as_str());
        let texts: Vec<&str> = question
            .into_iter()
            .chain(turns)
            .chain([self.title.as_str()])
            .collect();
        let mut codes: Vec<String> = Vec::new();
        for code in texts.into_iter().flat_map(render::codes) {
            if !code.trim().is_empty() && !codes.contains(&code) {
                codes.push(code);
            }
        }
        codes
    }

    fn paragraph(&self, width: u16, links: &mut render::Links) -> Paragraph<'static> {
        // A focused question first, as it is; the task it was asked on (if
        // any) below a rule.
        let mut styles: Vec<Line<'static>> = Vec::new();
        if let Some(question) = &self.question {
            let lines = if links.is_tagging() {
                &question.tagged
            } else {
                &question.lines
            };
            styles.extend(lines.iter().cloned());
            if self.title.is_empty() && self.turns.is_empty() {
                return Paragraph::new(styles)
                    .style(BASE)
                    .wrap(Wrap { trim: false });
            }
            styles.push(Line::default());
            styles.push(Line::styled(
                "─".repeat(usize::from(width)),
                Style::new().fg(Color::Rgb(115, 122, 162)),
            ));
        }
        styles.extend(render::markdown_links(&self.title, width, links));
        if !self.turns.is_empty() {
            let turns: Vec<_> = self
                .turns
                .iter()
                .map(|(user, label, body)| render::Turn {
                    user: *user,
                    label,
                    body,
                })
                .collect();
            styles.push(Line::default());
            styles.extend(render::conversation(&turns, width, links));
        }
        Paragraph::new(Text::from(styles))
            .style(BASE)
            .wrap(Wrap { trim: false })
    }

    /// The link or code drawn at `(x, y)` of a Details area `width` by
    /// `height` scrolled by `scroll` rows. Details is drawn again with each
    /// link and each piece of code in its own colour, wrapped the same way,
    /// and the cell's colour names it.
    fn target_at(
        &self,
        width: u16,
        height: u16,
        scroll: u16,
        (x, y): (u16, u16),
    ) -> Option<render::Target> {
        // A question's tags come first; the task below it adds its own.
        let mut links = self
            .question
            .as_ref()
            .map_or_else(render::Links::tagging, |q| q.links.clone());
        let paragraph = self.paragraph(width, &mut links);
        let area = Rect::new(0, 0, width, height);
        target_under(paragraph, &links, area, scroll, Position::new(x, y))
    }

    /// The text from `from` to `to` (rows of the whole text, columns inside
    /// the border, both ends included) as Details draws it `width` wide: one
    /// line per row, without trailing blanks or the conversation's bars.
    fn selected_text(&self, width: u16, from: (usize, u16), to: (usize, u16)) -> String {
        let paragraph = self.paragraph(width, &mut render::Links::default());
        let rows = paragraph
            .line_count(width.max(1))
            .min(usize::from(u16::MAX));
        let area = Rect::new(0, 0, width, rows as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(paragraph, area, &mut buffer);
        // Rows of the conversation start with a bar two cells wide.
        // Below a question: its rows, a blank one and the rule.
        let above = self.question.as_ref().map_or(0, |question| {
            Paragraph::new(question.lines.clone())
                .wrap(Wrap { trim: false })
                .line_count(width.max(1))
                + 2
        });
        let bars_from = if !self.turns.is_empty() {
            above
                + Paragraph::new(render::markdown(&self.title, width))
                    .wrap(Wrap { trim: false })
                    .line_count(width.max(1))
                + 1
        } else {
            usize::MAX
        };
        let mut lines = Vec::new();
        for row in from.0..=to.0.min(rows.saturating_sub(1)) {
            let first = if row == from.0 { from.1 } else { 0 };
            let first = if row >= bars_from {
                first.max(2)
            } else {
                first
            };
            let last = if row == to.0 { to.1 } else { u16::MAX };
            let mut line = String::new();
            let mut x = 0;
            while x < width {
                let symbol = buffer.cell((x, row as u16)).map_or(" ", |c| c.symbol());
                if (first..=last).contains(&x) {
                    line.push_str(symbol);
                }
                x += u16::try_from(unicode_width::UnicodeWidthStr::width(symbol))
                    .unwrap_or(1)
                    .max(1);
            }
            lines.push(line.trim_end().to_owned());
        }
        lines.join("\n")
    }
}

/// A drag over Details: where it started and where it is now, as (row of the
/// whole text, column inside the border).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Selection {
    anchor: (usize, u16),
    head: (usize, u16),
}

impl Selection {
    fn span(self) -> ((usize, u16), (usize, u16)) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    fn contains(self, at: (usize, u16)) -> bool {
        let (from, to) = self.span();
        (from..=to).contains(&at)
    }
}

struct Desk {
    entries: [Vec<Item>; BOXES.len()],
    store: Box<dyn Store>,
    demo: bool,
    status: String,
    selected_box: usize,
    selected_row: usize,
    query: String,
    detail_scroll: u16,
    detail_page: u16,
    detail_max: u16,
    mock_due: BTreeMap<i64, Instant>,
    /// The unread reply open now (item, last unread message) and since when.
    reading: Option<(i64, i64, Instant)>,
    /// Items whose reply was read in this session, the latest first: they
    /// lead the read rows of their box until lazygtd restarts.
    read_order: Vec<i64>,
    /// The last key, click or paste, to replace the TUI only when idle.
    last_input: Option<Instant>,
    today: String,
    questions: Vec<questions::Question>,
    profile_path: Option<PathBuf>,
    agent_config: Option<agent::Config>,
    /// `--on-approval`: the hook approvals go to, before the agent config's.
    on_approval: Option<PathBuf>,
    pr_watcher: Option<pr_watch::Watcher>,
    review_settings: Option<review_agent::Settings>,
    live_review: Option<review_agent::Notice>,
    review_rx: Option<mpsc::Receiver<review_agent::Notice>>,
    note_visible: bool,
    outgoing: Option<mpsc::Receiver<String>>,
    /// A background-session check in flight, and when the last one started.
    polling: Option<mpsc::Receiver<String>>,
    last_poll: Option<Instant>,
    /// The send question whose draft is on screen, with that draft's sha256.
    shown_draft: Option<(i64, String)>,
    last_dispatch: Option<Instant>,
    /// Existing Inbox entries are reviewed on demand. Only prompt once
    /// for each item added while this TUI is running.
    inbox_seen: i64,
    progress_cache: std::cell::RefCell<Option<(i64, Instant, Option<String>)>>,
    can_confirm: bool,
    send_offset: u16,
    send_next: Option<u16>,
    edit_request: Option<Item>,
    /// A viewer for a clicked link, to run in this terminal.
    run_request: Option<links::Command>,
    question_scroll: u16,
    question_end: u16,
    /// Lines Space, PageDown and Ctrl+D scroll a question by: what the popup
    /// last showed, less two lines kept for context.
    question_page: u16,
    /// 1 was pressed on an approval not read to its end yet.
    question_nudged: bool,
    /// The question focused in Next Actions (answered there with y/n/o),
    /// and its place in the list, to focus the next one once it is answered.
    focused_question: Option<i64>,
    /// The task the focused question was asked on, while Next Actions
    /// shows it in that task's row.
    focused_task: Option<i64>,
    focus_slot: usize,
    /// The focused question Details has shown down to its last line.
    question_read: Option<i64>,
    /// y was pressed on the focused question before it was read to its end.
    inline_nudged: bool,
    /// n was pressed once on this question; a second n answers it.
    pending_no: Option<i64>,
    /// Advances once per redraw tick so the "being handled" mark spins.
    spin: usize,
    /// Where the left button went down in Details (on screen, and in the
    /// text), until it comes up: a click if it did not move, else a drag.
    press: Option<(Position, (usize, u16))>,
    /// A press on a link in the question popup, until the button comes up.
    popup_press: Option<(Position, render::Target)>,
    /// What a drag in Details went over; drawn reversed until the next
    /// click or key.
    selection: Option<Selection>,
    /// Copies text and says where it went (the clipboard, outside tests).
    copier: fn(&str) -> Result<&'static str, String>,
    /// Whether the TUI asks the terminal for clicks and the wheel. Off lets
    /// the terminal (or tmux) select text with a plain drag.
    mouse: bool,
    hits: Hits,
    /// Every open item, for the Agents pane.
    open: Vec<Item>,
    /// `--watch-agents`: the CLI whose session list the Agents pane reads,
    /// the last list or why it could not be read, a listing in flight, and
    /// when the last one started.
    agent_watch: Option<agent_pane::Watch>,
    agent_list: Option<Result<Vec<agent_pane::Session>, String>>,
    agent_rx: Option<mpsc::Receiver<Result<Vec<agent_pane::Session>, String>>>,
    agent_polled: Option<Instant>,
    /// An item the Agents pane holds, picked from the pane: it stays under
    /// Waiting For while it is the selection, so Details can show it.
    pinned: Option<i64>,
    /// `0`: the Agents pane has the focus instead of a box.
    agents: agent_desk::AgentFocus,
    /// The floating terminal, while it is open.
    terminal: Option<float_term::Terminal>,
    /// The whole screen as of the last frame.
    screen_area: Rect,
    mode: Mode,
}

impl Desk {
    #[cfg(test)]
    fn demo() -> Self {
        let mut desk = Self::new(Box::new(Sqlite::demo().unwrap()), true).unwrap();
        desk.copier = |_| Ok("テスト");
        desk
    }

    fn new(store: Box<dyn Store>, demo: bool) -> Result<Self, StoreError> {
        let mut desk = Self {
            entries: std::array::from_fn(|_| Vec::new()),
            store,
            demo,
            status: String::new(),
            selected_box: 0,
            selected_row: 0,
            query: String::new(),
            detail_scroll: 0,
            detail_page: 12,
            detail_max: 0,
            mock_due: BTreeMap::new(),
            spin: 0,
            reading: None,
            read_order: Vec::new(),
            last_input: None,
            today: String::new(),
            questions: Vec::new(),
            profile_path: None,
            agent_config: None,
            on_approval: None,
            pr_watcher: None,
            review_settings: None,
            live_review: None,
            review_rx: None,
            note_visible: false,
            outgoing: None,
            polling: None,
            last_poll: None,
            shown_draft: None,
            last_dispatch: None,
            inbox_seen: 0,
            progress_cache: std::cell::RefCell::new(None),
            can_confirm: false,
            send_offset: 0,
            send_next: None,
            edit_request: None,
            run_request: None,
            press: None,
            popup_press: None,
            selection: None,
            copier: clipboard::copy,
            question_scroll: 0,
            question_end: u16::MAX,
            question_page: QUESTION_PAGE,
            question_nudged: false,
            focused_question: None,
            focused_task: None,
            focus_slot: 0,
            question_read: None,
            inline_nudged: false,
            pending_no: None,
            mouse: true,
            hits: Hits::default(),
            open: Vec::new(),
            agent_watch: None,
            agent_list: None,
            agent_rx: None,
            agent_polled: None,
            pinned: None,
            agents: Default::default(),
            terminal: None,
            screen_area: Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT),
            mode: Mode::Desk,
        };
        desk.questions = desk.store.questions(questions::now()).unwrap_or_default();
        desk.reload()?;
        desk.inbox_seen = desk.open.iter().map(|item| item.id).max().unwrap_or(0);
        Ok(desk)
    }

    /// Takes the waiting questions as now stored. A question that came or
    /// went on an item moves that item in or out of Next Actions, so the
    /// boxes are read again; then the focus settles (`next`: onto the one
    /// that takes an answered question's place).
    fn set_questions(&mut self, questions: Vec<questions::Question>, next: bool) {
        let on_items = |qs: &[questions::Question]| {
            let mut ids: Vec<i64> = qs.iter().filter_map(|q| q.item_id).collect();
            ids.sort_unstable();
            ids
        };
        let moved = on_items(&self.questions) != on_items(&questions);
        self.questions = questions;
        if moved && let Err(e) = self.reload() {
            self.status = e.to_string();
        }
        self.settle_focus(next);
    }

    /// "#ID 題名" of an item a question is about, or a label when it has none.
    fn question_item(&self, id: Option<i64>) -> String {
        let Some(id) = id else {
            return "項目なし".into();
        };
        let title = self
            .entries
            .iter()
            .flatten()
            .find(|item| item.id == id)
            .map(|item| item.title.clone())
            .or_else(|| self.store.show(id).ok().map(|item| item.title));
        match title {
            Some(title) => format!("#{id} {title}"),
            None => format!("#{id}"),
        }
    }

    /// The questions asked on the task with this id while Next Actions
    /// lists it: they show in its row, not as rows of their own.
    fn asked_on(&self, item: i64) -> Vec<&questions::Question> {
        if !self.entries[NEXT].iter().any(|it| it.id == item) {
            return Vec::new();
        }
        self.questions
            .iter()
            .filter(|q| q.item_id == Some(item))
            .collect()
    }

    /// Whether a question shows in its task's row in Next Actions.
    fn in_item(&self, q: &questions::Question) -> bool {
        q.item_id
            .is_some_and(|id| self.entries[NEXT].iter().any(|it| it.id == id))
    }

    /// The questions Next Actions lists as rows of their own: those without
    /// a task, or whose task it does not list.
    fn standalone(&self) -> Vec<&questions::Question> {
        self.questions.iter().filter(|q| !self.in_item(q)).collect()
    }

    /// The row Next Actions shows for each question of its own, in order:
    /// what kind it is, its item, and its title. j/k focuses it like a task
    /// row.
    fn question_rows(&self) -> Vec<String> {
        self.standalone()
            .into_iter()
            .map(|q| {
                format!(
                    "◆ {}: {}「{}」",
                    q.kind.label(),
                    self.question_item(q.item_id),
                    q.title
                )
            })
            .collect()
    }

    /// Where the cursor can stop in the selected box, top to bottom.
    fn slots(&self) -> Vec<Slot> {
        let rows = self.entries[self.selected_box].iter().enumerate();
        if self.selected_box != NEXT {
            return rows.map(|(row, _)| Slot::Row(row)).collect();
        }
        let mut slots: Vec<Slot> = self
            .standalone()
            .into_iter()
            .map(|q| Slot::Question(q.id))
            .collect();
        for (row, item) in rows {
            let asked = self.asked_on(item.id);
            if asked.is_empty() {
                slots.push(Slot::Row(row));
            } else {
                slots.extend(asked.into_iter().map(|q| Slot::Asked(row, q.id)));
            }
        }
        slots
    }

    /// The slot the cursor is on.
    fn slot(&self) -> Option<Slot> {
        let slots = self.slots();
        let at = match self.focused() {
            Some(q) => slots
                .iter()
                .position(|s| matches!(s, Slot::Question(id) | Slot::Asked(_, id) if *id == q.id)),
            None => slots.iter().position(|s| match s {
                Slot::Row(row) | Slot::Asked(row, _) => *row == self.selected_row,
                Slot::Question(_) => false,
            }),
        };
        at.map(|at| slots[at])
    }

    /// The task under the cursor; none while a question or the Agents pane
    /// has the focus, so keys that change a task never reach a hidden one.
    fn picked(&self) -> Option<&Item> {
        if self.agents.on || self.focused().is_some() {
            return None;
        }
        self.row_item()
    }

    /// The task Details shows: the one under the cursor, also while one of
    /// the questions asked on it has the focus.
    fn detail_item(&self) -> Option<&Item> {
        match self.focused() {
            Some(q) if self.in_item(q) => self.row_item(),
            Some(_) => None,
            None if self.agents.on => None,
            None => self.row_item(),
        }
    }

    /// The task at the selected row, whether or not a question has the focus.
    fn row_item(&self) -> Option<&Item> {
        self.entries[self.selected_box].get(self.selected_row)
    }

    /// The waiting question focused in Next Actions.
    fn focused(&self) -> Option<&questions::Question> {
        let id = self
            .focused_question
            .filter(|_| self.selected_box == NEXT && !self.agents.on)?;
        self.questions.iter().find(|q| q.id == id)
    }

    /// Focus a question (or the task rows with `None`). Details starts from
    /// the top and a new question must be read to its end again. A question
    /// asked on a task moves the cursor to that task's row.
    fn focus_question(&mut self, id: Option<i64>) {
        let q = id.and_then(|id| self.questions.iter().find(|q| q.id == id));
        let task = q
            .and_then(|q| q.item_id)
            .filter(|item| self.entries[NEXT].iter().any(|it| it.id == *item));
        match (q, task) {
            (Some(_), Some(task)) => {
                self.focused_task = Some(task);
                if let Some(row) = self.entries[NEXT].iter().position(|it| it.id == task) {
                    self.selected_row = row;
                }
            }
            (Some(q), None) => {
                self.focused_task = None;
                let id = q.id;
                if let Some(slot) = self.standalone().iter().position(|q| q.id == id) {
                    self.focus_slot = slot;
                }
            }
            (None, _) => self.focused_task = None,
        }
        if self.focused_question != id {
            self.detail_scroll = 0;
        }
        self.focused_question = id;
        self.question_read = None;
        self.inline_nudged = false;
        self.pending_no = None;
    }

    /// After the questions change: a focused question that was answered or
    /// expired hands the focus to the one now in its place (`next`), or to
    /// the task rows. One asked on a task hands it to the next one asked on
    /// that task, else leaves the cursor on the task.
    fn settle_focus(&mut self, next: bool) {
        let Some(id) = self.focused_question else {
            return;
        };
        if self.selected_box != NEXT {
            return self.focus_question(None);
        }
        let task_row = self
            .focused_task
            .and_then(|task| self.entries[NEXT].iter().position(|it| it.id == task));
        if let Some(row) = task_row {
            self.selected_row = row;
        }
        if self.questions.iter().any(|q| q.id == id) {
            return;
        }
        if let Some(task) = self.focused_task {
            let then = next
                .then(|| self.asked_on(task).first().map(|q| q.id))
                .flatten();
            return self.focus_question(then);
        }
        let standalone = self.standalone();
        let slot = self.focus_slot.min(standalone.len().saturating_sub(1));
        let then = next.then(|| standalone.get(slot).map(|q| q.id)).flatten();
        self.focus_question(then);
    }

    /// Move the cursor one stop. Next Actions runs through its questions,
    /// then its tasks, each question asked on a task a stop in that task's
    /// row; `wrap` goes round from the last stop to the first.
    fn move_row(&mut self, down: bool, wrap: bool) {
        let slots = self.slots();
        let len = slots.len();
        if len == 0 {
            return;
        }
        let at = self
            .slot()
            .and_then(|slot| slots.iter().position(|s| *s == slot))
            .unwrap_or(0);
        let to = match (down, wrap) {
            (true, true) => (at + 1) % len,
            (false, true) => (at + len - 1) % len,
            (true, false) => (at + 1).min(len - 1),
            (false, false) => at.saturating_sub(1),
        };
        if to == at {
            return;
        }
        self.go_to(slots[to]);
    }

    fn go_to(&mut self, slot: Slot) {
        match slot {
            Slot::Question(id) => self.focus_question(Some(id)),
            Slot::Asked(row, id) => {
                self.selected_row = row;
                self.focus_question(Some(id));
            }
            Slot::Row(row) => {
                self.focus_question(None);
                self.selected_row = row;
                self.detail_scroll = 0;
            }
        }
    }

    /// The choices y and n pick for a question in Next Actions. Approvals,
    /// sends and permissions: 1 and 2. A desk or worker question: y is the
    /// recommended choice, and n the other one only when there are two.
    fn inline_choices(
        q: &questions::Question,
    ) -> (Option<&questions::Choice>, Option<&questions::Choice>) {
        use questions::Kind::*;
        match q.kind {
            Approval | Send | Permission => (
                q.choices.iter().find(|c| c.id == 1),
                q.choices.iter().find(|c| c.id == 2),
            ),
            Desk | Worker => {
                let mut recommended = q.choices.iter().filter(|c| c.recommended);
                let yes = recommended.next().filter(|_| recommended.next().is_none());
                let no = yes
                    .filter(|_| q.choices.len() == 2)
                    .and_then(|yes| q.choices.iter().find(|c| c.id != yes.id));
                (yes, no)
            }
        }
    }

    /// y, n or o on the question focused in Next Actions; false for any
    /// other key, which also takes back a first n.
    fn answer_inline(&mut self, code: KeyCode) -> bool {
        let Some(q) = self.focused().cloned() else {
            return false;
        };
        let (yes, no) = Self::inline_choices(&q);
        let key = match code {
            KeyCode::Char(c @ ('y' | 'n' | 'o')) => c,
            _ => {
                if self.pending_no.take().is_some() {
                    self.status = "見送りを取り消しました".into();
                }
                return false;
            }
        };
        if key != 'n' {
            self.pending_no = None;
        }
        match key {
            'y' => match yes {
                Some(_) if needs_full_read(q.kind) && self.question_read != Some(q.id) => {
                    // Also shown in Details' bottom border, where the eyes are.
                    self.inline_nudged = true;
                    self.status = "まだ答えていません: Details を最後まで読むと（Space・PgDn・Ctrl+D）、y で答えられます".into();
                }
                Some(choice) => {
                    let id = choice.id;
                    self.answer(q.id, questions::Answer::Choice(id));
                }
                None => {
                    self.status = "推奨の選択肢が 1 つに決まっていません。Enter で選択肢を開き、番号で選んでください".into();
                }
            },
            'n' => {
                match no {
                    Some(choice) if self.pending_no == Some(q.id) => {
                        self.pending_no = None;
                        let id = choice.id;
                        self.answer(q.id, questions::Answer::Choice(id));
                    }
                    Some(choice) => {
                        self.pending_no = Some(q.id);
                        self.status = format!(
                            "もう一度 n で「{}」と答えます（取り消せません）。ほかのキーでやめます",
                            choice.label
                        );
                    }
                    None => {
                        self.status = "n で選ぶ選択肢がありません。Enter で選択肢を開き、番号で選んでください".into();
                    }
                }
            }
            _ => match q.kind {
                questions::Kind::Desk | questions::Kind::Worker | questions::Kind::Send => {
                    self.mode = Mode::QuestionText(q.id, false, false, Draft::default())
                }
                questions::Kind::Permission => {
                    self.mode = Mode::QuestionText(q.id, true, false, Draft::default())
                }
                questions::Kind::Approval => self.status =
                    "承認の問いには文で答えられません。y で承認するか、n を 2 回押して見送ります"
                        .into(),
            },
        }
        true
    }

    fn reload(&mut self) -> Result<(), StoreError> {
        self.today = self.store.today()?;
        let selected = self.row_item().map(|item| item.id);
        let query = self.query.to_lowercase();
        let mut entries: [Vec<Item>; BOXES.len()] = std::array::from_fn(|_| Vec::new());
        let waiting_approval = self.live_review.as_ref().map(|notice| notice.item_id);
        self.open = self
            .store
            .list()?
            .into_iter()
            .filter(|item| !item.done)
            .collect();
        let sessions = match &self.agent_list {
            Some(Ok(list)) => Some(list.as_slice()),
            _ => None,
        };
        for item in self.open.clone() {
            let box_id = display_box(&item.box_id);
            let matches = waiting_approval == Some(item.id)
                || query.is_empty()
                || item.title.to_lowercase().contains(&query)
                || item.body.to_lowercase().contains(&query);
            // A question waiting on an item is the user's to answer, there.
            let asked = self.questions.iter().any(|q| q.item_id == Some(item.id));
            let mine = users_turn(
                &item,
                &self.today,
                waiting_approval == Some(item.id) || asked,
            );
            // A Next Actions projection must not change the persisted assignee or
            // remove the original project/waiting entry.
            if box_id != NEXT && mine && (self.selected_box != NEXT || matches) {
                entries[NEXT].push(item.clone());
            }
            if item.project_id.is_some() && item.box_id == "someday" {
                continue;
            }
            // Next Actions holds only what the user moves next; an action that
            // waits for the agent shows under Waiting For until it comes back.
            let shown = if box_id == NEXT && !mine {
                WAITING
            } else {
                box_id
            };
            // What an agent holds shows in the Agents pane, not under
            // Waiting For, unless it was picked from the pane.
            let pinned = self.pinned == Some(item.id);
            if shown == WAITING && !pinned && agent_pane::holds(&item, sessions) {
                continue;
            }
            if shown != self.selected_box || matches || pinned {
                entries[shown].push(item);
            }
        }
        // Each box keeps its order (by id) except that the items a question
        // waits on come first, then the items with an unread agent reply,
        // then the ones read in this session, the latest read first, so a
        // reply just read stays near where it was; in Next Actions a live
        // approval goes before them all. The sorts are stable, and the
        // cursor follows its item below.
        let rank = |item: &Item| {
            let asked = self.questions.iter().any(|q| q.item_id == Some(item.id));
            let read = (!item.unread_reply)
                .then(|| self.read_order.iter().position(|&x| x == item.id))
                .flatten();
            (!asked, !item.unread_reply, read.unwrap_or(usize::MAX))
        };
        for rows in &mut entries {
            rows.sort_by_key(rank);
        }
        if let Some(id) = waiting_approval {
            entries[NEXT].sort_by_key(|item| item.id != id);
        }
        self.entries = entries;
        let rows = &self.entries[self.selected_box];
        self.selected_row = rows
            .iter()
            .position(|i| Some(i.id) == selected)
            .unwrap_or(self.selected_row.min(rows.len().saturating_sub(1)));
        if selected != self.row_item().map(|x| x.id) && self.focused().is_none() && !self.agents.on
        {
            self.detail_scroll = 0;
        }
        Ok(())
    }

    fn result(&mut self, result: Result<Item, StoreError>) {
        self.status = match result {
            Ok(item) => {
                self.query.clear();
                self.detail_scroll = 0;
                if let Err(e) = self.reload() {
                    format!("Saved #{} but refresh failed: {e}", item.id)
                } else {
                    if !item.done {
                        self.leave_agents();
                        self.focus_question(None);
                        self.selected_box = if item.agent_review {
                            NEXT
                        } else {
                            display_box(&item.box_id)
                        };
                        self.selected_row = self.entries[self.selected_box]
                            .iter()
                            .position(|x| x.id == item.id)
                            .unwrap_or(0);
                    }
                    format!("Saved #{} r{}", item.id, item.revision)
                }
            }
            Err(e) => {
                if matches!(e, StoreError::Stale { .. }) {
                    match self.reload() {
                        Ok(()) => e.to_string(),
                        Err(refresh) => format!("{e}; refresh failed: {refresh}"),
                    }
                } else {
                    e.to_string()
                }
            }
        };
    }

    fn select(&mut self, i: usize) {
        self.leave_agents();
        let clear = !self.query.is_empty();
        self.query.clear();
        self.detail_scroll = 0;
        self.selected_box = i % BOXES.len();
        self.selected_row = 0;
        if clear && let Err(e) = self.reload() {
            self.status = e.to_string();
        }
        // Next Actions opens on its first stop: a waiting question (of its
        // own, or the first asked on the top task), if any.
        match self.slots().first() {
            Some(&slot) if self.selected_box == NEXT => self.go_to(slot),
            _ => self.focus_question(None),
        }
    }

    /// A click moves the focus to what was under it; the wheel scrolls
    /// Details or the question on top, and moves the selection in a list.
    /// Hits come from the last frame drawn.
    fn mouse(&mut self, event: MouseEvent) {
        if self.terminal.is_some() {
            return self.terminal_mouse(event);
        }
        let at = Position::new(event.column, event.row);
        let down = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = None;
                // On a link in the question popup it waits for the release.
                self.popup_press = self.popup_target(at).map(|target| (at, target));
                if self.popup_press.is_some() {
                    return;
                }
                // In Details, a press waits: it is a click or a drag.
                self.press = (self.hits.popup.is_none())
                    .then(|| self.in_detail(at))
                    .flatten()
                    .map(|text| (at, text));
                if self.press.is_none() {
                    self.click(at);
                }
                return;
            }
            MouseEventKind::Drag(MouseButton::Left) => return self.drag(at),
            MouseEventKind::Up(MouseButton::Left) => {
                return match self.popup_press.take() {
                    Some((from, target)) if from == at => self.act_on(&target),
                    Some(_) => {}
                    None => self.release(),
                };
            }
            MouseEventKind::ScrollDown => true,
            MouseEventKind::ScrollUp => false,
            _ => return,
        };
        if let Some(popup) = self.hits.popup {
            if popup.contains(at) {
                self.wheel_popup(down);
            }
            return;
        }
        if self.hits.detail.contains(at) {
            self.scroll_detail(down, WHEEL_ROWS);
        } else if matches!(self.mode, Mode::Desk)
            && let Some(i) = self.hits.boxes.iter().position(|r| r.contains(at))
        {
            if i != self.selected_box {
                self.select(i);
                return;
            }
            self.leave_agents();
            self.move_row(down, false);
        } else if matches!(self.mode, Mode::Desk) && self.hits.agents.contains(at) {
            if self.agents.on {
                self.move_agent(down, false);
            } else {
                self.focus_agents();
            }
        }
    }

    /// Where `at` falls in the text of Details: (row of the whole text,
    /// column inside the border). Outside Details, none.
    fn in_detail(&self, at: Position) -> Option<(usize, u16)> {
        let inner = Block::bordered().inner(self.hits.detail);
        inner.contains(at).then(|| {
            (
                usize::from(self.detail_scroll) + usize::from(at.y - inner.y),
                at.x - inner.x,
            )
        })
    }

    /// A drag from a press in Details selects the text it goes over, and
    /// only that: past the border it stops at the edge, and above or below
    /// Details it scrolls.
    fn drag(&mut self, at: Position) {
        let Some((_, anchor)) = self.press else {
            return;
        };
        let inner = Block::bordered().inner(self.hits.detail);
        if inner.is_empty() {
            return;
        }
        if at.y < inner.y {
            self.scroll_detail(false, 1);
        } else if at.y >= inner.bottom() {
            self.scroll_detail(true, 1);
        }
        let x = at.x.clamp(inner.x, inner.right() - 1);
        let y = at.y.clamp(inner.y, inner.bottom() - 1);
        let head = self
            .in_detail(Position::new(x, y))
            .expect("clamped into Details");
        self.selection = Some(Selection { anchor, head });
    }

    /// The button came up: a drag copies what it selected; a press that did
    /// not move is a click.
    fn release(&mut self) {
        let Some((at, _)) = self.press.take() else {
            return;
        };
        match self.selection {
            Some(selection) if selection.anchor != selection.head => {
                let (from, to) = selection.span();
                let width = Block::bordered().inner(self.hits.detail).width;
                let text = self.hits.detail_text.selected_text(width, from, to);
                self.copy(&text);
            }
            _ => {
                self.selection = None;
                self.click(at);
            }
        }
    }

    /// Copies `text` and says so in the status line.
    fn copy(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.status = "コピーするものがありません".into();
            return;
        }
        self.status = match (self.copier)(text) {
            Ok(place) => {
                let lines = text.lines().count();
                let first = text.lines().next().unwrap_or_default();
                let mut shown: String = first.chars().take(40).collect();
                if shown.len() < first.len() || lines > 1 {
                    shown.push('…');
                }
                format!("コピーしました（{place}・{lines} 行）: {shown}")
            }
            Err(e) => format!("コピーできません: {e}"),
        };
    }

    fn scroll_detail(&mut self, down: bool, rows: u16) {
        self.detail_scroll = if down {
            self.detail_scroll.saturating_add(rows).min(self.detail_max)
        } else {
            self.detail_scroll.saturating_sub(rows)
        };
    }

    /// An input field is open beside Details, with no popup over it. Its
    /// emacs keys take Ctrl+D/U, so only PgDn/PgUp scroll Details there.
    fn typing_beside_details(&self) -> bool {
        matches!(
            self.mode,
            Mode::Compose(..) | Mode::Tell(..) | Mode::Filter(_)
        )
    }

    fn wheel_popup(&mut self, down: bool) {
        match &mut self.mode {
            Mode::Question(_) => {
                let rows = i32::from(WHEEL_ROWS);
                self.scroll_question(if down { rows } else { -rows })
            }
            Mode::Closed(items, row) => {
                *row = if down {
                    (*row + 1).min(items.len().saturating_sub(1))
                } else {
                    row.saturating_sub(1)
                }
            }
            Mode::Commands(codes, row) => {
                *row = if down {
                    (*row + 1).min(codes.len().saturating_sub(1))
                } else {
                    row.saturating_sub(1)
                }
            }
            Mode::Steps(id, row) => {
                let count = self.store.steps(*id).map_or(0, |steps| steps.len());
                *row = if down {
                    (*row + 1).min(count.saturating_sub(1))
                } else {
                    row.saturating_sub(1)
                }
            }
            _ => {}
        }
    }

    fn click(&mut self, at: Position) {
        if let Some(field) = self.hits.field
            && field.contains(at)
        {
            if let Some((draft, _, _)) = self.draft_mut() {
                draft.click(field.width, field.height, at.x - field.x, at.y - field.y);
            }
            return;
        }
        if self.hits.popup.is_none()
            && let Some(target) = self.target_at(at)
        {
            self.act_on(&target);
            return;
        }
        if let Some(popup) = self.hits.popup {
            if popup.contains(at) {
                self.click_popup(popup, at);
            }
            return;
        }
        match &self.mode {
            Mode::Desk => {}
            Mode::Compose(_, draft) | Mode::Tell(_, draft) if !self.hits.compose.contains(at) => {
                if !draft.trim().is_empty() {
                    self.status = "書きかけの返事があります。Enter で送るか Esc で取り消してから選んでください".into();
                    return;
                }
                self.mode = Mode::Desk;
            }
            _ => return,
        }
        if self.hits.compose.contains(at) {
            self.key(KeyEvent::from(KeyCode::Enter));
            return;
        }
        let pane = self.hits.agents;
        if pane.contains(at) {
            let row = (at.y > pane.y && at.y + 1 < pane.bottom())
                .then(|| self.hits.agent_rows.get(usize::from(at.y - pane.y - 1)))
                .flatten();
            self.click_agent(row.cloned());
            return;
        }
        let Some(i) = self.hits.boxes.iter().position(|r| r.contains(at)) else {
            return;
        };
        let rows = std::mem::take(&mut self.hits.lists[i]);
        let rect = self.hits.boxes[i];
        // Rows inside the border; a click on the border only picks the box.
        let row =
            (at.y > rect.y && at.y + 1 < rect.bottom()).then(|| usize::from(at.y - rect.y - 1));
        let target = row.and_then(|row| rows.get(row).copied());
        if target == Some(RowTarget::LiveReview) {
            self.note_visible = false;
            self.mode = Mode::LiveReview;
            return;
        }
        if i != self.selected_box {
            self.select(i);
        }
        self.leave_agents();
        match target {
            // A click only focuses a question: answering it takes a key.
            Some(RowTarget::Question(id)) if self.focused_question != Some(id) => {
                self.focus_question(Some(id))
            }
            Some(RowTarget::Item(row)) if row < self.entries[i].len() => {
                // A task asked about: a click focuses its first question,
                // unless one of them already has the focus.
                let item = self.entries[i][row].id;
                let asked: Vec<i64> = if i == NEXT {
                    self.asked_on(item).iter().map(|q| q.id).collect()
                } else {
                    Vec::new()
                };
                if let Some(&first) = asked.first() {
                    if !self.focused_question.is_some_and(|id| asked.contains(&id)) {
                        self.go_to(Slot::Asked(row, first));
                    }
                } else if self.focused().is_some() || row != self.selected_row {
                    self.focus_question(None);
                    self.selected_row = row;
                    self.detail_scroll = 0;
                }
            }
            _ => {}
        }
    }

    /// The link drawn under `at` in Details, as of the last frame.
    #[cfg(test)]
    fn link_at(&self, at: Position) -> Option<String> {
        match self.target_at(at)? {
            render::Target::Link(url) => Some(url),
            render::Target::Code(_) => None,
        }
    }

    /// The link or code drawn under `at` in Details, as of the last frame.
    fn target_at(&self, at: Position) -> Option<render::Target> {
        let inner = Block::bordered().inner(self.hits.detail);
        if !inner.contains(at) {
            return None;
        }
        self.hits.detail_text.target_at(
            inner.width,
            inner.height,
            self.detail_scroll,
            (at.x - inner.x, at.y - inner.y),
        )
    }

    /// The link or code drawn under `at` in the question popup.
    fn popup_target(&self, at: Position) -> Option<render::Target> {
        let inner = Block::bordered().inner(self.hits.popup?);
        let question = self.hits.question.as_ref()?;
        question.target_at(inner, self.question_scroll, at)
    }

    fn act_on(&mut self, target: &render::Target) {
        match target {
            render::Target::Link(url) => self.open_link(url),
            render::Target::Code(code) => self.copy(code),
        }
    }

    /// Opens a link clicked in Details: in the background when the OS or a
    /// tmux popup shows it, or in this terminal after the TUI steps aside.
    fn open_link(&mut self, url: &str) {
        self.status = match links::plan(url) {
            Ok(links::Plan::Foreground(command)) => {
                self.run_request = Some(command);
                format!("開きました: {url}")
            }
            Ok(plan) => match links::launch(plan) {
                Ok(()) => format!("開きました: {url}"),
                Err(e) => format!("開けません: {e}"),
            },
            Err(e) => format!("開けません: {e}"),
        };
    }

    fn click_popup(&mut self, popup: Rect, at: Position) {
        let inner = Block::bordered().inner(popup);
        if !inner.contains(at) {
            return;
        }
        let (dx, dy) = (at.x - inner.x, at.y - inner.y);
        match &mut self.mode {
            Mode::Closed(items, row) => {
                let (from, lines) = closed_lines(items, *row);
                if let Some(line) = wrapped_line(&lines, inner.width, dy) {
                    *row = from + line;
                }
            }
            Mode::Commands(codes, row) => {
                let (from, lines) = float_term::command_lines(codes, *row);
                if let Some(line) = wrapped_line(&lines, inner.width, dy) {
                    *row = from + line;
                }
            }
            Mode::Steps(id, row) => {
                let steps = self.store.steps(*id).unwrap_or_default();
                let (from, lines) = step_lines(&steps, *row, step_rows(inner.height));
                if let Some(line) = wrapped_line(&lines, inner.width, dy) {
                    *row = from + line;
                }
            }
            Mode::Move(item) => {
                let lines = move_lines(item);
                if let Some(line) = wrapped_line(&lines, inner.width, dy)
                    && let Some(key) = choice_at(&lines[line], dx)
                {
                    self.key(KeyEvent::from(KeyCode::Char(key)));
                }
            }
            _ => {}
        }
    }

    // Returns true only when the event should terminate the preview.
    fn key(&mut self, key: KeyEvent) -> bool {
        if self.terminal.is_some() {
            self.terminal_key(key);
            return false;
        }
        if key.kind != KeyEventKind::Press
            && !(key.kind == KeyEventKind::Repeat
                && matches!(
                    key.code,
                    KeyCode::Char('h' | 'j' | 'k' | 'l')
                        | KeyCode::Up
                        | KeyCode::Down
                        | KeyCode::Left
                        | KeyCode::Right
                ))
        {
            return false;
        }
        self.selection = None;
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.outgoing.is_none() {
                return true;
            }
            self.status = "エージェント実行が終わってから終了できます".into();
            return false;
        }
        let enter = key.code == KeyCode::Enter;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let forbidden = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER);
        let newline = !forbidden
            && ((ctrl && !shift && key.code == KeyCode::Char('j')) || (!ctrl && shift && enter));
        if let Some((draft, limit, multiline)) = self.draft_mut()
            && draft.edit(key, limit, multiline)
        {
            return false;
        }
        if newline {
            return false;
        }
        if self.typing_beside_details()
            && !ctrl
            && !forbidden
            && matches!(key.code, KeyCode::PageDown | KeyCode::PageUp)
        {
            self.scroll_detail(key.code == KeyCode::PageDown, self.detail_page);
            return false;
        }
        if matches!(self.mode, Mode::Desk) && ctrl && !shift && !forbidden {
            match key.code {
                KeyCode::Char('d') => self.scroll_detail(true, self.detail_page),
                KeyCode::Char('u') => self.scroll_detail(false, self.detail_page),
                KeyCode::Char('r') => {
                    self.status = match self.reload() {
                        Ok(()) => "Refreshed".into(),
                        Err(e) => e.to_string(),
                    }
                }
                _ => {}
            }
            return false;
        }
        if matches!(self.mode, Mode::Question(_)) && ctrl && !shift && !forbidden {
            match key.code {
                KeyCode::Char('d') => self.scroll_question(i32::from(self.question_page)),
                KeyCode::Char('u') => self.scroll_question(-i32::from(self.question_page)),
                _ => {}
            }
            return false;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        // A question focused in Next Actions: y/n/o answer it in place, Enter
        // (or !) opens it with all its choices, Space reads Details on.
        if matches!(self.mode, Mode::Desk)
            && let Some(id) = self.focused().map(|q| q.id)
        {
            if self.answer_inline(key.code) {
                return false;
            }
            match key.code {
                // `!` still opens a live approval first, as it waits on a clock.
                KeyCode::Enter => {
                    self.open_question(id);
                    return false;
                }
                KeyCode::Char('!') if self.live_review.is_none() => {
                    self.open_question(id);
                    return false;
                }
                KeyCode::Char(' ') => {
                    self.scroll_detail(true, self.detail_page);
                    return false;
                }
                _ => {}
            }
        }
        if matches!(self.mode, Mode::Desk) && self.agents.on && self.agent_key(key.code) {
            return false;
        }
        match &mut self.mode {
            Mode::LiveReview => {
                use approval_server::ReviewDecision::*;
                let value = match key.code {
                    KeyCode::Char('y') if self.note_visible => Some(AllowNote),
                    KeyCode::Char('n') | KeyCode::Esc => Some(Deny),
                    KeyCode::Char('c') => Some(CancelTurn),
                    _ => None,
                };
                if let Some(value) = value {
                    let sent = self
                        .live_review
                        .take()
                        .is_some_and(|notice| notice.decide(value));
                    self.status = if sent {
                        "今回の要求への判断を送信します".into()
                    } else {
                        "要求は失効しました".into()
                    };
                    self.note_visible = false;
                    self.mode = Mode::Desk;
                    let _ = self.reload();
                }
            }
            Mode::Artifacts => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                    self.mode = Mode::Desk;
                }
            }
            // Read-only: no key changes a closed item here.
            Mode::Closed(items, row) => match key.code {
                KeyCode::Esc | KeyCode::Char('q' | 'X') => self.mode = Mode::Desk,
                KeyCode::Char('j') | KeyCode::Down if *row + 1 < items.len() => *row += 1,
                KeyCode::Char('k') | KeyCode::Up => *row = row.saturating_sub(1),
                _ => {}
            },
            Mode::Commands(codes, row) => match key.code {
                KeyCode::Esc | KeyCode::Char('q' | '$') => self.mode = Mode::Desk,
                KeyCode::Char('j') | KeyCode::Down if *row + 1 < codes.len() => *row += 1,
                KeyCode::Char('k') | KeyCode::Up => *row = row.saturating_sub(1),
                KeyCode::Enter => {
                    let code = codes.swap_remove(*row);
                    self.open_terminal(Some(&code));
                }
                _ => {}
            },
            Mode::Terminal => self.mode = Mode::Desk,
            Mode::Help => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | '?')) {
                    self.mode = Mode::Desk;
                }
            }
            Mode::Add(draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let (title, body) = draft.split_once('\n').unwrap_or((draft, ""));
                    let result = self.store.add_with_body(title, body, "user");
                    if result.is_ok() {
                        self.mode = Mode::Desk;
                    }
                    self.result(result);
                }
                _ => {}
            },
            Mode::Instruct(item, draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let result = self.store.instruct(item.id, item.revision, draft, "user");
                    if result.is_ok() {
                        self.mode = Mode::Desk;
                    }
                    self.result(result);
                }
                _ => {}
            },
            Mode::EditBody(item, draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter => {
                    let result = self.store.edit_body(item.id, item.revision, draft, "user");
                    if result.is_ok() {
                        self.mode = Mode::Desk;
                    }
                    self.result(result);
                }
                _ => {}
            },
            Mode::SendConfirm(item, prompt) => match key.code {
                KeyCode::Esc | KeyCode::Char('n') => {
                    self.mode = Mode::Desk;
                    self.status = "外部送信せず、タスクに残しました".into();
                }
                KeyCode::Char(' ') | KeyCode::PageDown => {
                    // Only advance once per draw, even on key repeat.
                    if let Some(next) = self.send_next.take() {
                        self.send_offset = next;
                    }
                }
                KeyCode::Home | KeyCode::Char('g') => self.reset_preview(),
                KeyCode::Char('y') if self.can_confirm => {
                    let (id, revision, prompt) = (item.id, item.revision, prompt.clone());
                    self.launch(id, revision, prompt);
                }
                _ => {}
            },
            Mode::Plan(item, draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let (field, value) = draft.trim().split_once('=').unwrap_or((draft.trim(), ""));
                    let result = planning::PlanField::parse(field.trim()).and_then(|f| {
                        self.store
                            .change_meta(item.id, item.revision, f, value.trim(), "user")
                    });
                    if result.is_ok() {
                        self.mode = Mode::Desk;
                    }
                    self.result(result);
                }
                _ => {}
            },
            Mode::Steps(id, row) => {
                let (id, row) = (*id, *row);
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                    self.mode = Mode::Desk;
                    return false;
                }
                let Ok(project) = self.store.show(id) else {
                    self.mode = Mode::Desk;
                    return false;
                };
                let Ok(steps) = self.store.steps(id) else {
                    self.status = "ステップを読み込めません".into();
                    return false;
                };
                let count = steps.len();
                let row = row.min(count.saturating_sub(1));
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down if count > 0 => {
                        self.mode = Mode::Steps(id, (row + 1) % count)
                    }
                    KeyCode::Char('k') | KeyCode::Up if count > 0 => {
                        self.mode = Mode::Steps(id, (row + count - 1) % count)
                    }
                    KeyCode::Char('c') => {
                        self.mode = Mode::StepInput(id, row, false, Draft::default())
                    }
                    KeyCode::Char('a') => {
                        self.mode = Mode::StepInput(id, row, true, Draft::default())
                    }
                    KeyCode::Char('d' | 'x' | 'J' | 'K') if count > 0 => {
                        let mut after = row;
                        let s = &steps[row];
                        let result = match key.code {
                            KeyCode::Char('d') => {
                                self.store
                                    .detach(id, project.revision, s.id, s.revision, "user")
                            }
                            KeyCode::Char('x') => self.store.done(s.id, s.revision, "user"),
                            KeyCode::Char('J' | 'K') => {
                                after = if key.code == KeyCode::Char('J') {
                                    (row + 1).min(count - 1)
                                } else {
                                    row.saturating_sub(1)
                                };
                                let mut order: Vec<_> = steps.iter().map(|s| s.id).collect();
                                order.swap(row, after);
                                self.store.reorder(id, project.revision, &order, "user")
                            }
                            _ => unreachable!(),
                        };
                        self.result(result);
                        self.mode = Mode::Steps(id, after);
                    }
                    _ => {}
                }
            }
            Mode::StepInput(id, row, existing, draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Steps(*id, *row),
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let (id, row) = (*id, *row);
                    let result = self.store.show(id).and_then(|project| {
                        if *existing {
                            let target = draft
                                .trim()
                                .parse()
                                .map_err(|_| StoreError::Invalid("enter a numeric task ID"))?;
                            let item = self.store.show(target)?;
                            self.store
                                .attach(id, project.revision, item.id, item.revision, "user")
                        } else {
                            let (title, body) = draft.split_once('\n').unwrap_or((draft, ""));
                            self.store
                                .add_step(id, project.revision, title, body, "user")
                        }
                    });
                    let ok = result.is_ok();
                    self.result(result);
                    if ok {
                        self.mode = Mode::Steps(id, row);
                    }
                }
                _ => {}
            },
            Mode::Question(id) => {
                let Some(index) = self.questions.iter().position(|q| q.id == *id) else {
                    self.mode = Mode::Desk;
                    self.status = "問いは期限切れか回答済みです".into();
                    return false;
                };
                let q = &self.questions[index];
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Desk,
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        self.scroll_question(i32::from(self.question_page))
                    }
                    KeyCode::PageUp => self.scroll_question(-i32::from(self.question_page)),
                    KeyCode::Char('1')
                        if needs_full_read(q.kind) && self.question_scroll < self.question_end =>
                    {
                        // Also shown in the popup's bottom border, where the eyes are.
                        self.question_nudged = true;
                        self.status =
                            "承認はまだです: Space か PageDown で最後まで読むと、1 で承認できます"
                                .into()
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        let next = self.questions[(index + 1) % self.questions.len()].id;
                        self.open_question(next)
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        let previous = self.questions
                            [(index + self.questions.len() - 1) % self.questions.len()]
                        .id;
                        self.open_question(previous)
                    }
                    KeyCode::Char('t')
                        if matches!(
                            q.kind,
                            questions::Kind::Desk | questions::Kind::Worker | questions::Kind::Send
                        ) =>
                    {
                        self.mode = Mode::QuestionText(q.id, false, true, Draft::default())
                    }
                    KeyCode::Char('3') if q.kind == questions::Kind::Permission => {
                        self.mode = Mode::QuestionText(q.id, true, true, Draft::default())
                    }
                    KeyCode::Char(c @ '1'..='9') => {
                        self.answer(q.id, questions::Answer::Choice(c as u8 - b'0'))
                    }
                    _ => {}
                }
            }
            Mode::QuestionText(id, reason, popup, draft) => match key.code {
                KeyCode::Esc if *popup => self.mode = Mode::Question(*id),
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let msg = std::mem::take(draft);
                    let id = *id;
                    let answer = if *reason {
                        questions::Answer::Reason(&msg)
                    } else {
                        questions::Answer::Text(&msg)
                    };
                    self.answer(id, answer);
                }
                _ => {}
            },
            Mode::Compose(item, draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let id = item.id;
                    let to = recipient(item);
                    let result = self.store.send_message(id, item.revision, draft, "user");
                    if result.is_ok() {
                        self.sent(result, id, &to);
                    } else if matches!(&result, Err(StoreError::Stale { .. })) {
                        if let Ok(latest) = self.store.show(id) {
                            *item = latest;
                        }
                        self.status =
                            "タスクが変更されたため未保存。内容を確認し、Enterでやり直せます。"
                                .into();
                    } else if let Err(err) = result {
                        self.status = err.to_string();
                    }
                }
                _ => {}
            },
            Mode::Tell(who, draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter if !draft.trim().is_empty() => {
                    let (who, text) = (who.clone(), draft.to_string());
                    match self.tell_agent(&who, &text) {
                        Ok(item) => {
                            if who == agent_pane::Who::Intake {
                                self.agents.who = Some(agent_pane::Who::Run(item.id));
                            }
                            let (id, to) = (item.id, recipient(&item));
                            self.sent(Ok(item), id, &to);
                        }
                        Err(e) => self.status = e.to_string(),
                    }
                }
                _ => {}
            },
            Mode::Filter(draft) => match key.code {
                KeyCode::Esc => self.mode = Mode::Desk,
                KeyCode::Enter => {
                    self.query = draft.trim().to_owned();
                    self.mode = Mode::Desk;
                    self.detail_scroll = 0;
                    self.selected_row = 0;
                    if let Err(e) = self.reload() {
                        self.status = e.to_string();
                    }
                }
                _ => {}
            },
            Mode::Move(item) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Desk,
                KeyCode::Char('9') => {
                    let result = self.store.calendar_action(item.id, item.revision, "user");
                    self.mode = Mode::Desk;
                    self.result(result);
                }
                KeyCode::Char(c @ '1'..='6') => {
                    let result = self.store.move_to(
                        item.id,
                        item.revision,
                        DISPLAY_BOX_IDS[(c as u8 - b'1') as usize],
                        "user",
                    );
                    self.mode = Mode::Desk;
                    self.result(result);
                }
                _ => {}
            },
            Mode::Desk => match key.code {
                KeyCode::Char('q') if self.outgoing.is_none() => return true,
                KeyCode::Char('q') => {
                    self.status = "エージェント実行が終わってから終了できます".into()
                }
                KeyCode::Char('?') => self.mode = Mode::Help,
                KeyCode::Char('M') => {
                    self.mouse = !self.mouse;
                    self.status = if self.mouse {
                        "マウス: オン（クリックで選び、ホイールでスクロール。M で切る）".into()
                    } else {
                        "マウス: オフ（ドラッグで文字を選べます。M で戻す）".into()
                    };
                }
                KeyCode::Char('c') => self.mode = Mode::Add(Draft::default()),
                KeyCode::Enter => {
                    if let Some(item) = self.picked() {
                        if self.selected_box == NEXT
                            && self
                                .live_review
                                .as_ref()
                                .is_some_and(|notice| notice.item_id == item.id)
                        {
                            self.note_visible = false;
                            self.mode = Mode::LiveReview;
                        } else {
                            self.mode = Mode::Compose(item.clone(), Draft::default());
                        }
                    }
                }
                KeyCode::Char('s') if !self.demo => {
                    if self.agent_config.is_none() {
                        self.status = self.queue_hint().into();
                    } else if let Some(id) = self.picked().map(|x| x.id) {
                        self.confirm_send(id);
                    }
                }
                KeyCode::Char('t') => {
                    if let Some(item) = self.picked() {
                        self.mode = Mode::Plan(item.clone(), Draft::default());
                    }
                }
                KeyCode::Char('p') => {
                    if let Some(item) = self.picked().filter(|i| i.box_id == "projects") {
                        self.mode = Mode::Steps(item.id, 0);
                    }
                }
                KeyCode::Char('!') => {
                    if self.live_review.is_some() {
                        self.note_visible = false;
                        self.mode = Mode::LiveReview;
                    } else if let Some(q) = self.questions.first() {
                        let id = q.id;
                        self.open_question(id);
                    } else {
                        self.status = "回答待ちの問いはありません".into();
                    }
                }
                KeyCode::Char('/') => self.mode = Mode::Filter(self.query.as_str().into()),
                KeyCode::Esc if !self.query.is_empty() => {
                    self.query.clear();
                    if let Err(e) = self.reload() {
                        self.status = e.to_string();
                    }
                }
                KeyCode::Char('E') => {
                    if let Some(item) = self.picked() {
                        self.edit_request = Some(item.clone());
                    }
                }
                KeyCode::Char('w') if self.demo => {
                    if let Some(item) = self.picked() {
                        let result = self.store.watch_resolve(
                            item.id,
                            item.revision,
                            &[
                                "https://example.invalid/reviews/1",
                                "https://example.invalid/reviews/2",
                            ],
                            "system:watch",
                        );
                        self.result(result);
                    }
                }
                KeyCode::Char('o') => {
                    if let Some(item) = self.picked() {
                        if self.demo {
                            self.mode = Mode::Artifacts;
                        } else if let Some(path) = &self.profile_path {
                            self.status = match local_files::artifact_dir(path, item.id)
                                .and_then(|dir| local_files::open_artifact_dir(&dir))
                            {
                                Ok(()) => "成果物フォルダを開きました".into(),
                                Err(e) => format!("成果物: {e}"),
                            };
                        }
                    }
                }
                KeyCode::Char('e') => {
                    if let Some(item) = self.picked() {
                        self.mode = Mode::EditBody(item.clone(), item.body.as_str().into());
                    }
                }
                KeyCode::PageDown => self.scroll_detail(true, self.detail_page),
                KeyCode::PageUp => self.scroll_detail(false, self.detail_page),
                KeyCode::Char('f') => {
                    if let Some(item) = self.picked() {
                        self.mode = Mode::Move(item.clone());
                    }
                }
                KeyCode::Char('a') => {
                    if let Some(item) = self.picked() {
                        let who = if item.assignee == "agent" {
                            "me"
                        } else {
                            "agent"
                        };
                        let result = self.store.assign(item.id, item.revision, who, "user");
                        self.result(result);
                    }
                }
                KeyCode::Char('i') => {
                    if let Some(item) = self.picked() {
                        self.mode = Mode::Instruct(item.clone(), item.instructions.as_str().into());
                    }
                }
                KeyCode::Char('s') if self.demo => {
                    if let Some(item) = self.picked().cloned() {
                        match agent::simulate(&mut *self.store, &item) {
                            Ok(()) => {
                                let result = self.store.show(item.id);
                                self.result(result);
                            }
                            Err(e) => self.status = e.to_string(),
                        }
                    }
                }
                KeyCode::Char('x') => {
                    if let Some(item) = self.picked() {
                        let result = self.store.done(item.id, item.revision, "user");
                        self.result(result);
                    }
                }
                KeyCode::Char('r') => {
                    self.status = match self.reload() {
                        Ok(()) => "Refreshed".into(),
                        Err(e) => e.to_string(),
                    };
                }
                KeyCode::Char('m') => {
                    if let Some(item) = self.picked().filter(|i| i.planning.your_turn.is_some()) {
                        let result = self.store.change_meta(
                            item.id,
                            item.revision,
                            planning::PlanField::YourTurn,
                            "",
                            "user",
                        );
                        self.result(result);
                    } else {
                        self.status = "この項目に「あなたの番」はありません".into();
                    }
                }
                KeyCode::Char('0') => self.focus_agents(),
                KeyCode::Char('T') => self.open_terminal(None),
                KeyCode::Char('$') => self.pick_command(),
                KeyCode::Char('X') => match self.store.list_all() {
                    Ok(items) => {
                        let closed = items
                            .into_iter()
                            .filter(|i| i.done || i.archived)
                            .rev()
                            .collect::<Vec<_>>();
                        self.mode = Mode::Closed(closed, 0);
                    }
                    Err(e) => self.status = e.to_string(),
                },
                KeyCode::Char('R') if !self.demo && self.agent_config.is_some() => {
                    // Queue failed answers of this item for another delivery.
                    if let Some(id) = self.picked().map(|item| item.id) {
                        let failed = self
                            .store
                            .deliveries(id)
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|d| d.state == "failed")
                            .map(|d| d.question)
                            .collect::<Vec<_>>();
                        self.status = if failed.is_empty() {
                            "送り直す答えはありません".into()
                        } else {
                            for question in &failed {
                                let _ = self.store.set_delivery(*question, "pending", None, None);
                            }
                            self.last_poll = None;
                            format!("答え {} 件を送り直します", failed.len())
                        };
                    }
                }
                KeyCode::Char('l') | KeyCode::Right | KeyCode::Tab => {
                    self.select(self.selected_box + 1)
                }
                KeyCode::Char('h') | KeyCode::Left | KeyCode::BackTab => {
                    self.select(self.selected_box + BOXES.len() - 1)
                }
                KeyCode::Char('j') | KeyCode::Down => self.move_row(true, true),
                KeyCode::Char('k') | KeyCode::Up => self.move_row(false, true),
                KeyCode::Char(c @ '1'..='6') => self.select((c as u8 - b'1') as usize),
                _ => {}
            },
        }
        false
    }

    /// The user's words are on an item, waiting to be handed over. In the
    /// Agents pane the focus stays there; else it follows the item.
    fn sent(&mut self, result: Result<Item, StoreError>, id: i64, to: &str) {
        self.mode = Mode::Desk;
        if !self.agents.on {
            self.result(result);
        } else if let Err(e) = self.reload() {
            self.status = e.to_string();
            return;
        }
        self.detail_scroll = u16::MAX;
        // Show the agent picking it up without waiting a full poll.
        self.agent_polled = None;
        if self.demo {
            self.mock_due
                .insert(id, Instant::now() + Duration::from_millis(900));
            self.status = "デモ: エージェントが応答を準備中".into();
        } else if self.agent_config.is_some() {
            if !self.agents.on {
                self.focus_held(id);
            }
            // A live review confirms its own scope, so it keeps the screen.
            if self.review_settings.is_none()
                && self.agent_config.as_ref().is_some_and(|c| !c.confirm_send)
            {
                self.send_now(id);
            } else {
                self.confirm_send(id);
            }
        } else if self.direct_dispatch() {
            self.status = format!("#{id} に未送信で保存しました。{}", self.queue_hint());
        } else {
            self.status = format!("{to}宛てに保存しました。外部の窓口が受け取るまで未送信です");
        }
    }

    fn queue_hint(&self) -> &'static str {
        if self.demo {
            "デモでは Enter で指示を書くと模擬応答が届きます"
        } else if self.agent_config.is_some() {
            "s で送信内容を確認できます"
        } else {
            "--agent-config PATH で開くと s で送信内容を確認できます"
        }
    }

    /// The draft being typed, its byte limit, and whether it takes newlines.
    fn draft_mut(&mut self) -> Option<(&mut Draft, usize, bool)> {
        Some(match &mut self.mode {
            Mode::Add(d) => (d, 32_500, true),
            Mode::EditBody(_, d) => (d, 32_000, true),
            Mode::Instruct(_, d) | Mode::Compose(_, d) | Mode::Tell(_, d) => (d, 16_000, true),
            Mode::Filter(d) => (d, 500, false),
            Mode::Plan(_, d) => (d, 8000, false),
            Mode::StepInput(_, _, existing, d) => (d, 16000, !*existing),
            Mode::QuestionText(_, _, _, d) => (d, 4000, true),
            _ => return None,
        })
    }

    fn paste(&mut self, input: &str) {
        if self.terminal.is_some() {
            return self.terminal_paste(input);
        }
        if let Some((draft, limit, multiline)) = self.draft_mut() {
            draft.paste(input, limit, multiline);
        }
    }

    fn reset_preview(&mut self) {
        self.can_confirm = false;
        self.send_offset = 0;
        self.send_next = None;
    }

    /// The item and the exact text to send, or None with the reason shown.
    fn sendable(&mut self, id: i64) -> Option<(Item, String)> {
        if self.outgoing.is_some() {
            self.status = "別のエージェント実行が進行中です。送信はしていません".into();
            return None;
        }
        let ready = self.store.show(id).and_then(|item| {
            if !dispatcher::reviewable(&item)
                && !item.pending_message
                && (item.assignee != "agent" || item.instructions.is_empty())
            {
                return Err(StoreError::Invalid("送る指示がありません"));
            }
            Ok((item, self.store.agent_prompt(id)?))
        });
        ready.map_err(|e| self.status = e.to_string()).ok()
    }

    fn confirm_send(&mut self, id: i64) {
        if let Some((item, prompt)) = self.sendable(id) {
            self.reset_preview();
            self.mode = Mode::SendConfirm(item, prompt);
        }
    }

    /// Send without the confirmation screen (`"confirm_send": false`).
    fn send_now(&mut self, id: i64) {
        if let Some((item, prompt)) = self.sendable(id) {
            self.launch(id, item.revision, prompt);
        }
    }

    fn launch(&mut self, id: i64, rev: i64, prompt: String) {
        let (Some(path), Some(config)) = (self.profile_path.clone(), self.agent_config.as_ref())
        else {
            return;
        };
        let (steering, config) =
            match self
                .store
                .show(id)
                .map_err(|e| e.to_string())
                .and_then(|item| {
                    agent::resolve(&*self.store, &item, config)
                        .map(|config| (item.agent_active, config))
                        .map_err(|e| e.to_string())
                }) {
                Ok(resolved) => resolved,
                Err(e) => {
                    self.mode = Mode::Desk;
                    self.status = e;
                    return;
                }
            };
        let (tx, rx) = mpsc::channel();
        self.outgoing = Some(rx);
        let settings = self.review_settings.clone();
        let (review_tx, review_rx) = mpsc::sync_channel(1);
        self.review_rx = settings.as_ref().map(|_| review_rx);
        self.mode = Mode::Desk;
        self.status = if steering {
            "実行中の worker に追加指示を渡しています"
        } else {
            "エージェントを起動しています"
        }
        .into();
        std::thread::spawn(move || {
            let result = store::Sqlite::open(&path)
                .map_err(|e| e.to_string())
                .and_then(|mut store| {
                    match settings {
                        Some(settings) => review_agent::run(
                            &mut store, id, rev, &config, &prompt, &settings, review_tx,
                        ),
                        None => agent::run_verified(&mut store, id, rev, &config, Some(&prompt)),
                    }
                    .map_err(|e| e.to_string())
                });
            let status = match result {
                Ok(Some(run)) if steering => {
                    format!(
                        "実行 #{} への追加指示を受け付けました。受領後に送信済みになります",
                        run.id
                    )
                }
                Ok(Some(run)) if run.background.is_some() && run.state == "running" => {
                    format!("バックグラウンドの実行 #{} に依頼しました", run.id)
                }
                Ok(_) => "エージェントの返事が届きました".into(),
                Err(e) => format!("エージェント実行: {e}"),
            };
            let _ = tx.send(status);
        });
    }

    /// The hook an approval goes to: `--on-approval`, else the agent config's.
    fn on_approval(&self) -> Option<&std::path::Path> {
        self.on_approval.as_deref().or_else(|| {
            self.agent_config
                .as_ref()
                .and_then(agent::Config::on_approval)
        })
    }

    /// Open a question from its top; approving needs scrolling to its end again.
    fn open_question(&mut self, id: i64) {
        self.question_scroll = 0;
        self.question_end = u16::MAX;
        self.question_nudged = false;
        self.mode = Mode::Question(id);
    }

    fn scroll_question(&mut self, delta: i32) {
        let next = (i32::from(self.question_scroll) + delta).clamp(0, i32::from(u16::MAX));
        self.question_scroll = u16::try_from(next)
            .unwrap_or(u16::MAX)
            .min(self.question_end);
    }

    fn answer(&mut self, id: i64, answer: questions::Answer<'_>) {
        let question = self.questions.iter().find(|q| q.id == id).cloned();
        let live_permission = question
            .as_ref()
            .is_some_and(|q| q.kind == questions::Kind::Permission && q.run_id.is_some());
        let approving = question.filter(|q| {
            matches!(q.kind, questions::Kind::Approval | questions::Kind::Send)
                && answer == questions::Answer::Choice(1)
        });
        if let Some(q) = approving.as_ref().filter(|q| q.draft_path.is_some()) {
            // Approve only the exact draft that was on screen and registered.
            let current = q
                .draft_path
                .as_deref()
                .and_then(|path| questions::read_draft(path).ok())
                .map(|(_, digest)| digest);
            let shown = self
                .shown_draft
                .as_ref()
                .filter(|(question, _)| *question == q.id)
                .map(|(_, digest)| digest);
            if current.is_none() || current != q.draft_sha256 || shown != current.as_ref() {
                self.status = "下書きが表示や登録のあとに変わりました。承認していません".into();
                return;
            }
        }
        // The hook runs before the answer is kept: if it cannot write the
        // approval, the question stays open and can be approved again.
        let outcome = approving.as_ref().map(|q| match self.on_approval() {
            Some(hook) => approval_hook::call(hook, q, &q.choices[0]),
            None => approval_hook::Outcome {
                status: None,
                note: "on_approval が設定されていないため、承認は記録だけです（書けていません）"
                    .into(),
            },
        });
        let hooked = self.on_approval().is_some();
        if let Some(outcome) = outcome.as_ref().filter(|o| hooked && o.status != Some(0)) {
            let _ = self
                .store
                .set_hook_result(id, outcome.status, &outcome.note);
            self.status = format!("{}（問いは開いたままです）", outcome.note);
            self.mode = Mode::Desk;
            return;
        }
        self.status = match self.store.answer(id, answer, questions::now()) {
            Ok(()) if outcome.is_some() => {
                let outcome = outcome.expect("checked above");
                let _ = self
                    .store
                    .set_hook_result(id, outcome.status, &outcome.note);
                outcome.note
            }
            Ok(()) if self.store.delivery(id).is_ok_and(|d| d.is_some()) => {
                self.last_poll = None;
                if self.agent_config.is_some() {
                    "回答を記録しました。実行が止まっていれば、セッションを再開して送ります".into()
                } else {
                    "回答を記録しました。--agent-config で開くか question-deliver で送ります".into()
                }
            }
            Ok(()) if live_permission => {
                "実行中の worker が受け取る許可の判断を記録しました".into()
            }
            Ok(()) => "回答をローカルに記録しました（外部操作なし）".into(),
            Err(e) => e.to_string(),
        };
        self.mode = Mode::Desk;
        // Answered in Next Actions: the next waiting question takes its place.
        match self.store.questions(questions::now()) {
            Ok(q) => self.set_questions(q, true),
            Err(_) => self.settle_focus(true),
        }
    }

    fn tick(&mut self, now: Instant) {
        self.spin = self.spin.wrapping_add(1);
        // A pinned item leaves Waiting For once the selection moves off it.
        if self.pinned.is_some() && self.picked().map(|item| item.id) != self.pinned {
            self.pinned = None;
            let _ = self.reload();
        }
        if self.live_review.as_ref().is_some_and(|n| now >= n.deadline) {
            self.live_review = None;
            let _ = self.reload();
            self.note_visible = false;
            if self.mode == Mode::LiveReview {
                self.mode = Mode::Desk;
            }
        }
        if self.live_review.is_none()
            && let Some(rx) = &self.review_rx
            && let Ok(notice) = rx.try_recv()
            && now < notice.deadline
        {
            self.live_review = Some(notice);
            let _ = self.reload();
        }
        if let Some(watcher) = &mut self.pr_watcher {
            match watcher.tick(&mut *self.store, now) {
                Ok(n) if n > 0 => {
                    let _ = self.reload();
                    self.status = format!("すべてのPRが閉じた {n} 件を次の行動へ移しました");
                }
                Err(e) => self.status = e.to_string(),
                _ => {}
            }
        }
        if let Some(rx) = &self.outgoing {
            match rx.try_recv() {
                Ok(message) => {
                    self.outgoing = None;
                    self.review_rx = None;
                    self.live_review = None;
                    self.note_visible = false;
                    if self.mode == Mode::LiveReview {
                        self.mode = Mode::Desk;
                    }
                    self.status = message;
                    let _ = self.reload();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.outgoing = None;
                    self.review_rx = None;
                    self.live_review = None;
                    self.note_visible = false;
                    if self.mode == Mode::LiveReview {
                        self.mode = Mode::Desk;
                    }
                    self.status = "実行プロセスが終了しました".into();
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        self.poll_background(now);
        self.poll_agents(now);
        self.settle_agent();
        self.poll_log(now);
        self.check_dispatch(now);
        if let Ok(q) = self.store.questions(questions::now()) {
            // Gone elsewhere (expired, answered from the CLI): back to the
            // tasks, so a key meant for it never answers another question.
            self.set_questions(q, false);
        }
        let ready: Vec<_> = self
            .mock_due
            .iter()
            .filter_map(|(&id, &when)| (now >= when).then_some(id))
            .collect();
        for id in ready {
            self.mock_due.remove(&id);
            let selected =
                self.picked().map(|x| x.id) == Some(id) && matches!(self.mode, Mode::Desk);
            let result = self
                .store
                .show(id)
                .map_err(|e| e.to_string())
                .and_then(|item| {
                    agent::simulate(&mut *self.store, &item).map_err(|e| e.to_string())
                });
            match result {
                Ok(()) if selected => {
                    let result = self.store.show(id);
                    self.result(result);
                    self.detail_scroll = u16::MAX;
                    self.status = "デモ: 返事が届きました".into();
                }
                Ok(()) => {
                    let _ = self.reload();
                }
                Err(e) => self.status = e,
            }
        }
    }

    /// The run's task list, read at most every few seconds per run.
    fn progress_for(&self, run: &store::AgentRun) -> Option<String> {
        let config = self.agent_config.as_ref()?;
        let mut cache = self.progress_cache.borrow_mut();
        let now = Instant::now();
        if let Some((id, at, text)) = cache.as_ref()
            && *id == run.id
            && now.duration_since(*at) < Duration::from_secs(5)
        {
            return text.clone();
        }
        let text = config.progress(run).map(|p| progress::render(&p));
        *cache = Some((run.id, now, text.clone()));
        text
    }

    /// Every few seconds, start an agent on one inbox item the user added
    /// (`"inbox_auto": true`). Items wait while `max_parallel` runs are busy;
    /// one that cannot start keeps its message unsent and is not tried again.
    fn start_inbox(&mut self, max_parallel: usize, now: Instant) {
        if self.demo
            || self.review_settings.is_some()
            || self.outgoing.is_some()
            || self.mode != Mode::Desk
            || self.terminal.is_some()
            || self
                .last_dispatch
                .is_some_and(|last| now.duration_since(last) < BACKGROUND_POLL)
        {
            return;
        }
        self.last_dispatch = Some(now);
        match self.store.queue_inbox_start(max_parallel) {
            Ok(Some(item)) => {
                let _ = self.reload();
                self.send_now(item.id);
            }
            Ok(None) => {}
            Err(e) => self.status = format!("Inbox の自動着手: {e}"),
        }
    }

    /// Every few seconds, tell the dispatcher item about new inbox items.
    /// The message goes only to that item, and is shown on the usual
    /// confirmation screen unless `dispatcher_auto` is set.
    fn check_dispatch(&mut self, now: Instant) {
        if let Some(max) = self
            .agent_config
            .as_ref()
            .and_then(|c| c.inbox_auto.then(|| c.max_parallel()))
        {
            return self.start_inbox(max, now);
        }
        if self.agent_config.as_ref().is_some_and(|c| c.inbox_review) {
            if !self.demo
                && self.outgoing.is_none()
                && self.mode == Mode::Desk
                && self.terminal.is_none()
                && self.focused().is_none()
                && let Some(id) = self
                    .open
                    .iter()
                    .filter(|item| item.id > self.inbox_seen && dispatcher::reviewable(item))
                    .map(|item| item.id)
                    .min()
            {
                self.inbox_seen = id;
                self.status =
                    format!("Inbox #{id} の振り分けを依頼しますか。Esc でメモのまま残します");
                self.confirm_send(id);
            }
            return;
        }
        let Some(dispatcher) = self
            .agent_config
            .as_ref()
            .and_then(agent::Config::dispatcher_item)
        else {
            return;
        };
        if self.demo
            || self.outgoing.is_some()
            || self.mode != Mode::Desk
            || self
                .last_dispatch
                .is_some_and(|last| now.duration_since(last) < BACKGROUND_POLL)
        {
            return;
        }
        self.last_dispatch = Some(now);
        let (item, ids) = match self.store.queue_dispatch(dispatcher) {
            Ok(Some(queued)) => queued,
            Ok(None) => return,
            Err(e) => {
                self.status = format!("振り分け係: {e}");
                return;
            }
        };
        let _ = self.reload();
        if item.agent_active {
            self.status = format!(
                "振り分け係 #{dispatcher} が動いているため、新しい inbox の {} 件は次の実行で知らせます",
                ids.len()
            );
            return;
        }
        let prompt = match self.store.agent_prompt(dispatcher) {
            Ok(prompt) => prompt,
            Err(e) => {
                self.status = format!("振り分け係: {e}");
                return;
            }
        };
        if self
            .agent_config
            .as_ref()
            .is_some_and(agent::Config::dispatcher_auto)
        {
            self.launch(item.id, item.revision, prompt);
        } else {
            self.status = format!(
                "新しい inbox の {} 件を振り分け係 #{dispatcher} に知らせますか",
                ids.len()
            );
            self.reset_preview();
            self.mode = Mode::SendConfirm(item, prompt);
        }
    }

    /// Every few seconds, read which agent sessions run and what step each
    /// is on, for the Agents pane. The listing runs on its own thread, and a
    /// failure only shows in the pane; the screen never waits on it.
    fn poll_agents(&mut self, now: Instant) {
        if let Some(rx) = &self.agent_rx {
            match rx.try_recv() {
                Ok(list) => {
                    self.agent_rx = None;
                    // Which workers run decides what leaves Waiting For.
                    if self.agent_list.as_ref() != Some(&list) {
                        self.agent_list = Some(list);
                        let _ = self.reload();
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.agent_rx = None;
                    self.agent_list = Some(Err("the agent list stopped".into()));
                }
                Err(mpsc::TryRecvError::Empty) => return,
            }
        }
        let Some(watch) = &self.agent_watch else {
            return;
        };
        if self
            .agent_polled
            .is_some_and(|last| now.duration_since(last) < AGENT_POLL)
        {
            return;
        }
        self.agent_polled = Some(now);
        let watch = watch.clone();
        let (tx, rx) = mpsc::channel();
        self.agent_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(watch.poll());
        });
    }

    /// Select an item picked from the Agents pane. One the pane holds is
    /// not under Waiting For, so it is pinned there while it is selected.
    fn focus_held(&mut self, id: i64) {
        if !self.entries.iter().flatten().any(|item| item.id == id) {
            self.pinned = Some(id);
            if let Err(e) = self.reload() {
                self.status = e.to_string();
            }
        }
        self.focus_item(id);
    }

    /// Select an item where it is listed, as a click on its row would.
    fn focus_item(&mut self, id: i64) {
        let found = std::iter::once(self.selected_box)
            .chain(0..BOXES.len())
            .find_map(|i| {
                let row = self.entries[i].iter().position(|item| item.id == id)?;
                Some((i, row))
            });
        let Some((i, row)) = found else {
            self.status = format!("#{id} は一覧にありません（絞り込みを Esc で解くと出ます）");
            return;
        };
        if i != self.selected_box {
            self.select(i);
        }
        self.leave_agents();
        if self.focused().is_some() {
            self.focus_question(None);
        }
        if row != self.selected_row {
            self.selected_row = row;
            self.detail_scroll = 0;
        }
    }

    /// Every few seconds, ask the CLI whether background sessions stopped.
    /// The check runs on its own connection so the screen never waits on it.
    fn poll_background(&mut self, now: Instant) {
        if let Some(rx) = &self.polling {
            match rx.try_recv() {
                Ok(message) => {
                    self.polling = None;
                    if !message.is_empty() {
                        self.status = message;
                    }
                    let _ = self.reload();
                }
                Err(mpsc::TryRecvError::Disconnected) => self.polling = None,
                Err(mpsc::TryRecvError::Empty) => return,
            }
        }
        let (Some(path), Some(config)) = (&self.profile_path, &self.agent_config) else {
            return;
        };
        let waiting = (config.polls_background()
            && self
                .store
                .background_runs()
                .is_ok_and(|runs| !runs.is_empty()))
            || self
                .store
                .ready_deliveries()
                .is_ok_and(|ready| !ready.is_empty());
        if !waiting
            || self
                .last_poll
                .is_some_and(|last| now.duration_since(last) < BACKGROUND_POLL)
        {
            return;
        }
        self.last_poll = Some(now);
        let (path, config) = (path.clone(), config.clone());
        let (tx, rx) = mpsc::channel();
        self.polling = Some(rx);
        std::thread::spawn(move || {
            let message = match store::Sqlite::open(&path)
                .map_err(|e| e.to_string())
                .and_then(|mut store| {
                    let ended =
                        agent::poll_background(&mut store, &config).map_err(|e| e.to_string())?;
                    let sent =
                        agent::deliver_ready(&mut store, &config).map_err(|e| e.to_string())?;
                    Ok((ended, sent))
                }) {
                Ok((0, 0)) => String::new(),
                Ok((ended, 0)) => format!("バックグラウンドの実行が {ended} 件終わりました"),
                Ok((_, sent)) => format!("問いの答えを {sent} 件エージェントに送りました"),
                Err(e) => format!("バックグラウンドの確認: {e}"),
            };
            let _ = tx.send(message);
        });
    }

    /// Watches which unread reply is open. A reply counts as read when the
    /// user moves off it (another row, box or agent, or the reply scrolled
    /// out of the agent's log) after it was open for `READ_AFTER`; a glance
    /// leaves it unread, and staying on it, or a popup over it, does not
    /// read it.
    fn observe_read(&mut self, now: Instant) {
        if self.mode != Mode::Desk {
            return;
        }
        let open = self.open_reply();
        let Some((id, through, since)) = self.reading else {
            self.reading = open.map(|(id, through)| (id, through, now));
            return;
        };
        // Still on it: the same reply, or its agent with the reply scrolled
        // out of the log.
        let same_agent = open.is_none() && self.picked_agent().and_then(|row| row.item) == Some(id);
        if open == Some((id, through)) || same_agent {
            return;
        }
        self.reading = open.map(|(id, through)| (id, through, now));
        if now.saturating_duration_since(since) >= READ_AFTER
            && self.store.mark_read(id, through).is_ok()
        {
            // Read now: on top of the read rows, not back in its old place.
            self.read_order.retain(|&x| x != id);
            self.read_order.insert(0, id);
            let _ = self.reload();
        }
    }

    /// Whether the TUI may be replaced now without cutting into what the
    /// user does: the plain desk, no popup, field, terminal or send under
    /// way, and no key or click for `reexec::IDLE`.
    fn quiet(&self, now: Instant) -> bool {
        self.mode == Mode::Desk
            && self.terminal.is_none()
            && self.outgoing.is_none()
            && self.mock_due.is_empty()
            && self.pending_no.is_none()
            && self.press.is_none()
            && self.edit_request.is_none()
            && self.run_request.is_none()
            && self
                .last_input
                .is_none_or(|at| now.saturating_duration_since(at) >= reexec::IDLE)
    }

    /// Where the user is, for the lazygtd that replaces this one.
    fn resume_state(&self, version: &str) -> reexec::Resume {
        reexec::Resume {
            version: version.to_owned(),
            selected_box: self.selected_box,
            item: self.row_item().map(|item| item.id),
            row: self.selected_row,
            question: self.focused_question,
            agents: self.agents.on,
            agent: self.agents.who.as_ref().map(who_text),
            detail_scroll: self.detail_scroll,
            query: self.query.clone(),
            mouse: self.mouse,
            read_order: self.read_order.clone(),
        }
    }

    /// Puts back where the user was in the lazygtd this one replaced.
    fn apply_resume(&mut self, resume: reexec::Resume) {
        self.query = resume.query;
        self.read_order = resume.read_order;
        self.mouse = resume.mouse;
        self.selected_box = resume.selected_box % BOXES.len();
        self.selected_row = resume.row;
        let _ = self.reload();
        let rows = &self.entries[self.selected_box];
        self.selected_row = resume
            .item
            .and_then(|id| rows.iter().position(|item| item.id == id))
            .unwrap_or(resume.row.min(rows.len().saturating_sub(1)));
        if self.selected_box == NEXT
            && let Some(id) = resume.question
            && self.questions.iter().any(|q| q.id == id)
        {
            self.focus_question(Some(id));
        }
        if resume.agents {
            self.agents.who = resume.agent.as_deref().and_then(who_from_text);
            self.focus_agents();
        }
        self.detail_scroll = resume.detail_scroll;
        self.status = format!("lazygtd を {} に入れ替えました", resume.version);
    }

    /// The unread reply open now: its item and the last unread message.
    fn open_reply(&self) -> Option<(i64, i64)> {
        if self.agents.on {
            // An agent's log can be long: only a reply on screen is open.
            return self.agents.seen;
        }
        let id = self.picked().filter(|item| item.unread_reply)?.id;
        let through = self
            .store
            .conversation(id)
            .ok()?
            .iter()
            .rev()
            .find(|m| m.role == "agent" && !m.read)?
            .id;
        Some((id, through))
    }

    /// The Agents pane: one row per agent at work, naming its item and what
    /// it does now. `0` or a click picks an agent for Details.
    fn draw_agents(&mut self, f: &mut Frame, rect: Rect) {
        let rows = self.agent_rows();
        let working = rows
            .iter()
            .filter(|r| r.phase == agent_pane::Phase::Working)
            .count();
        let footer = match (&self.agent_watch, &self.agent_list) {
            (Some(_), Some(Err(_))) => " 一覧を読めません ".to_owned(),
            _ => format!(" {working} 件動作中 "),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .style(BASE)
            .border_style(if self.agents.on { FOCUS } else { BASE })
            .title(" 0 エージェント ")
            .title_bottom(Line::from(footer).right_aligned());
        self.hits.agents = rect;
        let now = unix_now();
        // One line per agent, focused or not, like the rows of the boxes;
        // Details shows the picked agent in full.
        let capacity = usize::from(rect.height.saturating_sub(2));
        let picked = rows
            .iter()
            .position(|row| self.agents.on && Some(&row.who) == self.agents.who.as_ref());
        // Not all may fit; keep the picked one in view.
        let offset = picked.map_or(0, |at| (at + 1).saturating_sub(capacity));
        let mut lines = Vec::new();
        self.hits.agent_rows.clear();
        for (i, row) in rows.iter().enumerate().skip(offset) {
            let (head, doing) = self.describe_agent(row, now);
            let style = if picked == Some(i) {
                SELECTED
            } else if row.phase == agent_pane::Phase::Idle {
                DIM
            } else {
                BASE
            };
            self.hits.agent_rows.push(row.who.clone());
            lines.push(ListItem::new(format!("{head} · {doing}")).style(style));
        }
        if rows.is_empty() {
            lines.push(ListItem::new("動いているエージェントはいません").style(DIM));
        }
        f.render_widget(List::new(lines).block(block), rect);
    }

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        self.hits = Hits::default();
        if self.screen_area != area {
            self.reset_preview();
        }
        self.screen_area = area;
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            f.render_widget(
                Paragraph::new(if self.terminal.is_some() {
                    "lazygtd needs 66 columns and 27 rows. Resize to go on in the terminal."
                } else {
                    "lazygtd needs 66 columns and 27 rows. Resize to continue; Ctrl+C quits."
                })
                .wrap(Wrap { trim: true }),
                area,
            );
            return;
        }
        f.render_widget(Block::new().style(BASE), area);
        let [board, footer] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(2)]).areas(area);
        let [sidebar, right] =
            Layout::horizontal([Constraint::Percentage(42), Constraint::Fill(1)]).areas(board);
        let [detail, compose] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(6)]).areas(right);
        let (pane, slots) = sidebar_slots(sidebar, self.selected_box);
        self.draw_agents(f, pane);
        for (i, rect) in slots.into_iter().enumerate() {
            self.hits.boxes[i] = rect;
            let selected = i == self.selected_box;
            // The Agents pane takes the highlight, not the place in the box.
            let lit = selected && !self.agents.on;
            // Next Actions lists the questions of their own first, as rows
            // the cursor stops on like the tasks below them; a question asked
            // on a task it lists shows in that task's row instead.
            let standalone: Vec<i64> = if i == NEXT {
                self.standalone().iter().map(|q| q.id).collect()
            } else {
                Vec::new()
            };
            let asked = standalone.len();
            let focused = if selected {
                self.focused()
                    .and_then(|q| standalone.iter().position(|id| *id == q.id))
            } else {
                None
            };
            let total = asked + self.entries[i].len();
            let cursor = focused.unwrap_or(asked + self.selected_row);
            let position = if selected && total > 0 {
                cursor.min(total - 1) + 1
            } else {
                0
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .style(BASE)
                .border_style(if lit { FOCUS } else { BASE })
                .title(format!(" {} {} ", i + 1, BOXES[i]))
                .title_bottom(Line::from(format!(" {position} of {total} ")).right_aligned());
            if sidebar_collapsed(i, self.selected_box) {
                f.render_widget(block, rect);
                continue;
            }
            let capacity = rect.height.saturating_sub(2) as usize;
            // A live approval stays on the top row; `!` or a click opens it.
            let live = self
                .live_review
                .as_ref()
                .filter(|_| i == NEXT)
                .map(|notice| {
                    format!(
                        "! で開く: {}の承認待ち {}",
                        notice.provider,
                        self.question_item(Some(notice.item_id))
                    )
                });
            let capacity = capacity.saturating_sub(usize::from(live.is_some()));
            let offset = if selected {
                cursor.saturating_sub(capacity.saturating_sub(1))
            } else {
                0
            };
            let mut targets: Vec<_> = live.iter().map(|_| RowTarget::LiveReview).collect();
            let question_style = Style::new()
                .fg(Color::Rgb(224, 175, 104))
                .bg(BG)
                .add_modifier(Modifier::BOLD);
            let question_rows = if i == NEXT {
                self.question_rows()
            } else {
                Vec::new()
            };
            let questions: Vec<_> = question_rows
                .into_iter()
                .zip(standalone.iter())
                .enumerate()
                .skip(offset)
                .map(|(row, (text, &id))| {
                    targets.push(RowTarget::Question(id));
                    ListItem::new(text).style(if focused == Some(row) {
                        Style::new()
                            .fg(BG)
                            .bg(Color::Rgb(224, 175, 104))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        question_style
                    })
                })
                .collect();
            let skip = offset.saturating_sub(asked);
            targets.extend((skip..self.entries[i].len()).map(RowTarget::Item));
            self.hits.lists[i] = targets;
            let task_items = self.entries[i]
                .iter()
                .enumerate()
                .skip(skip)
                .map(|(row, item)| {
                    let on_item: Vec<&questions::Question> = self
                        .questions
                        .iter()
                        .filter(|q| q.item_id == Some(item.id))
                        .collect();
                    let picked = lit && focused.is_none() && row == self.selected_row;
                    ListItem::new(format!(
                        "{}{}{}{}",
                        asked_badge(&on_item),
                        if i == NEXT
                            && let Some(review) =
                                self.live_review.as_ref().filter(|n| n.item_id == item.id)
                        {
                            review.badge()
                        } else {
                            list_mark(item, self.spin)
                        },
                        // Next Actions holds only the user's turns, so it needs no owner.
                        if i != NEXT && (item.assignee == "agent" || item.agent_turn) {
                            "AI · "
                        } else {
                            ""
                        },
                        format_task(item, i, &self.today)
                    ))
                    .style(if on_item.is_empty() {
                        row_style(item, picked)
                    } else if picked {
                        // As a focused question row: the questions are in it.
                        Style::new()
                            .fg(BG)
                            .bg(Color::Rgb(224, 175, 104))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        question_style
                    })
                });
            let live = live.map(|row| ListItem::new(row).style(question_style));
            let items = live
                .into_iter()
                .chain(questions)
                .chain(task_items)
                .collect::<Vec<_>>();
            f.render_widget(List::new(items).block(block), rect);
        }
        // A question of its own fills Details alone; one asked on a task
        // shows above that task.
        let empty = if self.focused().is_some() {
            ""
        } else {
            "(empty box)"
        };
        let (title, messages) = self.detail_item().map_or_else(
            || (empty.into(), Vec::new()),
            |x| {
                let who = if x.assignee == "agent" {
                    "エージェント"
                } else {
                    "自分"
                };
                let mut summary =
                    format!("#{}  r{}  担当: {}\n\n{}", x.id, x.revision, who, x.title);
                let m = &x.planning;
                let messages = self.store.conversation(x.id).unwrap_or_default();
                if let Some(state) = handling_detail(
                    x,
                    &messages,
                    unix_now(),
                    self.spin,
                    self.direct_dispatch().then(|| self.queue_hint()),
                ) {
                    summary.push_str(&format!("\n\n{state}"));
                }
                if let Some(turn) = &m.your_turn {
                    summary.push_str(&format!("\n\n## あなたの番（m で済ませる）\n{turn}"));
                }
                for (label, value) in [
                    ("締切", &m.due),
                    ("確認日", &m.follow_up),
                    ("待ち相手", &m.who),
                    ("次にやること", &m.then),
                    ("監視URL（参照のみ）", &m.watch),
                    ("成果", &m.outcome),
                    ("略称", &m.short),
                    ("状態の変更日", &m.since),
                    ("作業場所", &m.workspace),
                    ("出どころ", &m.source),
                ] {
                    if let Some(v) = value {
                        summary.push_str(&format!("\n{label}: {v}"));
                    }
                }
                for link in &m.links {
                    summary.push_str(&format!("\n資料: {link}"));
                }
                if let Some(id) = x.project_id {
                    summary.push_str(&format!("\nプロジェクト: #{id}"));
                }
                if x.box_id == "projects"
                    && let Ok(steps) = self.store.steps(x.id)
                    && !steps.is_empty()
                {
                    summary.push_str("\n\n## ステップ（p で操作）");
                    for step in steps {
                        summary.push_str(&format!(
                            "\n- [{}] {} (#{} )",
                            step.state, step.title, step.id
                        ));
                    }
                }
                if let Some(path) = &self.profile_path
                    && let Ok(files) = local_files::artifact_files(path, x.id)
                    && !files.is_empty()
                {
                    summary.push_str("\n\n## 成果物（o で開く）");
                    for name in files {
                        summary.push_str(&format!("\n- {name}"));
                    }
                }
                if !x.body.is_empty() {
                    summary.push_str(&format!("\n\n{}", x.body));
                }
                if !x.instructions.is_empty() {
                    summary.push_str(&format!("\n\n指示: {}", x.instructions));
                }
                match self.store.latest_run(x.id) {
                    Ok(Some(run)) => {
                        let agent = self
                            .agent_config
                            .as_ref()
                            .map_or(run.provider.as_str(), |config| config.run_name(&run));
                        summary.push_str(&format!(
                            "\n\n担当のエージェント: {agent}{}",
                            run.session_name
                                .as_ref()
                                .map(|name| format!("（セッション {name}）"))
                                .unwrap_or_default()
                        ));
                        summary.push_str(&format!(
                            "\n実行 #{} · {} · {}",
                            run.id, run.provider, run.state
                        ));
                        if run.state == "running" {
                            summary.push_str(&format!(" ({})", run.activity));
                        }
                        if let Some(progress) = self.progress_for(&run) {
                            summary.push_str(&format!("\n{progress}"));
                        }
                        if let Some(native) = &run.session_id {
                            summary.push_str(&format!("\nセッション: {native}"));
                        }
                        summary.push_str(&format!("\n{}", run.result));
                    }
                    Err(e) => summary.push_str(&format!("\n\n実行状況の取得に失敗: {e}")),
                    Ok(None) => {}
                }
                for h in self.store.hook_results(x.id).unwrap_or_default() {
                    summary.push_str(&format!(
                        "\n{} #{}「{}」: {}",
                        h.kind.label(),
                        h.question,
                        h.title,
                        h.note.as_deref().unwrap_or("")
                    ));
                }
                for d in self.store.deliveries(x.id).unwrap_or_default() {
                    let state = match d.state.as_str() {
                        "pending" => "実行が止まったら送ります".to_owned(),
                        "sent" => "届けました".to_owned(),
                        _ => format!(
                            "届いていません（{}）。R で送り直す",
                            d.note.as_deref().unwrap_or("理由不明")
                        ),
                    };
                    summary.push_str(&format!(
                        "\n問い #{} の答え（実行 #{}）: {state}",
                        d.question, d.run_id
                    ));
                }
                if !messages.is_empty() {
                    summary.push_str("\n\n## エージェントとの会話（新しい順）");
                }
                (summary, messages)
            },
        );
        let profile = if self.demo {
            "DEMO (disposable)"
        } else {
            "WORK (saved locally)"
        };
        let question_status = if self.live_review.is_some() {
            self.live_review
                .as_ref()
                .map_or(String::new(), |n| format!(" ! {}の承認待ち", n.provider))
        } else if self.questions.is_empty() {
            String::new()
        } else {
            format!(
                " ! 問い {}（2 の次の行動の ◆ で y/n/o で答える）",
                self.questions.len()
            )
        };
        self.hits.detail = detail;
        self.hits.compose = compose;
        let inner = Block::bordered().inner(detail);
        // A focused question shows in full, as the question popup shows it;
        // one asked on a task says which of its questions it is, above it.
        let asked = self.focused().cloned().map(|q| {
            let hook = self.on_approval().map(|p| p.display().to_string());
            let about = self.question_item(q.item_id);
            let mut text = question_text(&q, &about, hook.as_deref(), inner.width, true);
            if let Some(task) = q.item_id.filter(|_| self.in_item(&q)) {
                let on_task = self.asked_on(task);
                let at = on_task.iter().position(|x| x.id == q.id).unwrap_or(0);
                let more = if on_task.len() > 1 {
                    "　j/k: この項目のほかの問い"
                } else {
                    ""
                };
                let heading = Line::styled(
                    format!(
                        "◆ この項目への問い {}/{}（下に項目の中身）{more}",
                        at + 1,
                        on_task.len()
                    ),
                    Style::new()
                        .fg(Color::Rgb(224, 175, 104))
                        .add_modifier(Modifier::BOLD),
                );
                for lines in [&mut text.lines, &mut text.tagged] {
                    lines.splice(0..0, [heading.clone(), Line::default()]);
                }
            }
            (q, text)
        });
        // Where the question ends in Details: it is read once its last line
        // has been on screen, whatever follows it.
        let question_max = asked.as_ref().map(|(_, text)| {
            let rows = Paragraph::new(text.lines.clone())
                .wrap(Wrap { trim: false })
                .line_count(inner.width.max(1));
            u16::try_from(rows.saturating_sub(usize::from(inner.height))).unwrap_or(u16::MAX)
        });
        let agent = self.picked_agent().map(|row| self.agent_detail(&row));
        let unread = agent.as_ref().and_then(|agent| agent.unread);
        let (title, turns) = match agent {
            Some(agent) => (agent.title, agent.turns),
            None if self.agents.on => ("動いているエージェントはいません".into(), Vec::new()),
            // An item's conversation, newest first: the latest reply is at
            // the top when it opens. (An agent's log opens at its end and
            // follows what is said, oldest first, like a terminal.)
            None => (
                title,
                messages
                    .iter()
                    .rev()
                    .map(|m| (m.role != "agent", speaker(m), m.body.clone()))
                    .collect(),
            ),
        };
        // An agent's log at its end stays there as more is said.
        let follow = self.agents.on
            && self.press.is_none()
            && self.selection.is_none()
            && self.detail_scroll >= self.detail_max;
        let text = DetailText {
            title,
            turns,
            question: asked.as_ref().map(|(_, text)| text.clone()),
            question_body: asked
                .as_ref()
                .map_or_else(String::new, |(q, _)| q.body.clone()),
        };
        // Only the draft on screen can be approved (the popup sets its own).
        self.shown_draft = asked.as_ref().and_then(|(_, text)| text.shown.clone());
        let paragraph = text.paragraph(inner.width, &mut render::Links::default());
        // The row of the log an unread reply starts on.
        let unread = unread.map(|(item, message, turn)| {
            let before = DetailText {
                title: text.title.clone(),
                turns: text.turns[..turn].to_vec(),
                ..Default::default()
            };
            let rows = before
                .paragraph(inner.width, &mut render::Links::default())
                .line_count(inner.width.max(1));
            ((item, message), rows + 1)
        });
        self.hits.detail_text = text;
        let lines = paragraph.line_count(inner.width.max(1));
        self.detail_page = (inner.height / 2).max(1);
        self.detail_max = lines
            .saturating_sub(usize::from(inner.height))
            .min(u16::MAX as usize) as u16;
        self.detail_scroll = if follow {
            self.detail_max
        } else {
            self.detail_scroll.min(self.detail_max)
        };
        let top = usize::from(self.detail_scroll);
        self.agents.seen = unread
            .filter(|(_, row)| (top..top + usize::from(inner.height)).contains(row))
            .map(|(reply, _)| reply);
        let mut block = Block::bordered().title(" Details ");
        // Width the question's own footer takes from the bottom border.
        let mut taken = 0;
        if let Some((q, _)) = &asked {
            let question_max = question_max.unwrap_or(self.detail_max);
            if self.detail_scroll >= question_max {
                self.question_read = Some(q.id);
            }
            block = Block::bordered()
                .title(format!(" {} #{} ", q.kind.label(), q.id))
                .border_style(Style::new().fg(Color::Rgb(224, 175, 104)));
            let (footer, warn) = inline_footer(
                q,
                question_max.saturating_sub(self.detail_scroll),
                self.question_read == Some(q.id),
                self.inline_nudged,
                self.pending_no == Some(q.id),
            );
            if !footer.is_empty() {
                taken = u16::try_from(unicode_width::UnicodeWidthStr::width(footer.as_str()))
                    .unwrap_or(u16::MAX);
                let style = if warn {
                    Style::new().fg(BG).bg(Color::Rgb(247, 118, 142))
                } else {
                    Style::new().fg(Color::Rgb(224, 175, 104))
                };
                block = block.title_bottom(Line::styled(footer, style).left_aligned());
            }
        }
        if self.detail_max > 0 {
            block = block.title_bottom(
                Line::from(detail_position(
                    self.detail_scroll,
                    inner.height,
                    lines,
                    inner.width.saturating_sub(taken),
                    &scroll_keys(self.typing_beside_details(), self.mouse),
                ))
                .right_aligned(),
            );
        }
        f.render_widget(
            paragraph.block(block).scroll((self.detail_scroll, 0)),
            detail,
        );
        if let Some(selection) = self.selection {
            let buffer = f.buffer_mut();
            for y in inner.top()..inner.bottom() {
                let row = usize::from(self.detail_scroll) + usize::from(y - inner.y);
                for x in inner.left()..inner.right() {
                    if selection.contains((row, x - inner.x))
                        && let Some(cell) = buffer.cell_mut((x, y))
                    {
                        cell.modifier.insert(Modifier::REVERSED);
                    }
                }
            }
        }
        if self.detail_max > 0 {
            // The thumb rides the right border, between the corners.
            let track = Rect {
                y: inner.y,
                height: inner.height,
                ..detail
            };
            let mut state = ScrollbarState::new(usize::from(self.detail_max) + 1)
                .viewport_content_length(usize::from(inner.height))
                .position(usize::from(self.detail_scroll));
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .track_symbol(Some("│"))
                    .thumb_symbol("┃")
                    .thumb_style(FOCUS),
                track,
                &mut state,
            );
        }
        let (reply, active) = match &self.mode {
            Mode::Compose(_, draft) | Mode::Tell(_, draft) => {
                let inner = Block::bordered().inner(compose);
                let (lines, (x, y)) = draft.view(inner.width, inner.height);
                f.set_cursor_position((inner.x + x, inner.y + y));
                self.hits.field = Some(inner);
                (Text::from(lines), true)
            }
            _ if self.agents.on => (self.agent_reply_hint().0.into(), false),
            _ if self.focused().is_some() => (
                "問いには y・n・o で答えます（Enter: 選択肢の画面）".into(),
                false,
            ),
            _ if self.picked().is_some() => ("Enter: 指示・返事を書く".into(), false),
            _ => ("タスクを選ぶと入力できます".into(), false),
        };
        let target = match &self.mode {
            Mode::Compose(item, _) => Some(item),
            _ => self.picked(),
        };
        let caption = if self.demo {
            " エージェントへ（デモ） ".to_owned()
        } else if let Some(config) = &self.agent_config {
            format!(
                " エージェントへ（{}・送信前に確認） ",
                config.display_name()
            )
        } else if self.direct_dispatch() {
            " エージェントへ（ローカルに保存） ".to_owned()
        } else if let Mode::Tell(who, _) = &self.mode {
            format!(" エージェントへ（{}宛て） ", agent_desk::agent_name(who))
        } else if let (None, Some(to)) = (target, self.agent_reply_hint().1) {
            format!(" エージェントへ（{to}宛て） ")
        } else if let Some(item) = target {
            format!(" エージェントへ（{}宛て） ", recipient(item))
        } else {
            " エージェントへ ".to_owned()
        };
        f.render_widget(
            Paragraph::new(reply)
                .style(BASE)
                .block(
                    Block::bordered()
                        .border_style(if active { FOCUS } else { BASE })
                        .title(caption),
                )
                .wrap(Wrap { trim: false }),
            compose,
        );
        let line = match &self.mode {
            Mode::Compose(..) | Mode::Tell(..) => Line::from(
                "Enter: 確定   Ctrl+J / Shift+Enter: 改行   Ctrl+B/F/A/E: 移動   Esc: 取消",
            ),
            Mode::Filter(query) => {
                let hint = "   Enter: apply   Esc: cancel";
                let room = footer.width.saturating_sub(1 + hint.len() as u16);
                let (mut lines, (x, _)) = query.view(room, 1);
                f.set_cursor_position((footer.x + 1 + x, footer.y + 1));
                self.hits.field = Some(Rect::new(footer.x + 1, footer.y + 1, room, 1));
                let mut spans = vec![Span::raw("/")];
                spans.extend(lines.remove(0).spans);
                spans.push(Span::raw(hint));
                Line::from(spans)
            }
            _ if self.focused().is_some() => Line::from(
                "y 承認・推奨  n×2 見送る  o 文で答える  Enter 選択肢  Space 読む  j/k rows  ? help",
            ),
            _ if self.agents.on && self.agent_config.is_some() => {
                Line::from("j/k 選択  N 新しい依頼  Enter 書く  s 送信確認  g 項目  Esc 戻る")
            }
            _ if self.agents.on => Line::from(
                "j/k エージェント  Enter 書く  g 項目を開く  Ctrl+D/U 読む  Esc 戻る  ? help",
            ),
            _ if !self.query.is_empty() => Line::from(format!(
                "Filter: {}   / edit   Esc clear   ? help",
                self.query
            )),
            _ => {
                Line::from("0 agents  1-6 box  j/k rows  c add  T 端末  $ コマンド  ? help  q quit")
            }
        };
        f.render_widget(
            Paragraph::new(vec![
                Line::from(format!("{profile}{question_status}  {}", self.status)),
                line,
            ])
            .style(Style::new().fg(BLUE).bg(BG)),
            footer,
        );
        match &self.mode {
            Mode::Desk | Mode::Filter(_) | Mode::Compose(..) | Mode::Tell(..) => {}
            Mode::Terminal => self.draw_terminal(f),
            Mode::Commands(codes, row) => {
                let mut text = float_term::command_lines(codes, *row).1.join("\n");
                let code = codes.get(*row).map_or("", String::as_str);
                let shown: Vec<_> = code.lines().take(8).map(render::reveal).collect();
                let more = if code.lines().count() > 8 {
                    "\n…"
                } else {
                    ""
                };
                text.push_str(&format!(
                    "\n\nj/k: 選ぶ　Enter: 端末の入力欄に入れる（実行しない）　Esc: 戻る\n\n{}{more}",
                    shown.join("\n").replace('\t', "    ")
                ));
                self.hits.popup = Some(popup(f, area, "端末で使うコマンド", text, 24));
            }
            Mode::Help => {
                self.hits.popup = Some(popup(f, area, "Keys", "1-6 or h/l/Tab: box  j/k: row\n0: agents  N: new (/work NAME task)  Enter: write  g: item\nc: add  f: move  x: done  r: reload\na: assign  i: instructions  s: preview send (demo: simulate)\ne: body  /: filter  Ctrl+D/U PgDn/PgUp: scroll details\np: steps  t: settings  !: questions  Enter: reply\nquestion rows in 2: y approve/recommended  n n: decline  o: write  Enter: choices\nR: resend failed answers  m: clear your turn  X: done items\nE: external editor  o: artifacts  w: check demo watch\nM: mouse on/off (off: drag selects text)\nclick a link in Details: open it  click code: copy it\ndrag in Details: copy the text dragged over\nT: terminal  $: code from Details on its command line\n   (in it, Ctrl+Q: close)\n?: help   q: close this panel or quit".into(), 19));
            }
            Mode::Add(draft) => {
                let (rect, field) = editor_popup(
                    f,
                    area,
                    "Add Inbox item",
                    "",
                    draft,
                    &editor_hint("Enter: add", true),
                    LARGE_POPUP,
                );
                self.hits.popup = Some(rect);
                self.hits.field = Some(field);
            }
            Mode::Instruct(_, draft) => {
                let (rect, field) = editor_popup(
                    f,
                    area,
                    "Agent instructions",
                    "",
                    draft,
                    &editor_hint("Enter: save locally", true),
                    (POPUP_WIDTH, 11),
                );
                self.hits.popup = Some(rect);
                self.hits.field = Some(field);
            }
            Mode::EditBody(_, draft) => {
                let (rect, field) = editor_popup(
                    f,
                    area,
                    "Edit body",
                    "",
                    draft,
                    &editor_hint("Enter: save", true),
                    (POPUP_WIDTH, 11),
                );
                self.hits.popup = Some(rect);
                self.hits.field = Some(field);
            }
            Mode::Plan(_, draft) => {
                let (rect, field) = editor_popup(
                    f,
                    area,
                    "項目の情報",
                    "due=YYYY-MM-DD / 空で解除\n連絡待ち: follow_up= / who= / then= / watch=\nプロジェクト: outcome= / short=　共通: links= / workspace=\n",
                    draft,
                    "\nEnter: 保存　Esc: 取消",
                    (POPUP_WIDTH, 10),
                );
                self.hits.popup = Some(rect);
                self.hits.field = Some(field);
            }
            Mode::Steps(id, row) => {
                // As large as the other large popups, shrunk to fit a small
                // terminal; the steps take what the keys leave.
                let rect = popup_rect_sized(area, LARGE_POPUP.0, LARGE_POPUP.1);
                let steps = self.store.steps(*id).unwrap_or_default();
                let rows = step_rows(Block::bordered().inner(rect).height);
                let lines = step_lines(&steps, *row, rows).1.join("\n");
                clear_popup(f, rect);
                f.render_widget(
                    Paragraph::new(format!(
                        "{lines}\n\nc: 作る　a: 既存IDを追加　d: 外す　x: 完了\nJ/K: 順序　j/k: 選択　Esc: 戻る"
                    ))
                    .block(Block::bordered().title("プロジェクトのステップ"))
                    .wrap(Wrap { trim: false }),
                    rect,
                );
                self.hits.popup = Some(rect);
            }
            Mode::StepInput(_, _, existing, draft) => {
                let (rect, field) = editor_popup(
                    f,
                    area,
                    if *existing {
                        "追加するタスクID"
                    } else {
                        "ステップを作る"
                    },
                    "",
                    draft,
                    &editor_hint("Enter: 追加", !*existing),
                    (POPUP_WIDTH, 11),
                );
                self.hits.popup = Some(rect);
                self.hits.field = Some(field);
            }
            Mode::Question(id) => {
                if let Some(q) = self.questions.iter().find(|q| q.id == *id) {
                    let hook = self.on_approval().map(|p| p.display().to_string());
                    let about = self.question_item(q.item_id);
                    let rect = popup_rect_sized(area, LARGE_POPUP.0, LARGE_POPUP.1);
                    let (width, height) = (rect.width, rect.height);
                    let text =
                        question_text(q, &about, hook.as_deref(), width.saturating_sub(2), false);
                    self.shown_draft = text.shown.clone();
                    let lines = text.lines.clone();
                    self.question_page = height.saturating_sub(4).max(1);
                    let block = Block::bordered()
                        .title(q.kind.label())
                        .border_style(Style::new().fg(Color::Rgb(224, 175, 104)));
                    let count = Paragraph::new(lines.clone())
                        .block(block.clone())
                        .wrap(Wrap { trim: false })
                        .line_count(width - 2);
                    self.question_end =
                        count.saturating_sub(height as usize).min(u16::MAX as usize) as u16;
                    self.question_scroll = self.question_scroll.min(self.question_end);
                    let (footer, warn) = question_footer(
                        q.kind,
                        self.question_end - self.question_scroll,
                        self.question_nudged,
                    );
                    let style = if warn {
                        Style::new().fg(BG).bg(Color::Rgb(247, 118, 142))
                    } else {
                        Style::new().fg(Color::Rgb(224, 175, 104))
                    };
                    let block = block.title_bottom(Line::styled(footer, style).centered());
                    let paragraph = Paragraph::new(lines)
                        .style(BASE)
                        .block(block)
                        .wrap(Wrap { trim: false });
                    clear_popup(f, rect);
                    f.render_widget(paragraph.scroll((self.question_scroll, 0)), rect);
                    self.hits.popup = Some(rect);
                    self.hits.question = Some(text);
                }
            }
            Mode::Closed(items, row) => {
                let mut text = closed_lines(items, *row).1.join("\n");
                if items.is_empty() {
                    text = "済んだ項目はありません".into();
                }
                if let Some(x) = items.get(*row) {
                    let body = x.body.lines().take(8).collect::<Vec<_>>().join("\n");
                    text.push_str(&format!(
                        "\n\n## #{} {}\n箱: {}{}\n\n{body}",
                        x.id,
                        x.title,
                        x.box_id,
                        x.planning
                            .source
                            .as_ref()
                            .map(|s| format!("\n出どころ: {s}"))
                            .unwrap_or_default()
                    ));
                }
                text.push_str("\n\nj/k: 選ぶ　Esc / X: 戻る（読むだけ。reopen は CLI）");
                {
                    self.hits.popup = Some(popup(f, area, "済んだ項目", text, 24));
                }
            }
            Mode::Artifacts => {
                self.hits.popup = Some(popup(f,area,"成果物（デモ）","report.md\n\n## 試作の確認結果\nタイトルと本文からタスクを作成できました。\n次は、実行結果を「次の行動」で確認してください。\n\nEsc: 閉じる".into(),10));
            }
            Mode::LiveReview => {
                self.note_visible = false;
                if let Some(notice) = &self.live_review {
                    let remaining = notice
                        .deadline
                        .saturating_duration_since(Instant::now())
                        .as_secs();
                    let base = format!(
                        "{} / 残り {remaining} 秒
",
                        notice.provider
                    );
                    let height = area.height.saturating_sub(4).min(32);
                    let width = area.width.min(64).saturating_sub(2);
                    let note = self
                        .review_settings
                        .as_ref()
                        .and_then(|c| c.note.as_deref());
                    let detail = notice.detail.as_deref().unwrap_or("");
                    let mut body = format!(
                        "{base}\n要求: {}\n{detail}\nこの画面では実行権限は与えません。\nn / Esc: 拒否　c: 実行を中断",
                        notice.method
                    );
                    if notice.method == "item/tool/call"
                        && let Some(note) = note
                    {
                        let destination = self
                            .agent_config
                            .as_ref()
                            .map_or_else(String::new, agent::Config::destination);
                        let candidate = format!(
                            "{base}送信先: {destination}
{}

{}

y: この全文を一度だけ送信
n / Esc: 拒否　c: 実行を中断",
                            note.path().display(),
                            note.content()
                        );
                        self.note_visible = Paragraph::new(candidate.as_str())
                            .wrap(Wrap { trim: false })
                            .line_count(width)
                            <= usize::from(height.saturating_sub(2));
                        body = if self.note_visible {
                            candidate
                        } else {
                            format!(
                                "{base}
メモ全文が見えないため許可できません。
端末を広げるか拒否してください。
n / Esc: 拒否　c: 実行を中断"
                            )
                        };
                    }
                    {
                        self.hits.popup =
                            Some(popup(f, area, "エージェントの承認待ち", body, height));
                    };
                }
            }
            Mode::SendConfirm(item, prompt) => {
                // Show the workspace this item will use, not the default one.
                let resolved = match self
                    .agent_config
                    .as_ref()
                    .map(|c| agent::resolve(&*self.store, item, c))
                    .transpose()
                {
                    Ok(config) => config,
                    Err(e) => {
                        self.can_confirm = false;
                        {
                            self.hits.popup = Some(popup(
                                f,
                                area,
                                "外部送信の確認",
                                format!("送信できません: {e}\nEsc: 戻る"),
                                8,
                            ));
                        };
                        return;
                    }
                };
                let scope = if self
                    .review_settings
                    .as_ref()
                    .is_some_and(|s| s.note.is_some())
                {
                    "ファイル読み取り: 無効を要求。指定メモは別の確認が必要".into()
                } else {
                    resolved
                        .as_ref()
                        .map_or_else(String::new, agent::Config::launch_summary)
                };
                let history = resolved
                    .as_ref()
                    .and_then(agent::Config::history_warning)
                    .unwrap_or("");
                let review = self.review_settings.as_ref().map_or_else(String::new, |s| {
                    format!("\n{}（対話確認つき）", s.provider.label())
                });
                let preview = if item.agent_active {
                    let workspace = resolved
                        .as_ref()
                        .map_or_else(String::new, |c| c.workspace().display().to_string());
                    let Some(run) = self.store.latest_run(item.id).ok().flatten().filter(|r| {
                        r.state == "running"
                            && r.background
                                .as_deref()
                                .is_some_and(|h| h.starts_with("worker-"))
                    }) else {
                        self.can_confirm = false;
                        self.hits.popup = Some(popup(
                            f,
                            area,
                            "外部送信の確認",
                            "送信先の実行を確認できません。追加指示は未送信です。\nEsc: 戻る"
                                .into(),
                            8,
                        ));
                        return;
                    };
                    let target = format!("{} 実行 #{}（項目 #{}）", run.provider, run.id, item.id);
                    format!(
                        "実行中の worker に追加指示を送信\n送信先: {target}\nworktree: {workspace}\n\n{prompt}"
                    )
                } else {
                    let destination = resolved
                        .as_ref()
                        .map_or_else(String::new, agent::Config::destination);
                    format!(
                        "送信先: {destination}\n{scope}{review}\n{}{}\n\n{prompt}",
                        resolved
                            .as_ref()
                            .map_or(agent::TRUST_WARNING, agent::Config::warning),
                        if history.is_empty() {
                            String::new()
                        } else {
                            format!("\n{history}")
                        }
                    )
                };
                let rect = popup_rect_sized(area, LARGE_POPUP.0, area.height.saturating_sub(2));
                clear_popup(f, rect);
                let block = Block::bordered().title("外部送信の確認");
                let [body, footer] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)])
                    .areas(block.inner(rect));
                f.render_widget(block, rect);
                let paragraph = Paragraph::new(preview).wrap(Wrap { trim: false });
                let end = usize::from(self.send_offset) + usize::from(body.height);
                self.can_confirm = paragraph.line_count(body.width) <= end;
                self.send_next = None;
                let hint = if self.can_confirm {
                    "y: この内容で送信　g: 先頭　Esc: 戻る"
                } else if let Ok(next) = u16::try_from(end) {
                    self.send_next = Some(next);
                    "Space: 続き　g: 先頭　最後まで確認後に送信　Esc: 戻る"
                } else {
                    "長すぎるため agent-preview / agent-run を利用　Esc: 戻る"
                };
                f.render_widget(paragraph.scroll((self.send_offset, 0)), body);
                f.render_widget(Paragraph::new(hint), footer);
                self.hits.popup = Some(rect);
            }
            Mode::QuestionText(_, _, _, draft) => {
                let (rect, field) = editor_popup(
                    f,
                    area,
                    "問いへの回答",
                    "",
                    draft,
                    &editor_hint("Enter: 記録", true),
                    LARGE_POPUP,
                );
                self.hits.popup = Some(rect);
                self.hits.field = Some(field);
            }
            Mode::Move(item) => {
                self.hits.popup = Some(popup(f, area, "Move item", move_lines(item).join("\n"), 8));
            }
        }
    }
}

/// An agent of the Agents pane as text, to hand to the next lazygtd.
fn who_text(who: &agent_pane::Who) -> String {
    match who {
        agent_pane::Who::Intake => "intake".into(),
        agent_pane::Who::Orchestrator => "orchestrator".into(),
        agent_pane::Who::Run(id) => format!("run:{id}"),
        agent_pane::Who::Worker(name) => format!("worker:{name}"),
    }
}

fn who_from_text(text: &str) -> Option<agent_pane::Who> {
    match text {
        "intake" => Some(agent_pane::Who::Intake),
        "orchestrator" => Some(agent_pane::Who::Orchestrator),
        _ if text.starts_with("run:") => text[4..].parse().ok().map(agent_pane::Who::Run),
        _ => text
            .strip_prefix("worker:")
            .map(|name| agent_pane::Who::Worker(name.to_owned())),
    }
}

/// Who a message from "エージェントへ" goes to: the worker named on the first
/// line of the instructions (`worker: NAME`), else the orchestrator.
fn recipient(item: &Item) -> String {
    item.instructions
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("worker:"))
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.contains(char::is_whitespace))
        .map_or_else(|| "窓口".to_owned(), |name| format!("worker {name} "))
}

/// Where the conversation with the agent stands, as one mark in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handling {
    /// The user's words wait for the orchestrator (or the next run) to pick them up.
    Queued,
    /// An agent has them, or a run is going, and the reply has not come yet.
    Working,
    /// An agent reply waits to be read.
    Replied,
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

impl Handling {
    /// The list mark with its trailing space.
    fn mark(self, spin: usize) -> &'static str {
        const SPINNING: [&str; 10] = ["⠋ ", "⠙ ", "⠹ ", "⠸ ", "⠼ ", "⠴ ", "⠦ ", "⠧ ", "⠇ ", "⠏ "];
        match self {
            Self::Queued => "◌ ",
            Self::Working => SPINNING[spin % SPINNING.len()],
            Self::Replied => "● ",
        }
    }
}

fn handling(item: &Item) -> Option<Handling> {
    if item.pending_message {
        Some(Handling::Queued)
    } else if item.unread_reply {
        Some(Handling::Replied)
    } else if item.agent_active || item.agent_turn {
        Some(Handling::Working)
    } else {
        None
    }
}

/// The mark before a row in the boxes. An unread reply shows as the row's
/// green text (`row_style`), not as a mark; a queued or running turn keeps its
/// mark.
fn list_mark(item: &Item, spin: usize) -> &'static str {
    match handling(item) {
        None | Some(Handling::Replied) => "",
        Some(h) => h.mark(spin),
    }
}

/// The mark before a task a question waits on: what kind it is, or how
/// many there are.
fn asked_badge(asked: &[&questions::Question]) -> String {
    match asked {
        [] => String::new(),
        [q] => format!("◆ {} · ", q.kind.label()),
        many => format!("◆ 問い {} 件 · ", many.len()),
    }
}

/// How a row in the boxes is drawn. An unread agent reply turns the text
/// green, and the cursor on it turns green, so the row stays green-marked
/// while it is picked; it goes back to plain once the reply is read.
fn row_style(item: &Item, picked: bool) -> Style {
    match (item.unread_reply, picked) {
        (false, false) => BASE,
        (false, true) => SELECTED,
        (true, false) => Style::new().fg(GREEN).bg(BG),
        (true, true) => Style::new().fg(BG).bg(GREEN),
    }
}

/// One row of the Agents pane: the mark, who and the item, then what it
/// does now (the step in progress, else the last move the store knows) and
/// the goal of its task list, else the item's title.
fn agent_row(
    row: &agent_pane::Row,
    item: Option<&Item>,
    messages: &[talk::Message],
    run: Option<&store::AgentRun>,
    run_name: &str,
    now: Option<i64>,
    spin: usize,
) -> (String, String) {
    use agent_pane::{Phase, Who};
    let mark = match row.phase {
        Phase::Working => Handling::Working.mark(spin),
        Phase::Queued => Handling::Queued.mark(spin),
        Phase::Replied => Handling::Replied.mark(spin),
        Phase::Idle => "· ",
    };
    let who = match &row.who {
        Who::Intake => run_name,
        Who::Orchestrator => "窓口",
        Who::Worker(name) => name.as_str(),
        Who::Run(_) => run_name,
    };
    let since = |m: Option<&talk::Message>| m.and_then(|m| ago(&m.written_at, now?));
    let delivered = messages
        .iter()
        .rev()
        .find(|m| m.role == "user" && (m.delivered_to.is_some() || m.run_id.is_some()));
    let step = row.session.as_ref().and_then(|s| {
        let step = s.step.as_ref()?;
        Some(format!("{step}（{}/{}）", s.done, s.total))
    });
    let doing = step.unwrap_or_else(|| match row.phase {
        Phase::Queued if matches!(row.who, Who::Run(_)) => "未送信".into(),
        Phase::Queued if row.who == Who::Orchestrator => "受け取り待ち".into(),
        Phase::Queued => "窓口の届け待ち".into(),
        Phase::Replied => "返事が届いています".into(),
        Phase::Working => match (run, since(delivered)) {
            (Some(run), _) => format!("実行 #{}（{}）", run.id, run.activity),
            (None, Some(ago)) if item.is_some_and(|i| i.agent_turn) => format!("届けて{ago}"),
            _ => "作業中".into(),
        },
        Phase::Idle if row.who == Who::Intake => "新しい依頼（Enter）".into(),
        Phase::Idle if row.item.is_some() => "返事を待っています".into(),
        Phase::Idle => "待機中".into(),
    });
    let mut head = format!("{mark}{who}");
    let mut doing = doing;
    if let Some(item) = item {
        head.push_str(&format!(" #{}", item.id));
        // What the worker was given to do, else the item it holds.
        let goal = row.session.as_ref().and_then(|s| s.goal.as_deref());
        doing.push_str(&format!(" · {}", goal.unwrap_or(&item.title)));
    }
    if row.more > 0 {
        head.push_str(&format!("（ほか {} 件）", row.more));
    }
    (head, doing)
}

/// Who wrote a message in Details, and where the user's words went.
fn speaker(m: &talk::Message) -> String {
    if m.role == "agent" {
        "エージェント".to_owned()
    } else if m.delivered_to.as_deref() == Some("orchestrator") {
        "自分（窓口に届けた）".to_owned()
    } else if let Some(to) = &m.delivered_to {
        format!("自分（{to} に届けた）")
    } else if m.run_id.is_none() {
        "自分（未送信）".to_owned()
    } else {
        "自分".to_owned()
    }
}

/// The Details section that spells out the list mark: who has the user's
/// words and since when.
fn handling_detail(
    item: &Item,
    messages: &[talk::Message],
    now: Option<i64>,
    spin: usize,
    queue_hint: Option<&str>,
) -> Option<String> {
    // Deliveries keep no time the TUI reads, so count from the writing.
    let sent = |m: Option<&talk::Message>| {
        m.and_then(|m| ago(&m.written_at, now?))
            .map(|ago| format!("（{ago}前に送信）"))
            .unwrap_or_default()
    };
    let spinner = SPINNER[spin % SPINNER.len()];
    Some(match handling(item)? {
        Handling::Queued => {
            if let Some(hint) = queue_hint {
                return Some(format!("## ◌ 未送信\n{hint}"));
            }
            let first = messages
                .iter()
                .find(|m| m.role == "user" && m.run_id.is_none() && m.delivered_to.is_none());
            let who = recipient(item);
            let (waits, then) = if who == "窓口" {
                ("窓口がまだ受け取っていません", "受け取ると")
            } else {
                ("窓口がまだ届けていません", "届くと")
            };
            format!(
                "## ◌ 受け取り待ち\n宛先: {}{}\n{waits}。{then}「{spinner} 対応中」に変わります。",
                who.trim_end(),
                sent(first)
            )
        }
        Handling::Working => {
            let last = messages.iter().rev().find(|m| m.role == "user");
            let who = match last {
                Some(m) if m.delivered_to.as_deref() == Some("orchestrator") => "窓口".to_owned(),
                Some(talk::Message {
                    delivered_to: Some(to),
                    ..
                }) => format!("worker {to}"),
                Some(talk::Message {
                    run_id: Some(run), ..
                }) => format!("エージェント（実行 #{run}）"),
                _ => String::new(),
            };
            // Without the turn, the last words were answered already; only a run goes on.
            if who.is_empty() || !item.agent_turn {
                format!("## {spinner} 対応中\nエージェントが動いています。")
            } else {
                format!(
                    "## {spinner} 対応中\n受け取り: {who}{}\n返事を待っています。返事か「あなたの番」が届くと、次の行動に戻ります。",
                    sent(last)
                )
            }
        }
        Handling::Replied => {
            "## ● 返事が届いています\n下の「エージェントとの会話」の先頭（いちばん新しいもの）を読んでください。"
                .to_owned()
        }
    })
}

fn unix_now() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
}

/// Seconds since the Unix epoch of a stored UTC time (`YYYY-MM-DDTHH:MM:SS…Z`).
fn unix_time(at: &str) -> Option<i64> {
    let num = |range: std::ops::Range<usize>| at.get(range)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, min, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from 1970-01-01 in the proleptic Gregorian calendar.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + min * 60 + sec)
}

/// How long ago `at` was, in its largest whole unit.
fn ago(at: &str, now: i64) -> Option<String> {
    let s = (now - unix_time(at)?).max(0);
    Some(match s {
        0..60 => format!("{s}秒"),
        60..3_600 => format!("{}分", s / 60),
        3_600..86_400 => format!("{}時間", s / 3_600),
        _ => format!("{}日", s / 86_400),
    })
}

/// A list row: the review reasons, then what the box is about, then the
/// title. The title stays the request; in front of it, Next Actions puts the
/// user's next move (the first line of "あなたの番") and Waiting For puts
/// since when and on whom the item waits, so the clipped end of a long row
/// is the part the user already knows.
fn format_task(item: &Item, shown: usize, today: &str) -> String {
    let mut reasons = planning::review_reasons(&item.planning, &item.box_id, today);
    if item.agent_review {
        reasons.push("確認");
    }
    if item.planning.calendar_action {
        reasons.push("カレンダーに入れる");
    }
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if !reasons.is_empty() {
        parts.push(reasons.join("/"));
    }
    match shown {
        NEXT => parts.extend(first_line(item.planning.your_turn.as_deref())),
        WAITING => {
            let since = item
                .planning
                .since
                .as_deref()
                .and_then(|since| short_date(since, today))
                .map(|since| format!("{since}〜"));
            let who = first_line(item.planning.who.as_deref());
            let lead = [since, who].into_iter().flatten().collect::<Vec<_>>();
            if !lead.is_empty() {
                parts.push(lead.join(" "));
            }
        }
        _ => {}
    }
    parts.push(item.title.clone());
    parts.join(" · ")
}

/// The first line of a text that is not blank, trimmed.
fn first_line(text: Option<&str>) -> Option<String> {
    text?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// `YYYY-MM-DD` as `M/D`, with the year only when it is not this year's.
fn short_date(date: &str, today: &str) -> Option<String> {
    let year = date.get(0..4).filter(|y| y.parse::<u32>().is_ok())?;
    let num = |range: std::ops::Range<usize>| date.get(range)?.parse::<u32>().ok();
    let (month, day) = (num(5..7)?, num(8..10)?);
    Some(if today.get(0..4) == Some(year) {
        format!("{month}/{day}")
    } else {
        format!("{year}/{month}/{day}")
    })
}

/// The Details footer when the text runs past the box: the shown lines out of
/// all of them, and the keys that scroll, dropped first when the box is narrow.
/// The keys that scroll Details now: an input field beside it takes Ctrl+D/U.
fn scroll_keys(typing: bool, wheel: bool) -> String {
    let keys = if typing {
        "PgDn/PgUp"
    } else {
        "Ctrl+D/U PgDn/PgUp"
    };
    let wheel = if wheel { "・ホイール" } else { "" };
    format!("{keys}{wheel}")
}

fn detail_position(scroll: u16, rows: u16, lines: usize, room: u16, keys: &str) -> String {
    let first = usize::from(scroll) + 1;
    let last = (usize::from(scroll) + usize::from(rows)).min(lines);
    let more = if last < lines { " ▼" } else { "" };
    let position = format!(" {first}-{last}/{lines}行{more} ");
    let keys = format!("{position}{keys}: スクロール ");
    if unicode_width::UnicodeWidthStr::width(keys.as_str()) + 2 <= usize::from(room) {
        keys
    } else {
        position
    }
}

/// The rows of the steps popup's inner height left for the steps, below
/// which a blank line and the two lines of keys go.
fn step_rows(inner_height: u16) -> usize {
    usize::from(inner_height.saturating_sub(3)).max(1)
}

/// The steps the steps popup lists around the selected `row`, `rows` of them
/// at most: the index of the first one and a line for each. The list scrolls
/// to keep two steps below the selected one in view while there are more.
fn step_lines(steps: &[planning::Step], row: usize, rows: usize) -> (usize, Vec<String>) {
    let rows = rows.max(1);
    let from = (row + 3)
        .saturating_sub(rows)
        .min(steps.len().saturating_sub(rows))
        .min(row);
    let lines = steps
        .iter()
        .enumerate()
        .skip(from)
        .take(rows)
        .map(|(i, s)| {
            let mark = if i == row { ">" } else { " " };
            format!("{mark} [{}] #{} {}", s.state, s.id, s.title)
        })
        .collect();
    (from, lines)
}

/// The done items the closed popup lists around the selected `row`: the
/// index of the first one and a line for each.
fn closed_lines(items: &[Item], row: usize) -> (usize, Vec<String>) {
    let from = row.saturating_sub(5);
    let lines = items
        .iter()
        .enumerate()
        .skip(from)
        .take(8)
        .map(|(i, x)| {
            let mark = if i == row { ">" } else { " " };
            let state = if x.archived { "archived" } else { "done" };
            format!("{mark} #{} [{state}] {}", x.id, x.title)
        })
        .collect();
    (from, lines)
}

/// Which of `lines`, shown wrapped from the top of a popup's inner `width`,
/// row `dy` falls on.
fn wrapped_line(lines: &[String], width: u16, dy: u16) -> Option<usize> {
    let mut top = 0;
    for (i, line) in lines.iter().enumerate() {
        top += Paragraph::new(line.as_str())
            .wrap(Wrap { trim: false })
            .line_count(width.max(1));
        if usize::from(dy) < top {
            return Some(i);
        }
    }
    None
}

/// The key of the "N label" choice under column `x` of a line of choices
/// separated by two spaces, such as "1 Inbox  2 次の行動".
fn choice_at(line: &str, x: u16) -> Option<char> {
    let mut start = 0;
    for choice in line.split("  ") {
        let end = start + unicode_width::UnicodeWidthStr::width(choice);
        if (start..end).contains(&usize::from(x)) {
            return choice.chars().next().filter(char::is_ascii_digit);
        }
        start = end + 2;
    }
    None
}

/// The lines of the move popup; the choices are "N label" pairs.
fn move_lines(item: &Item) -> Vec<String> {
    vec![
        format!("#{}: {}", item.id, item.title),
        "1 Inbox  2 次の行動  3 プロジェクト".into(),
        "4 連絡待ち  5 いつか  6 資料".into(),
        "9: カレンダーに入れる（次の行動）".into(),
        "Esc: cancel".into(),
    ]
}

fn editor_hint(action: &str, multiline: bool) -> String {
    if multiline {
        format!("\n{action}  Ctrl+J / Shift+Enter: newline  Esc: cancel")
    } else {
        format!("\n{action}  Esc: cancel")
    }
}

/// Columns kept free at the right of a draft field `width` columns wide.
///
/// While an input method composes text (Japanese before conversion), the
/// terminal draws the composing text itself, from the cursor rightwards over
/// whatever cells are there, without wrapping. lazygtd is not told about it,
/// so the text ran over the popup's right border and out of the popup. The
/// draft wraps this many columns before the border instead, which leaves the
/// composing text room to the right of the cursor.
fn ime_room(width: u16) -> u16 {
    (width / 4).min(24)
}

/// A popup of `(width, height)` with fixed `head` and `foot` lines around an
/// editable draft, with the terminal cursor at the draft's cursor. Returns
/// the popup and the draft's field.
fn editor_popup(
    f: &mut Frame,
    area: Rect,
    title: &str,
    head: &str,
    draft: &Draft,
    foot: &str,
    (width, height): (u16, u16),
) -> (Rect, Rect) {
    let rect = popup_rect_sized(area, width, height);
    let block = Block::bordered().title(title);
    let inner = block.inner(rect);
    let field_width = inner.width - ime_room(inner.width);
    let head: Vec<Line> = head.lines().map(Line::from).collect();
    let foot: Vec<Line> = foot.lines().map(Line::from).collect();
    let rows = inner
        .height
        .saturating_sub((head.len() + foot.len()) as u16)
        .max(1);
    let (mut body, (x, y)) = draft.view(field_width, rows);
    body.resize(usize::from(rows), Line::default());
    let top = head.len() as u16;
    clear_popup(f, rect);
    f.render_widget(
        Paragraph::new([head, body, foot].concat()).block(block),
        rect,
    );
    f.set_cursor_position((inner.x + x, inner.y + top + y));
    (rect, Rect::new(inner.x, inner.y + top, field_width, rows))
}

fn sidebar_collapsed(index: usize, selected: usize) -> bool {
    matches!(DISPLAY_BOX_IDS[index], "someday" | "reference") && index != selected
}

/// The Agents pane on top, then one slot per box. Waiting For and the Agents
/// pane each take half the height of an open box, whether or not the pane has
/// the focus (it scrolls to the picked agent); a collapsed box keeps only its
/// border.
fn sidebar_slots(sidebar: Rect, selected: usize) -> (Rect, [Rect; BOXES.len()]) {
    let collapsed = (0..BOXES.len())
        .filter(|&i| sidebar_collapsed(i, selected))
        .count() as u16;
    let header_height = 2.min(sidebar.height / (BOXES.len() as u16 + 1));
    let room = sidebar.height - collapsed * header_height;
    // Weights in half boxes: the pane first, then the boxes in order.
    let weight = |slot: usize| match slot {
        0 => 1,
        _ if sidebar_collapsed(slot - 1, selected) => 0,
        _ if slot - 1 == WAITING => 1,
        _ => 2,
    };
    let total: u16 = (0..=BOXES.len()).map(weight).sum();
    let mut heights: [u16; BOXES.len() + 1] =
        std::array::from_fn(|slot| room * weight(slot) / total);
    // The rows left over go to the half-height slots first, then the rest.
    // Each weighted slot loses less than one row to rounding.
    let left = room - heights.iter().sum::<u16>();
    let mut order: Vec<usize> = (0..=BOXES.len()).filter(|&s| weight(s) > 0).collect();
    order.sort_by_key(|&s| weight(s));
    for slot in order.into_iter().take(usize::from(left)) {
        heights[slot] += 1;
    }
    for (i, height) in heights.iter_mut().skip(1).enumerate() {
        if sidebar_collapsed(i, selected) {
            *height = header_height;
        }
    }
    let mut y = sidebar.y;
    let mut next = |height: u16| {
        let rect = Rect::new(sidebar.x, y, sidebar.width, height);
        y += height;
        rect
    };
    let pane = next(heights[0]);
    (pane, std::array::from_fn(|i| next(heights[i + 1])))
}

fn popup_rect(area: Rect, height: u16) -> Rect {
    popup_rect_sized(area, POPUP_WIDTH, height)
}

/// A popup of up to `width` by `height` centred in `area`, shrunk to fit it.
fn popup_rect_sized(area: Rect, width: u16, height: u16) -> Rect {
    let width = area.width.min(width);
    let height = area.height.min(height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Clears `rect` for a popup, and blanks a wide character behind it that
/// starts just left of the popup. ratatui assumes a wide cell is followed by
/// a blank one and skips that next cell when it draws, so such a character
/// (a Japanese title in the list behind) would hide the popup's left border.
fn clear_popup(f: &mut Frame, rect: Rect) {
    f.render_widget(Clear, rect);
    let buf = f.buffer_mut();
    let rect = rect.intersection(buf.area);
    for y in rect.top()..rect.bottom() {
        for dx in 1..=rect.x.saturating_sub(buf.area.x).min(3) {
            let cell = &mut buf[(rect.x - dx, y)];
            if unicode_width::UnicodeWidthStr::width(cell.symbol()) > usize::from(dx) {
                cell.set_symbol(" ");
            }
        }
    }
}

/// Draws a popup and returns where it is.
fn popup(f: &mut Frame, area: Rect, title: &str, body: String, height: u16) -> Rect {
    let rect = popup_rect(area, height);
    clear_popup(f, rect);
    f.render_widget(
        Paragraph::new(body)
            .block(Block::bordered().title(title))
            .wrap(Wrap { trim: false }),
        rect,
    );
    rect
}

fn confirm_update(version: &semver::Version) -> io::Result<bool> {
    let mut terminal = ratatui::try_init()?;
    let result = (|| loop {
        terminal.draw(|frame| {
            popup(
                frame,
                frame.area(),
                "lazygtd の更新",
                format!(
                    "新しいバージョン {version} が利用できます。\n\n[y] 更新して起動   [n / Esc] このまま起動"
                ),
                frame.area().height.min(6),
            );
        })?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('y' | 'Y') => return Ok(true),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => return Ok(false),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "終了しました"));
            }
            _ => {}
        }
    })();
    let restored = ratatui::try_restore();
    let confirmed = result?;
    restored?;
    Ok(confirmed)
}

/// A question's screen.
fn question_text(
    q: &questions::Question,
    about: &str,
    hook: Option<&str>,
    width: u16,
    inline: bool,
) -> QuestionText {
    // Read once, so the drawn and the tagged lines are the same text.
    let now = questions::now();
    let draft = q
        .draft_path
        .as_deref()
        .map(|path| questions::read_draft(path).ok());
    let mut links = render::Links::tagging();
    let lines = |links: &mut render::Links| {
        question_lines(q, about, hook, width, inline, now, draft.as_ref(), links)
    };
    let (tagged, _) = lines(&mut links);
    let (lines, shown) = lines(&mut render::Links::default());
    QuestionText {
        lines,
        tagged,
        links,
        shown,
    }
}

/// The lines of a question's screen, and the draft shown with its sha256.
/// `draft` is the draft's text and sha256, if it could be read.
///
/// Links in it are drawn as `links` says, except in the command and the
/// action, and in a permission, whose text is a command.
///
/// What lazygtd itself vouches for (where it goes, the command, the draft,
/// the action) comes first, verbatim: no Markdown, hidden characters shown
/// as code points, so what is read is what is approved. The asker's own
/// explanation follows under its own heading.
#[allow(clippy::too_many_arguments)]
fn question_lines(
    q: &questions::Question,
    about: &str,
    hook: Option<&str>,
    width: u16,
    inline: bool,
    now: i64,
    draft: Option<&Option<(String, String)>>,
    links: &mut render::Links,
) -> (Vec<ratatui::text::Line<'static>>, Option<(i64, String)>) {
    use ratatui::text::Line;
    let label = Style::new()
        .fg(Color::Rgb(224, 175, 104))
        .add_modifier(Modifier::BOLD);
    let plain = Style::new();
    let mut lines = Vec::new();
    let deadline = q
        .deadline
        .map(|d| format!("　残り{}秒", d.saturating_sub(now)))
        .unwrap_or_default();
    lines.push(Line::styled(
        format!("{}{deadline}", render::reveal(&q.title)),
        label,
    ));
    if let Some(run) = q
        .run_id
        .filter(|_| matches!(q.kind, questions::Kind::Desk | questions::Kind::Worker))
    {
        lines.push(Line::raw(format!(
            "実行 #{run} の問い。答えると、そのセッションを再開して送ります（承認ではありません）"
        )));
    }
    lines.push(Line::raw(format!("項目: {about}")));
    let mut shown = None;
    let approval = matches!(q.kind, questions::Kind::Approval | questions::Kind::Send);
    if approval {
        let mut field = |title: &str, text: &str, linked: bool| {
            lines.push(Line::raw(""));
            lines.push(Line::styled(format!("── {title} ──"), label));
            lines.extend(if linked {
                render::verbatim_links(text, plain, links)
            } else {
                render::verbatim(text, plain)
            });
        };
        if let Some(destination) = &q.destination {
            field("送り先", destination, true);
        }
        if let Some(command) = &q.command {
            field("実行するコマンド（全文）", command, false);
        }
        if let Some(path) = &q.draft_path {
            match draft.and_then(Option::as_ref) {
                Some((draft, digest)) if Some(digest) == q.draft_sha256.as_ref() => {
                    field("下書き", &format!("{path}\nsha256: {digest}"), false);
                    field("下書きの全文", draft, true);
                    shown = Some((q.id, digest.clone()));
                }
                Some(_) => field(
                    "下書き",
                    &format!("{path}\n登録のあとに変わりました。承認できません。"),
                    false,
                ),
                None => field(
                    "下書き",
                    &format!("{path}\n読めません。承認できません。"),
                    false,
                ),
            }
        }
        if let Some(action) = &q.action {
            let pretty = serde_json::to_string_pretty(action).unwrap_or_default();
            field(
                "承認すると on_approval に渡すもの（action）",
                &pretty,
                false,
            );
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled("── 問いを出した側の説明 ──", label));
    } else {
        lines.push(Line::raw(""));
    }
    lines.extend(if q.kind == questions::Kind::Permission {
        render::verbatim(&q.body, plain)
    } else {
        render::markdown_links(&q.body, width, links)
    });
    lines.push(Line::raw(""));
    for o in &q.choices {
        lines.push(Line::raw(format!(
            "{}: {}{}",
            o.id,
            o.label,
            if o.recommended { "（推奨）" } else { "" }
        )));
    }
    if approval {
        lines.push(Line::raw(""));
        lines.push(Line::raw(hook.map_or_else(
            || "on_approval 無し（記録だけ）".to_owned(),
            |p| format!("承認すると on_approval を呼ぶ: {p}"),
        )));
    }
    lines.push(Line::raw(""));
    if inline {
        lines.push(Line::styled(inline_keys(q), label));
        return (lines, shown);
    }
    let text = match q.kind {
        questions::Kind::Desk | questions::Kind::Worker => "　t: 自由記入",
        questions::Kind::Send => "　t: 直しを頼む",
        _ => "",
    };
    let answer = if needs_full_read(q.kind) {
        "番号: 選んで答える（承認は最後まで読んでから）"
    } else {
        "番号: 選んで答える"
    };
    lines.push(Line::raw(format!(
        "{answer}　j/k: 別の問い{text}　Space/PgDn・PgUp: 読む　Esc: 戻る"
    )));
    (lines, shown)
}

/// How a question focused in Next Actions is answered: what y, n and o do.
fn inline_keys(q: &questions::Question) -> String {
    let (yes, no) = Desk::inline_choices(q);
    let mut keys = Vec::new();
    match yes {
        Some(c) if needs_full_read(q.kind) => {
            keys.push(format!("y: {}（最後まで読んでから）", c.label))
        }
        Some(c) => keys.push(format!("y: {}", c.label)),
        None => {}
    }
    if let Some(c) = no {
        keys.push(format!("n を 2 回: {}", c.label));
    }
    keys.push(
        match q.kind {
            questions::Kind::Desk | questions::Kind::Worker => "o: 文で答える",
            questions::Kind::Send => "o: 直しを頼む",
            questions::Kind::Permission => "o: 理由を書いて拒否",
            questions::Kind::Approval => "",
        }
        .to_owned(),
    );
    keys.push(if yes.is_some() && no.is_some() {
        "Enter: 選択肢の画面".to_owned()
    } else {
        "Enter: 番号で選ぶ".to_owned()
    });
    keys.retain(|k| !k.is_empty());
    format!("{}　j/k: ほかの行", keys.join("　"))
}

/// Details' bottom border for a focused question: what is left to read and
/// whether y answers yet, or that a second n declines. `warn` when y came too
/// early or n waits for its second press.
fn inline_footer(
    q: &questions::Question,
    remaining: u16,
    read: bool,
    nudged: bool,
    pending_no: bool,
) -> (String, bool) {
    if pending_no {
        let label = Desk::inline_choices(q).1.map_or("", |c| c.label.as_str());
        return (
            format!(" もう一度 n で「{label}」　ほかのキーでやめる "),
            true,
        );
    }
    match (needs_full_read(q.kind), read, remaining) {
        (true, true, _) => (" 読み終えました　y で答えられます ".into(), false),
        (true, false, n) => (format!(" ↓ 残り {n} 行を Space で読むと y "), nudged),
        (false, _, 0) => (String::new(), false),
        (false, _, n) => (format!(" ↓ 残り {n} 行　Space/PgDn: 読む "), false),
    }
}

/// Lines a question popup scrolls by (Space, PageDown, Ctrl+D and back)
/// before it has been drawn; drawing sets the page to the popup's height.
const QUESTION_PAGE: u16 = 14;

/// Approving (1) waits until the whole question has been on screen.
fn needs_full_read(kind: questions::Kind) -> bool {
    matches!(
        kind,
        questions::Kind::Approval | questions::Kind::Permission | questions::Kind::Send
    )
}

/// The question popup's bottom border: what is left to read, and whether 1
/// approves yet. `warn` when 1 was pressed too early, so the refusal shows
/// where the person is looking, not only in the status line.
fn question_footer(kind: questions::Kind, remaining: u16, nudged: bool) -> (String, bool) {
    match (needs_full_read(kind), remaining) {
        (true, 0) => (" 読み終えました　1: 承認できます ".into(), false),
        (true, n) => (
            format!(" ↓ 残り {n} 行　Space/PgDn で最後まで読むと 1 で承認 "),
            nudged,
        ),
        (false, 0) => (String::new(), false),
        (false, n) => (format!(" ↓ 残り {n} 行　Space/PgDn: 読む "), false),
    }
}

/// What the TUI was opened with besides the store.
pub(crate) struct TuiExtras {
    pub config: Option<agent::Config>,
    pub on_approval: Option<PathBuf>,
    pub watcher: Option<pr_watch::Watcher>,
    pub review: Option<review_agent::Settings>,
    pub agents: Option<agent_pane::Watch>,
}

/// Asks the terminal for clicks, drags and the wheel (mode 1002, SGR
/// coordinates 1006). Motion is reported only while a button is held, so a
/// drag in Details can select its text; Shift+drag still selects text in
/// the terminal in most terminals.
#[cfg(not(windows))]
struct MouseReporting(bool);

#[cfg(not(windows))]
impl crossterm::Command for MouseReporting {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str(if self.0 {
            "\x1b[?1002h\x1b[?1006h"
        } else {
            "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
        })
    }
}

#[cfg(not(windows))]
fn set_mouse(on: bool) -> io::Result<()> {
    execute!(io::stdout(), MouseReporting(on))
}

/// The Windows console takes mouse input through its API, not escapes.
#[cfg(windows)]
fn set_mouse(on: bool) -> io::Result<()> {
    if on {
        execute!(io::stdout(), crossterm::event::EnableMouseCapture)
    } else {
        execute!(io::stdout(), crossterm::event::DisableMouseCapture)
    }
}

/// Hands the terminal to `run` (an editor or a viewer) and takes it back.
fn aside<T>(
    terminal: &mut ratatui::DefaultTerminal,
    bracketed: bool,
    mouse: bool,
    run: impl FnOnce() -> T,
) -> io::Result<T> {
    if bracketed {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
    }
    if mouse {
        let _ = set_mouse(false);
    }
    ratatui::try_restore()?;
    let result = run();
    *terminal = ratatui::try_init()?;
    if bracketed {
        let _ = execute!(io::stdout(), EnableBracketedPaste);
    }
    if mouse {
        let _ = set_mouse(true);
    }
    Ok(result)
}

/// Runs the lazygtd at `path` in place of this process, with the same
/// arguments and `resume` for where the user was. Returns only when that
/// failed, with the terminal taken back.
#[cfg(unix)]
fn replace_tui(
    terminal: &mut ratatui::DefaultTerminal,
    bracketed: bool,
    mouse: bool,
    path: &std::path::Path,
    resume: &reexec::Resume,
) -> io::Error {
    use std::os::unix::process::CommandExt;
    let json = match serde_json::to_string(resume) {
        Ok(json) => json,
        Err(e) => return io::Error::other(e),
    };
    let run = || {
        std::process::Command::new(path)
            .args(reexec::args())
            .env(reexec::RESUME_ENV, json)
            .exec()
    };
    match aside(terminal, bracketed, mouse, run) {
        Ok(error) | Err(error) => error,
    }
}

/// Windows has no exec: the user reopens lazygtd to switch.
#[cfg(not(unix))]
fn replace_tui(
    _terminal: &mut ratatui::DefaultTerminal,
    _bracketed: bool,
    _mouse: bool,
    _path: &std::path::Path,
    _resume: &reexec::Resume,
) -> io::Error {
    io::Error::from(io::ErrorKind::Unsupported)
}

/// Waits for input while the floating terminal is open, up to the next
/// redraw. False when its screen changed first, or nothing happened.
fn wait_beside_terminal(desk: &mut Desk) -> io::Result<bool> {
    let start = Instant::now();
    while start.elapsed() < REDRAW {
        // Short at first, for the echo of a key or more of the same output.
        let quick = start.elapsed() < Duration::from_millis(60);
        if event::poll(Duration::from_millis(if quick { 4 } else { 20 }))? {
            return Ok(true);
        }
        if desk.pump_terminal(Instant::now()) {
            break;
        }
    }
    Ok(false)
}

fn tui(
    store: Box<dyn Store>,
    demo: bool,
    path: Option<PathBuf>,
    extras: TuiExtras,
) -> io::Result<()> {
    let mut desk = Desk::new(store, demo).map_err(io::Error::other)?;
    desk.profile_path = path;
    desk.agent_config = extras.config;
    desk.on_approval = extras.on_approval;
    desk.pr_watcher = extras.watcher;
    desk.review_settings = extras.review;
    desk.agent_watch = extras.agents;
    if let Some(resume) = reexec::resume() {
        desk.apply_resume(resume);
    }
    // A newer lazygtd put in place of this one replaces it once idle.
    let mut watcher = env::current_exe()
        .ok()
        .map(|path| reexec::Watcher::new(path, update::version_label()));
    let mut terminal = ratatui::try_init()?;
    let bracketed = execute!(io::stdout(), EnableBracketedPaste).is_ok();
    // Leave the shell without mouse reporting even after a panic.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = set_mouse(false);
        hook(info);
    }));
    let mut mouse = false;
    let mut ticked = Instant::now();
    let result = (|| {
        loop {
            if desk.mouse != mouse {
                mouse = desk.mouse;
                if set_mouse(mouse).is_err() {
                    desk.status = "この端末ではマウスを使えません".into();
                }
            }
            // The floating terminal redraws as it prints; the desk behind it
            // keeps its own pace.
            if desk.terminal.is_none() || ticked.elapsed() >= REDRAW {
                ticked = Instant::now();
                desk.tick(ticked);
            }
            desk.pump_terminal(Instant::now());
            terminal.draw(|f| desk.draw(f))?;
            if terminal
                .size()
                .is_ok_and(|s| s.width >= MIN_WIDTH && s.height >= MIN_HEIGHT)
            {
                desk.observe_read(Instant::now());
            }
            if desk.terminal.is_some() {
                if !wait_beside_terminal(&mut desk)? {
                    continue;
                }
            } else if !event::poll(REDRAW)? {
                if !demo
                    && matches!(desk.mode, Mode::Desk)
                    && let Err(e) = desk.reload()
                {
                    desk.status = format!("Refresh failed: {e}");
                }
                let now = Instant::now();
                if let Some(watcher) = watcher.as_mut()
                    && let Some(version) =
                        watcher.poll(now, reexec::probe_version).map(str::to_owned)
                    && desk.quiet(now)
                {
                    let resume = desk.resume_state(&version);
                    // Returns only when the new lazygtd could not be run.
                    let error =
                        replace_tui(&mut terminal, bracketed, mouse, watcher.path(), &resume);
                    watcher.failed();
                    desk.status = if cfg!(unix) {
                        format!("lazygtd {version} に入れ替えられませんでした: {error}")
                    } else {
                        format!("新しい版 {version} が入りました。開き直すと切り替わります")
                    };
                }
                continue;
            }
            let input = event::read()?;
            desk.last_input = Some(Instant::now());
            if let Event::Paste(text) = input {
                desk.paste(&text);
                continue;
            }
            if let Event::Mouse(event) = input {
                if terminal
                    .size()
                    .is_ok_and(|s| s.width >= MIN_WIDTH && s.height >= MIN_HEIGHT)
                {
                    desk.mouse(event);
                }
                if let Some(command) = desk.run_request.take() {
                    let status = aside(&mut terminal, bracketed, mouse, || command.run())?;
                    if let Err(e) = status {
                        desk.status = format!("開けません: {e}");
                    }
                }
                continue;
            }
            if let Event::Key(key) = input {
                let large_enough = terminal
                    .size()
                    .is_ok_and(|s| s.width >= MIN_WIDTH && s.height >= MIN_HEIGHT);
                if !large_enough {
                    desk.can_confirm = false;
                    desk.note_visible = false;
                }
                // Do not accidentally send or edit a hidden draft on a tiny terminal.
                let quit =
                    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
                if (!large_enough && quit && desk.outgoing.is_none() && desk.terminal.is_none())
                    || (large_enough && desk.key(key))
                {
                    return Ok(());
                }
                if let Some(item) = desk.edit_request.take() {
                    let new = aside(&mut terminal, bracketed, mouse, || {
                        local_files::edit_body(&item.body)
                    })?;
                    match new {
                        Ok(body) => {
                            let result =
                                desk.store.edit_body(item.id, item.revision, &body, "user");
                            if matches!(result, Err(StoreError::Stale { .. }))
                                && let Ok(latest) = desk.store.show(item.id)
                            {
                                desk.mode = Mode::EditBody(latest, body.into());
                                desk.status =
                                    "同時更新があり、外部エディタの編集内容を下書きに保持しました"
                                        .into();
                                continue;
                            }
                            desk.result(result);
                        }
                        Err(e) => desk.status = format!("エディタ: {e}"),
                    }
                }
            }
        }
    })();
    if mouse {
        let _ = set_mouse(false);
    }
    if bracketed {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
    }
    let restored = ratatui::try_restore();
    result.and(restored)
}

fn main() -> ExitCode {
    reexec::take_env();
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let Err(e) = cli::run(&args) {
        eprintln!("lazygtd: {e}");
        return ExitCode::from(cli::status(e.as_ref()));
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use planning::PlanField;
    use ratatui::{Terminal, backend::TestBackend};

    pub(super) fn press(desk: &mut Desk, c: char) -> bool {
        desk.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn view(desk: &mut Desk, width: u16, height: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|frame| desk.draw(frame)).unwrap();
        let b = term.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| b[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn reply_field_shows_the_cursor_moves_it_and_breaks_lines_at_once() {
        let mut desk = Desk::demo();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        press(&mut desk, '2');
        desk.key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(desk.mode, Mode::Compose(..)));
        for ch in "あいう".chars() {
            press(&mut desk, ch);
        }
        desk.key(ctrl('b'));
        desk.key(ctrl('b'));
        press(&mut desk, 'X');
        desk.key(ctrl('f'));
        desk.key(key(KeyCode::Left, KeyModifiers::NONE));
        desk.key(key(KeyCode::Right, KeyModifiers::NONE));
        press(&mut desk, 'Y');
        desk.key(ctrl('a'));
        press(&mut desk, '<');
        desk.key(ctrl('e'));
        desk.key(ctrl('j'));
        let Mode::Compose(_, draft) = &desk.mode else {
            panic!("left the reply field");
        };
        assert_eq!(draft.as_str(), "<あXいYう\n");

        // The new line is on screen right away, with the cursor on it.
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|frame| desk.draw(frame)).unwrap();
        let screen: Vec<String> = {
            let b = term.backend().buffer();
            (0..30)
                .map(|y| (0..100).map(|x| b[(x, y)].symbol()).collect())
                .collect()
        };
        let row = screen
            .iter()
            .position(|line| line.contains("<あ Xい Yう"))
            .unwrap_or_else(|| panic!("{}", screen.join("\n")));
        let column = screen[row].find('<').unwrap();
        let cursor = term.get_cursor_position().unwrap();
        assert_eq!(usize::from(cursor.y), row + 1);
        assert_eq!(usize::from(cursor.x), screen[row][..column].chars().count());

        press(&mut desk, 'Z');
        let Mode::Compose(_, draft) = &desk.mode else {
            panic!("left the reply field");
        };
        assert_eq!(draft.as_str(), "<あXいYう\nZ");
        // Ctrl keys that edit the draft do not leak to the desk.
        desk.key(ctrl('d'));
        desk.key(ctrl('u'));
        assert!(matches!(desk.mode, Mode::Compose(..)));
    }

    #[test]
    fn other_input_fields_take_the_same_editing_keys() {
        let mut desk = Desk::demo();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        press(&mut desk, 'c');
        for ch in "ac".chars() {
            press(&mut desk, ch);
        }
        desk.key(ctrl('b'));
        press(&mut desk, 'b');
        desk.key(ctrl('e'));
        desk.key(ctrl('j'));
        press(&mut desk, 'd');
        assert_eq!(desk.mode, Mode::Add("abc\nd".into()));
        let text = view(&mut desk, 100, 30).join("\n");
        assert!(text.contains("abc") && text.contains("│d"));
        desk.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        press(&mut desk, '/');
        for ch in "xz".chars() {
            press(&mut desk, ch);
        }
        desk.key(ctrl('b'));
        press(&mut desk, 'y');
        desk.key(ctrl('j'));
        let Mode::Filter(query) = &desk.mode else {
            panic!("left the filter");
        };
        assert_eq!(query.as_str(), "xyz");
    }

    #[test]
    fn compose_is_per_task_and_simulated_send_builds_a_thread() {
        let mut desk = Desk::demo();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        press(&mut desk, '4');
        desk.selected_row = desk.entries[WAITING]
            .iter()
            .position(|item| item.box_id == "next" && item.assignee == "agent")
            .unwrap();
        let id = desk.picked().unwrap().id;
        desk.key(enter);
        assert!(matches!(desk.mode, Mode::Compose(..)));
        desk.key(enter);
        assert!(desk.store.conversation(id).unwrap().is_empty());
        desk.paste("次の指示です\n- 確認をお願いします");
        desk.key(enter);
        assert!(desk.store.show(id).unwrap().pending_message);
        assert_eq!(desk.store.conversation(id).unwrap().len(), 1);
        // Writing to the agent passes it the turn: the item leaves Next Actions.
        assert!(desk.store.show(id).unwrap().agent_turn);
        assert!(!desk.entries[NEXT].iter().any(|row| row.id == id));
        assert!(!desk.entries[WAITING].iter().any(|row| row.id == id));
        desk.tick(Instant::now() + Duration::from_secs(2));
        let row = desk.entries[NEXT]
            .iter()
            .position(|row| row.id == id)
            .unwrap();
        desk.select(NEXT);
        desk.selected_row = row;
        let item = desk.picked().unwrap();
        assert_eq!(item.id, id);
        assert_eq!(item.box_id, "review");
        assert!(item.unread_reply);
        let list = desk.store.conversation(id).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list[0].body.contains("- 確認"));
        assert_eq!(list[1].role, "agent");
        assert!(desk.store.conversation(id - 1).unwrap().is_empty());
        let now = Instant::now();
        desk.observe_read(now);
        // Open, however long, it stays unread; moving off it reads it.
        desk.observe_read(now + Duration::from_secs(60));
        assert!(desk.store.show(id).unwrap().unread_reply);
        desk.select(INBOX);
        desk.observe_read(now + Duration::from_secs(61));
        assert!(!desk.store.show(id).unwrap().unread_reply);
        desk.select(NEXT);
        desk.selected_row = desk.entries[NEXT]
            .iter()
            .position(|row| row.id == id)
            .unwrap();
        desk.key(enter);
        desk.paste("さらにお願いします");
        desk.key(enter);
        desk.tick(Instant::now() + Duration::from_secs(2));
        assert_eq!(desk.store.conversation(id).unwrap().len(), 4);
        assert!(!desk.store.show(id).unwrap().done);
    }

    #[test]
    fn multiline_add_and_filter_cannot_submit_on_newline() {
        let mut desk = Desk::demo();
        let enter = |modifiers| KeyEvent::new(KeyCode::Enter, modifiers);
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        let previous = desk.store.list().unwrap().len();
        press(&mut desk, 'c');
        for ch in "テスト".chars() {
            press(&mut desk, ch);
        }
        desk.key(ctrl_j);
        for ch in "本文XYZ".chars() {
            press(&mut desk, ch);
        }
        desk.key(enter(KeyModifiers::SHIFT));
        press(&mut desk, 'q');
        assert_eq!(desk.store.list().unwrap().len(), previous);
        desk.key(enter(KeyModifiers::NONE));
        assert_eq!(desk.picked().unwrap().body, "本文XYZ\nq");
        press(&mut desk, '/');
        for ch in "xyz".chars() {
            press(&mut desk, ch);
        }
        desk.key(ctrl_j);
        desk.key(enter(KeyModifiers::SHIFT));
        assert!(matches!(desk.mode, Mode::Filter(_)));
        desk.key(enter(KeyModifiers::NONE));
        assert_eq!(desk.entries[INBOX].len(), 1);
        press(&mut desk, 'l');
        assert_eq!(desk.entries[INBOX].len(), 3);
    }

    #[test]
    fn demo_agent_returns_to_human_review_without_finishing() {
        let mut desk = Desk::demo();
        press(&mut desk, '4');
        desk.selected_row = desk.entries[WAITING]
            .iter()
            .position(|item| item.box_id == "next" && item.assignee == "agent")
            .unwrap();
        let id = desk.picked().unwrap().id;
        assert_eq!(desk.picked().unwrap().assignee, "agent");
        press(&mut desk, 's');
        let reviewed = desk.picked().unwrap();
        assert_eq!(reviewed.id, id);
        assert_eq!(reviewed.box_id, "review");
        assert_eq!(reviewed.assignee, "me");
        assert!(!reviewed.done);
        assert!(
            view(&mut desk, 100, 34)
                .join("\n")
                .contains("demo · review")
        );
    }

    #[test]
    fn expanded_reference_does_not_resize_when_finishing_items() {
        let mut desk = Desk::demo();
        let titles = |frame: &[String]| {
            BOXES.map(|title| {
                frame
                    .iter()
                    .position(|line| {
                        line.chars()
                            .take(38)
                            .filter(|c| !c.is_whitespace())
                            .collect::<String>()
                            .contains(title)
                    })
                    .unwrap()
            })
        };
        let before = view(&mut desk, 100, 31);
        let expected = titles(&before);
        // The Agents pane sits on top; Waiting For is half an open box.
        assert!(before[0].replace(' ', "").contains("エージェント"));
        assert_eq!(expected, [4, 10, 16, 22, 25, 27]);
        press(&mut desk, '1');
        assert_eq!(titles(&view(&mut desk, 100, 31)), expected);
        desk.selected_row = desk.entries[INBOX]
            .iter()
            .position(|item| item.title == "明日の会議を準備する")
            .unwrap();
        assert!(view(&mut desk, 100, 31).iter().any(|line| {
            line.replace(char::is_whitespace, "")
                .contains("明日の会議を準備する")
        }));
        press(&mut desk, '6');
        let after = view(&mut desk, 100, 31);
        let expanded = titles(&after);
        assert_eq!(expanded, [3, 9, 14, 19, 22, 24]);
        assert!(after.iter().any(|line| {
            line.replace(char::is_whitespace, "")
                .contains("キーバインドの早見表")
        }));
        press(&mut desk, 'x');
        press(&mut desk, 'x');
        let empty = view(&mut desk, 100, 31);
        assert_eq!(titles(&empty), expanded);
        assert!(empty.iter().any(|line| line.contains("(empty box)")));
    }

    #[test]
    fn low_priority_boxes_collapse_and_counters_track_focus_filter_and_empty_lists() {
        let mut desk = Desk::demo();
        let someday = 4;
        let reference = 5;

        let read = |desk: &mut Desk, i: usize| {
            let frame = view(desk, 100, 40);
            let rect = sidebar_slots(Rect::new(0, 0, 42, 38), desk.selected_box).1[i];
            let line = |y| frame[y as usize].chars().take(42).collect::<String>();
            // The counter must be flush right on the bottom border.
            assert!(line(rect.bottom() - 1).ends_with(" ┘"));
            let bottom = line(rect.bottom() - 1);
            (
                rect.height,
                bottom,
                (rect.y + 1..rect.bottom() - 1)
                    .map(line)
                    .collect::<Vec<_>>(),
            )
        };
        for i in [someday, reference] {
            let (height, bottom, rows) = read(&mut desk, i);
            assert_eq!(height, 2);
            assert!(rows.is_empty());
            assert!(bottom.ends_with(&format!(" 0 of {} ┘", desk.entries[i].len())));
        }
        press(&mut desk, '6');
        let (h, footer, rows) = read(&mut desk, reference);
        assert!(h > 2);
        assert!(footer.ends_with(" 1 of 2 ┘"));
        assert!(
            rows.join("\n")
                .replace(char::is_whitespace, "")
                .contains("キーバインドの早見表")
        );
        press(&mut desk, 'j');
        assert!(read(&mut desk, reference).1.ends_with(" 2 of 2 ┘"));
        desk.query = "does-not-match-the-demo".into();
        desk.reload().unwrap();
        assert!(read(&mut desk, reference).1.ends_with(" 0 of 0 ┘"));
        press(&mut desk, '5');
        assert!(read(&mut desk, someday).0 > 2);
        assert_eq!(read(&mut desk, reference).0, 2);
    }

    #[test]
    fn next_actions_keep_legacy_rows_and_overlays_a_claude_approval_only_once() {
        let mut desk = Desk::demo();
        let legacy = desk.entries[NEXT]
            .iter()
            .filter(|it| matches!(it.box_id.as_str(), "review" | "desk"))
            .count();
        assert!(legacy > 0);
        // An agent's next action waits under Waiting For, not Next Actions.
        assert!(!desk.entries[NEXT].iter().any(|it| it.assignee == "agent"));
        let task = desk.entries[WAITING]
            .iter()
            .find(|it| it.box_id == "next" && it.assignee == "agent")
            .unwrap()
            .clone();
        let (notice, rx) = review_agent::Notice::test_claude(task.id);
        desk.live_review = Some(notice);
        desk.reload().unwrap();
        assert_eq!(desk.entries[NEXT][0].id, task.id);
        assert!(!desk.entries[INBOX].iter().any(|it| it.id == task.id));
        assert_eq!(
            desk.entries[NEXT]
                .iter()
                .filter(|it| it.id == task.id)
                .count(),
            1
        );
        assert_eq!(desk.store.show(task.id).unwrap().assignee, "agent");
        assert!(view(&mut desk, 100, 36).join("\n").contains("Claude"));
        desk.select(NEXT);
        desk.selected_row = 0;
        desk.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(desk.mode, Mode::LiveReview);
        press(&mut desk, 'n');
        assert_eq!(
            rx.try_recv().unwrap(),
            approval_server::ReviewDecision::Deny
        );
        assert!(desk.live_review.is_none());
        assert!(!desk.entries[NEXT].iter().any(|it| it.id == task.id));
        assert_eq!(
            desk.entries[WAITING]
                .iter()
                .find(|it| it.id == task.id)
                .unwrap()
                .assignee,
            "agent"
        );
    }

    #[test]
    fn q_is_text_in_editor_but_closes_help_or_exits_on_desk() {
        let mut desk = Desk::demo();
        assert!(!press(&mut desk, '?'));
        assert_eq!(desk.mode, Mode::Help);
        assert!(!press(&mut desk, 'q'));
        assert!(!press(&mut desk, 'c'));
        for c in "quote".chars() {
            assert!(!press(&mut desk, c));
        }
        assert!(
            view(&mut desk, 45, 18)
                .iter()
                .any(|line| line.contains("Resize"))
        );
        assert_eq!(desk.mode, Mode::Add("quote".into()));
        assert!(
            view(&mut desk, 100, 31)
                .iter()
                .any(|line| line.contains("quote"))
        );
        assert!(!desk.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        assert_eq!(desk.selected_box, INBOX);
        assert!(desk.entries[INBOX].iter().any(|item| item.title == "quote"));
        assert!(press(&mut desk, 'q'));
        assert!(
            !Desk::demo().entries[INBOX]
                .iter()
                .any(|item| item.title == "quote")
        );
    }

    #[cfg(unix)]
    #[test]
    fn send_confirmation_announces_a_trusted_launch_and_its_rules_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "lazygtd-trusted-confirm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let workspace = root.join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let exe = root.join("claude");
        std::fs::write(&exe, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let rules = root.join("r.md");
        std::fs::write(&rules, "- synthetic\n").unwrap();
        std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o600)).unwrap();
        let config_path = root.join("agent.json");
        let screen = |config: serde_json::Value| {
            std::fs::write(&config_path, config.to_string()).unwrap();
            let mut desk = Desk::demo();
            desk.demo = false;
            desk.agent_config = Some(agent::Config::load(&config_path).unwrap());
            let item = desk.store.list().unwrap().remove(0);
            desk.mode = Mode::SendConfirm(item, "synthetic prompt".into());
            view(&mut desk, 100, 44).concat().replace(' ', "")
        };
        let base = serde_json::json!({"provider":"claude","executable":exe,"workspace":workspace});
        let readonly = screen(base.clone());
        assert!(readonly.contains("ファイル読み取り"), "{readonly}");
        assert!(!readonly.contains("信頼する起動"));
        let mut trusted = base;
        trusted["mode"] = "trusted".into();
        trusted["rules_file"] = serde_json::json!(rules);
        let shown = screen(trusted);
        let _ = std::fs::remove_dir_all(&root);
        for expected in [
            "(trusted)",
            "信頼する起動",
            "読む設定",
            "--permission-modedefault",
            "決まりのファイル",
            "y:この内容で送信",
        ] {
            assert!(shown.contains(expected), "{expected}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn tui_approvals_call_on_approval_with_a_one_time_token_and_check_the_draft() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "lazygtd-approval-hook-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let workspace = root.join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let exe = root.join("claude");
        std::fs::write(&exe, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The fake hook keeps its input, the token file's text and mode, and
        // exits with the code in the `code` file.
        let hook = root.join("on-approval");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\ncat > '{dir}/input.json'\ncat \"$LAZYGTD_APPROVAL_TOKEN_FILE\" > '{dir}/token'\nstat -f %Lp \"$LAZYGTD_APPROVAL_TOKEN_FILE\" > '{dir}/mode' 2>/dev/null || stat -c %a \"$LAZYGTD_APPROVAL_TOKEN_FILE\" > '{dir}/mode'\nprintf '%s' \"$LAZYGTD_APPROVAL_TOKEN_FILE\" > '{dir}/token-path'\ncode=$(cat '{dir}/code')\n[ \"$code\" = 0 ] || printf '\\nworker \\342\\200\\256synthetic is unknown\\nsecond line\\n' >&2\nexit $code\n",
                dir = root.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.join("code"), "0").unwrap();
        let config_path = root.join("agent.json");
        std::fs::write(
            &config_path,
            serde_json::json!({"provider":"claude","executable":exe,"workspace":workspace,
                "on_approval":hook})
            .to_string(),
        )
        .unwrap();
        let draft = root.join("draft.md");
        std::fs::write(&draft, "Synthetic comment body\n").unwrap();
        let digest = questions::draft_digest(draft.to_str().unwrap()).unwrap();

        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic item", "", "user").unwrap();
        let import = |store: &mut Sqlite, kind: questions::Kind, extra: serde_json::Value| {
            let mut q = serde_json::json!({"item_id": item.id, "kind": kind,
                "title": "Synthetic approval", "body": "Synthetic body"});
            for (k, v) in extra.as_object().unwrap() {
                q[k] = v.clone();
            }
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        };
        let approval = import(
            &mut store,
            questions::Kind::Approval,
            serde_json::json!({"command": "synthetic-tool --apply fixture",
                "action": {"type": "bash", "worker": "synthetic-worker"}}),
        );
        let failing = import(&mut store, questions::Kind::Approval, serde_json::json!({}));
        let send = import(
            &mut store,
            questions::Kind::Send,
            serde_json::json!({"destination": "example.invalid/pr/1", "draft_path": draft,
                "draft_sha256": digest}),
        );
        let cli_only = import(&mut store, questions::Kind::Approval, serde_json::json!({}));
        // Answering from the store (the CLI path) never calls the hook.
        store
            .answer(cli_only, questions::Answer::Choice(1), questions::now())
            .unwrap();
        assert!(!root.join("input.json").exists());

        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_config = Some(agent::Config::load(&config_path).unwrap());
        desk.questions = desk.store.questions(questions::now()).unwrap();
        desk.answer(approval, questions::Answer::Choice(1));
        let input: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("input.json")).unwrap())
                .unwrap();
        assert_eq!(input["question"], approval);
        assert_eq!(input["kind"], "approval");
        assert_eq!(input["command"], "synthetic-tool --apply fixture");
        assert_eq!(input["choice"]["id"], 1);
        assert_eq!(input["action"]["worker"], "synthetic-worker");
        let token = std::fs::read_to_string(root.join("token")).unwrap();
        assert_eq!(input["token"], token.as_str());
        assert_eq!(token.len(), 64);
        assert_eq!(
            std::fs::read_to_string(root.join("mode")).unwrap().trim(),
            "600"
        );
        assert!(
            !std::path::Path::new(&std::fs::read_to_string(root.join("token-path")).unwrap())
                .exists()
        );
        assert!(desk.status.contains("終了コード 0"), "{}", desk.status);

        std::fs::write(root.join("code"), "3").unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        desk.answer(failing, questions::Answer::Choice(1));
        assert!(
            desk.status.contains("承認は書けていません"),
            "{}",
            desk.status
        );
        // The hook's first line of standard error is the reason, shown safely.
        assert!(
            desk.status.contains("worker ⟨U+202E⟩synthetic is unknown"),
            "{}",
            desk.status
        );
        assert!(!desk.status.contains("second line"));
        // A refused approval is not kept: the question stays open to approve again.
        let open = |desk: &Desk, id| {
            desk.store
                .questions(questions::now())
                .unwrap()
                .iter()
                .any(|q| q.id == id)
        };
        assert!(open(&desk, failing));
        let results = desk.store.hook_results(item.id).unwrap();
        assert_eq!(
            results
                .iter()
                .map(|r| (r.question, r.status))
                .collect::<Vec<_>>(),
            [(approval, Some(0)), (failing, Some(3))]
        );
        std::fs::write(root.join("code"), "0").unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        desk.answer(failing, questions::Answer::Choice(1));
        assert!(!open(&desk, failing));
        assert!(desk.status.contains("終了コード 0"), "{}", desk.status);

        // A send approval needs the draft that was shown, unchanged.
        std::fs::write(root.join("code"), "0").unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        desk.mode = Mode::Question(send);
        let screen = view(&mut desk, 100, 44).concat();
        assert!(screen.contains("Synthetic comment body"), "{screen}");
        assert!(screen.contains("example.invalid/pr/1"));
        std::fs::write(&draft, "Changed after review\n").unwrap();
        desk.answer(send, questions::Answer::Choice(1));
        assert!(desk.status.contains("変わりました"), "{}", desk.status);
        assert!(
            desk.store
                .questions(questions::now())
                .unwrap()
                .iter()
                .any(|q| q.id == send)
        );
        std::fs::write(&draft, "Synthetic comment body\n").unwrap();
        desk.mode = Mode::Question(send);
        view(&mut desk, 100, 44);
        desk.answer(send, questions::Answer::Choice(1));
        let input: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("input.json")).unwrap())
                .unwrap();
        assert_eq!(input["kind"], "send");
        assert_eq!(input["draft_sha256"], digest.as_str());
        assert_eq!(input["destination"], "example.invalid/pr/1");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn approval_screens_show_their_fields_verbatim_and_need_reading_to_the_end() {
        let mut store = Sqlite::demo().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        let body = format!(
            "```\n**not bold** [link](https://example.invalid)\u{200B}\n```\n{}",
            (1..=60).map(|n| format!("line {n}\n")).collect::<String>()
        );
        std::fs::write(&draft, &body).unwrap();
        let path = draft.to_str().unwrap();
        let digest = questions::draft_digest(path).unwrap();
        let import = |store: &mut Sqlite, q: serde_json::Value| {
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        };
        let send = import(
            &mut store,
            serde_json::json!({"kind": "send", "title": "Post?",
            "body": "送り先: example.invalid/elsewhere", "destination": "example.invalid/pr/1",
            "draft_path": path, "draft_sha256": digest,
            "action": {"type": "mcp", "tool": "mcp__synthetic__post", "worker": null}}),
        );
        let other = import(
            &mut store,
            serde_json::json!({"kind": "approval", "title": "Run?",
            "body": "Synthetic", "command": "synthetic-tool\u{202E}"}),
        );
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        let text = |id: i64| {
            let q = desk.questions.iter().find(|q| q.id == id).unwrap();
            let QuestionText { lines, shown, .. } =
                question_text(q, "#1 synthetic", Some("/hook"), 68, false);
            let text = lines
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            (text, shown)
        };
        let (screen, shown) = text(send);
        assert_eq!(shown, Some((send, digest.clone())));
        // lazygtd's fields come before the asker's text, as written.
        let field = screen.find("── 送り先 ──").unwrap();
        let asker = screen.find("── 問いを出した側の説明 ──").unwrap();
        assert!(field < asker, "{screen}");
        assert!(screen.find("送り先: example.invalid/elsewhere").unwrap() > asker);
        assert!(
            screen.contains("```\n**not bold** [link](https://example.invalid)⟨U+200B⟩\n```"),
            "{screen}"
        );
        assert!(
            screen.contains("\"tool\": \"mcp__synthetic__post\""),
            "{screen}"
        );
        assert!(screen.contains("承認すると on_approval を呼ぶ: /hook"));
        assert!(text(other).0.contains("synthetic-tool⟨U+202E⟩"));

        desk.open_question(send);
        view(&mut desk, 100, 44);
        // Not read to the end yet: 1 does not approve.
        // Wide characters take two cells: compare without the padding.
        let compact = |desk: &mut Desk| view(desk, 100, 44).join("\n").replace(' ', "");
        let screen = compact(&mut desk);
        assert!(screen.contains("最後まで読むと1で承認"), "{screen}");
        desk.key(KeyEvent::from(KeyCode::Char('1')));
        assert!(desk.status.contains("PageDown"), "{}", desk.status);
        assert!(desk.question_nudged);
        // Space and Ctrl+D read on too: laptops have no PageDown key.
        desk.key(KeyEvent::from(KeyCode::Char(' ')));
        assert_eq!(
            desk.question_scroll,
            desk.question_page.min(desk.question_end)
        );
        desk.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(desk.question_scroll, 0);
        for _ in 0..20 {
            desk.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
            view(&mut desk, 100, 44);
        }
        assert!(desk.question_end > 0);
        assert_eq!(desk.question_scroll, desk.question_end);
        let screen = compact(&mut desk);
        assert!(screen.contains("1:承認できます"), "{screen}");
        // Moving to another question starts it from the top again.
        desk.key(KeyEvent::from(KeyCode::Char('j')));
        assert!(matches!(desk.mode, Mode::Question(id) if id == other));
        assert_eq!(desk.question_scroll, 0);
        assert_eq!(desk.question_end, u16::MAX);
    }

    #[cfg(unix)]
    #[test]
    fn new_inbox_items_open_the_confirmation_for_the_dispatcher_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "lazygtd-dispatcher-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let workspace = root.join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let exe = root.join("claude");
        std::fs::write(&exe, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut store = Sqlite::demo().unwrap();
        let dispatcher = store
            .add_with_body("Synthetic dispatcher", "", "user")
            .unwrap();
        let dispatcher = store
            .move_to(dispatcher.id, dispatcher.revision, "reference", "user")
            .unwrap();
        let inbox = store
            .add_with_body("Synthetic new item", "", "user")
            .unwrap();
        let config_path = root.join("agent.json");
        std::fs::write(
            &config_path,
            serde_json::json!({"provider":"claude","executable":exe,"workspace":workspace,
                "mode":"trusted","session_mode":"persist","dispatcher_item":dispatcher.id})
            .to_string(),
        )
        .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_config = Some(agent::Config::load(&config_path).unwrap());
        desk.tick(Instant::now());
        let Mode::SendConfirm(item, prompt) = &desk.mode else {
            panic!("no confirmation: {}", desk.status);
        };
        assert_eq!(item.id, dispatcher.id);
        assert!(prompt.contains(&format!("#{} Synthetic new item", inbox.id)));
        let screen = view(&mut desk, 66, 27).concat().replace(' ', "");
        assert!(screen.contains("外部送信の確認"), "{screen}");
        assert!(screen.contains("claude(trusted)"), "{screen}");
        assert!(desk.store.conversation(inbox.id).unwrap().is_empty());
        // Leaving the screen keeps the message unsent and does not ask again.
        desk.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        desk.last_dispatch = None;
        desk.tick(Instant::now());
        assert!(desk.mode == Mode::Desk);
        assert!(desk.store.show(dispatcher.id).unwrap().pending_message);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn question_rows_name_their_item_and_how_to_answer() {
        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic asked", "", "user").unwrap();
        let ask = |store: &mut Sqlite, item_id: Option<i64>, title: &str| {
            let mut q = serde_json::json!({"kind": "worker", "title": title, "body": "b",
                "choices": [{"id": 1, "label": "A", "recommended": true},
                            {"id": 2, "label": "B", "recommended": false}]});
            if let Some(id) = item_id {
                q["item_id"] = id.into();
            }
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        };
        let first = ask(&mut store, Some(item.id), "Which name");
        ask(&mut store, None, "Loose one");
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        // The question asked on an item shows in that item's row, the loose
        // one in a row of its own.
        assert_eq!(
            desk.question_rows(),
            ["◆ worker の問い: 項目なし「Loose one」".to_owned()]
        );
        // Wide text renders with padding; compare without spaces.
        let screen = view(&mut desk, 140, 40).concat().replace(' ', "");
        assert!(!screen.contains("!問い("), "{screen}");
        assert!(
            !screen.contains(&format!("◆workerの問い:#{}Syntheticasked", item.id)),
            "{screen}"
        );
        assert!(screen.contains("◆workerの問い·Syntheticasked"), "{screen}");
        assert!(screen.contains("◆workerの問い:項目なし"), "{screen}");
        assert!(
            screen.contains("!問い2（2の次の行動の◆でy/n/oで答える）"),
            "{screen}"
        );
        press(&mut desk, '!');
        assert_eq!(desk.mode, Mode::Question(first));
        let popup = view(&mut desk, 140, 40).concat().replace(' ', "");
        assert!(
            popup.contains(&format!("項目:#{}Syntheticasked", item.id)),
            "{popup}"
        );
        assert!(popup.contains("番号:選んで答える"), "{popup}");
    }

    #[test]
    fn stored_times_count_back_from_now() {
        assert_eq!(unix_time("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(unix_time("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(unix_time("2026-12-01T09:30:15.250Z"), Some(1_796_117_415));
        assert_eq!(unix_time("not a time"), None);
        let now = 1_796_117_415;
        assert_eq!(ago("2026-12-01T09:30:03Z", now).as_deref(), Some("12秒"));
        assert_eq!(ago("2026-12-01T09:27:00Z", now).as_deref(), Some("3分"));
        assert_eq!(ago("2026-12-01T07:00:00Z", now).as_deref(), Some("2時間"));
        assert_eq!(ago("2026-11-29T09:30:15Z", now).as_deref(), Some("2日"));
        // A clock behind the database must not show a negative wait.
        assert_eq!(ago("2026-12-01T09:31:00Z", now).as_deref(), Some("0秒"));
    }

    #[test]
    fn one_mark_tells_how_the_agent_handles_the_users_words() {
        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic talk", "", "user").unwrap();
        assert_eq!(handling(&item), None);
        let item = store
            .send_message(item.id, item.revision, "Please look", "user")
            .unwrap();
        assert_eq!(handling(&item), Some(Handling::Queued));
        let messages = store.conversation(item.id).unwrap();
        let now = unix_time(&messages[0].written_at).map(|t| t + 7);
        let text = handling_detail(&item, &messages, now, 0, None).unwrap();
        assert!(text.starts_with("## ◌ 受け取り待ち"), "{text}");
        assert!(text.contains("\n宛先: 窓口（7秒前に送信）\n"), "{text}");
        assert!(text.contains("窓口がまだ受け取っていません"), "{text}");

        store
            .deliver(item.id, messages[0].id, "orchestrator")
            .unwrap();
        let item = store.show(item.id).unwrap();
        assert_eq!(handling(&item), Some(Handling::Working));
        let messages = store.conversation(item.id).unwrap();
        let text = handling_detail(&item, &messages, None, 3, None).unwrap();
        assert!(text.starts_with("## ⠸ 対応中\n受け取り: 窓口\n"), "{text}");
        assert_eq!(Handling::Working.mark(3), "⠸ ");

        let item = store
            .reply(item.id, item.revision, "Done", "agent")
            .unwrap();
        assert_eq!(handling(&item), Some(Handling::Replied));
        assert_eq!(Handling::Replied.mark(0), "● ");
        // Writing again queues the new words even before the reply is read.
        let item = store
            .send_message(item.id, item.revision, "One more", "user")
            .unwrap();
        assert_eq!(handling(&item), Some(Handling::Queued));
    }

    #[test]
    fn the_steps_popup_is_large_fits_a_small_terminal_and_scrolls() {
        let mut store = Sqlite::demo().unwrap();
        let project = store
            .add_with_body("Synthetic project", "", "user")
            .unwrap();
        let mut project = store
            .move_to(project.id, project.revision, "projects", "user")
            .unwrap();
        for n in 1..=40 {
            project = store
                .add_step(
                    project.id,
                    project.revision,
                    &format!("Synthetic step {n}"),
                    "",
                    "user",
                )
                .unwrap();
        }
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(display_box("projects"));
        desk.selected_row = desk.entries[desk.selected_box]
            .iter()
            .position(|i| i.id == project.id)
            .unwrap();
        press(&mut desk, 'p');
        assert!(matches!(desk.mode, Mode::Steps(..)));
        let shown = |screen: &[String], n: usize| {
            screen
                .iter()
                .any(|line| line.contains(&format!("Synthetic step {n} ")))
        };

        // A large terminal: as large as the other large popups, and the
        // steps fill what the keys leave (33 rows: 2 borders, 3 for keys).
        let screen = view_text(&mut desk, 140, 42);
        let popup = desk.hits.popup.unwrap();
        assert_eq!((popup.width, popup.height), LARGE_POPUP);
        assert!(
            shown(&screen, 1) && shown(&screen, 28),
            "{}",
            screen.join("\n")
        );
        assert!(!shown(&screen, 29), "{}", screen.join("\n"));
        assert!(screen.iter().any(|l| l.contains("Esc: 戻る")));

        // The smallest terminal: the popup shrinks inside it, and moving
        // down scrolls the list with the keys still in view.
        let (width, height) = (MIN_WIDTH, MIN_HEIGHT);
        view_text(&mut desk, width, height);
        let popup = desk.hits.popup.unwrap();
        assert!(popup.width <= width && popup.height <= height, "{popup:?}");
        for _ in 0..39 {
            press(&mut desk, 'j');
        }
        let screen = view_text(&mut desk, width, height);
        let last = screen
            .iter()
            .find(|line| line.contains("> [") && line.contains("Synthetic step 40"));
        assert!(last.is_some(), "{}", screen.join("\n"));
        assert!(!shown(&screen, 1), "{}", screen.join("\n"));
        assert!(screen.iter().any(|l| l.contains("Esc: 戻る")));
    }

    #[test]
    fn the_agents_pane_shows_one_line_per_agent_focused_or_not() {
        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic ask", "", "user").unwrap();
        // The orchestrator has words it has not picked up yet: one agent,
        // so two lines would fit in the pane, focused or not.
        store
            .send_message(item.id, item.revision, "Please look", "user")
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_watch = Some(agent_pane::Watch::for_test());
        let one_line = |desk: &mut Desk| {
            let screen = view_text(desk, 140, 42);
            let row = screen
                .iter()
                .find(|line| line.contains("窓口 #"))
                .expect("the orchestrator is in the Agents pane");
            assert!(row.contains(" · 受け取り待ち · "), "{row}");
            assert!(
                !screen
                    .iter()
                    .any(|line| line.starts_with("│  受け取り待ち")),
                "{}",
                screen.join("\n")
            );
        };
        one_line(&mut desk);
        let unfocused = desk.hits.agents;
        press(&mut desk, '0');
        assert!(desk.agents.on);
        one_line(&mut desk);
        // The focus does not make the pane taller.
        assert_eq!(desk.hits.agents, unfocused);
    }

    #[test]
    fn the_agents_pane_keeps_its_height_and_scrolls_to_the_picked_agent() {
        let mut store = Sqlite::demo().unwrap();
        let names: Vec<String> = (1..=8).map(|n| format!("impl-synthetic-{n}")).collect();
        for name in &names {
            let item = store.add_with_body("Synthetic held", "", "user").unwrap();
            let item = store
                .instruct(item.id, item.revision, &format!("worker: {name}"), "user")
                .unwrap();
            store
                .send_message(item.id, item.revision, "Please look", "user")
                .unwrap();
        }
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_watch = Some(agent_pane::Watch::for_test());
        let pane_rows = |desk: &mut Desk| {
            let screen = view_text(desk, 140, 42);
            let pane = desk.hits.agents;
            screen[usize::from(pane.y + 1)..usize::from(pane.y + pane.height - 1)].to_vec()
        };
        let before = pane_rows(&mut desk);
        let unfocused = desk.hits.agents;
        // More agents than fit: the pane is no taller once focused.
        assert!(
            usize::from(unfocused.height) - 2 < names.len(),
            "{unfocused:?}"
        );
        press(&mut desk, '0');
        pane_rows(&mut desk);
        assert_eq!(desk.hits.agents, unfocused);
        assert!(before.iter().all(|row| !row.contains(&names[7])));
        // Picking down to the last agent scrolls it into view.
        let count = desk.agent_rows().len();
        for _ in 1..count {
            press(&mut desk, 'j');
        }
        let at = desk
            .agent_rows()
            .iter()
            .position(|row| Some(&row.who) == desk.agents.who.as_ref());
        assert_eq!(at, Some(count - 1));
        // The last agent is below what the pane shows from the top.
        assert!(count > usize::from(unfocused.height) - 2);
        let Some(agent_pane::Who::Worker(picked)) = desk.agents.who.clone() else {
            panic!("a worker is picked: {:?}", desk.agents.who);
        };
        let rows = pane_rows(&mut desk);
        assert_eq!(desk.hits.agents, unfocused);
        assert!(
            rows.iter().any(|row| row.contains(&format!("{picked} #"))),
            "{picked}: {}",
            rows.join("\n")
        );
    }

    #[test]
    fn the_tui_is_replaced_only_while_the_user_is_idle_on_the_plain_desk() {
        let mut desk = Desk::demo();
        let t0 = Instant::now();
        assert!(desk.quiet(t0), "nothing typed yet");
        desk.last_input = Some(t0);
        assert!(!desk.quiet(t0 + Duration::from_secs(4)));
        assert!(desk.quiet(t0 + reexec::IDLE));
        // A field or popup open waits, however long it has been.
        press(&mut desk, '2');
        desk.key(KeyEvent::from(KeyCode::Enter));
        assert!(matches!(desk.mode, Mode::Compose(..)));
        assert!(!desk.quiet(t0 + Duration::from_secs(60)));
        desk.key(KeyEvent::from(KeyCode::Esc));
        assert!(desk.mode == Mode::Desk);
        assert!(desk.quiet(t0 + Duration::from_secs(60)));
        press(&mut desk, '?');
        assert!(!desk.quiet(t0 + Duration::from_secs(60)));
        press(&mut desk, 'q');
        // The first n of a question waits for the second.
        desk.pending_no = Some(1);
        assert!(!desk.quiet(t0 + Duration::from_secs(60)));
    }

    #[test]
    fn the_next_lazygtd_puts_back_the_box_item_pane_and_scroll() {
        let mut desk = Desk::demo();
        press(&mut desk, '3');
        press(&mut desk, 'j');
        let item = desk.row_item().unwrap().id;
        desk.detail_scroll = 3;
        desk.read_order = vec![5, 4];
        let resume = desk.resume_state("9.9.9+main.synthetic");
        assert_eq!(resume.item, Some(item));
        assert!(!resume.agents);

        let mut next = Desk::demo();
        next.apply_resume(resume);
        assert_eq!(next.selected_box, desk.selected_box);
        assert_eq!(next.row_item().map(|i| i.id), Some(item));
        assert_eq!(next.detail_scroll, 3);
        assert_eq!(next.read_order, [5, 4]);
        assert_eq!(
            next.status,
            "lazygtd を 9.9.9+main.synthetic に入れ替えました"
        );

        // The Agents pane, on the agent it was on: both desks have the same
        // words waiting for the orchestrator.
        let ask = |desk: &mut Desk| {
            let it = desk.store.show(item).unwrap();
            desk.store
                .send_message(it.id, it.revision, "Please look", "user")
                .unwrap();
            desk.reload().unwrap();
        };
        ask(&mut desk);
        press(&mut desk, '0');
        assert!(desk.agents.on);
        let who = desk.agents.who.clone();
        assert!(who.is_some());
        let mut next = Desk::demo();
        ask(&mut next);
        next.apply_resume(desk.resume_state("9.9.9"));
        assert!(next.agents.on);
        assert_eq!(next.agents.who, who);
        for who in [
            agent_pane::Who::Orchestrator,
            agent_pane::Who::Run(7),
            agent_pane::Who::Worker("impl-x".into()),
        ] {
            assert_eq!(who_from_text(&who_text(&who)), Some(who));
        }
    }

    #[test]
    fn an_items_conversation_shows_the_newest_first_below_its_body() {
        let mut store = Sqlite::demo().unwrap();
        let item = store
            .add_with_body("Synthetic talk", "Synthetic body text", "user")
            .unwrap();
        let item = store
            .move_to(item.id, item.revision, "next", "user")
            .unwrap();
        let mut item = item;
        for (body, actor) in [
            ("Synthetic ask one", "user"),
            ("Synthetic reply one", "agent"),
            ("Synthetic ask two", "user"),
            ("Synthetic reply two", "agent"),
        ] {
            item = if actor == "agent" {
                store.reply(item.id, item.revision, body, actor).unwrap()
            } else {
                store
                    .send_message(item.id, item.revision, body, actor)
                    .unwrap()
            };
        }
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        desk.selected_row = desk.entries[NEXT]
            .iter()
            .position(|i| i.id == item.id)
            .expect("an unread reply is the user's turn");
        let screen = view_text(&mut desk, 160, 60);
        let at = |text: &str| {
            screen
                .iter()
                .position(|line| line.contains(text))
                .unwrap_or_else(|| panic!("{text}: {}", screen.join("\n")))
        };
        // The body and the heading stay above the conversation.
        assert!(at("Synthetic body text") < at("エージェントとの会話（新しい順）"));
        assert!(at("エージェントとの会話（新しい順）") < at("Synthetic reply two"));
        assert!(at("Synthetic reply two") < at("Synthetic ask two"));
        assert!(at("Synthetic ask two") < at("Synthetic reply one"));
        assert!(at("Synthetic reply one") < at("Synthetic ask one"));
        // It opens at the top, where the latest reply is.
        assert_eq!(desk.detail_scroll, 0);

        // Reading still goes by moving off it after READ_AFTER.
        let t0 = Instant::now();
        desk.observe_read(t0);
        desk.observe_read(t0 + Duration::from_secs(30));
        assert!(desk.store.show(item.id).unwrap().unread_reply);
        desk.select(INBOX);
        desk.observe_read(t0 + Duration::from_secs(31));
        assert!(!desk.store.show(item.id).unwrap().unread_reply);
    }

    #[test]
    fn moving_off_a_reply_reads_it_and_it_leads_the_read_rows() {
        let mut store = Sqlite::demo().unwrap();
        let mut add = |title: &str| {
            let item = store.add_with_body(title, "", "user").unwrap();
            store
                .move_to(item.id, item.revision, "next", "user")
                .unwrap()
        };
        let first = add("Synthetic first");
        let second = add("Synthetic second");
        let third = add("Synthetic third");
        for item in [&second, &third] {
            store
                .reply(item.id, item.revision, "Done", "agent")
                .unwrap();
        }
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        let ids = [first.id, second.id, third.id];
        let order = |desk: &Desk| -> Vec<i64> {
            desk.entries[NEXT]
                .iter()
                .map(|i| i.id)
                .filter(|id| ids.contains(id))
                .collect()
        };
        let row_of = |desk: &Desk, id| desk.entries[NEXT].iter().position(|i| i.id == id);
        let unread = |desk: &Desk, id| desk.store.show(id).unwrap().unread_reply;
        assert_eq!(order(&desk), [second.id, third.id, first.id]);
        desk.selected_row = row_of(&desk, third.id).unwrap();
        let t0 = Instant::now();
        desk.observe_read(t0);

        // Move the cursor as j/k or a click would.
        let go = |desk: &mut Desk, id| desk.selected_row = row_of(desk, id).unwrap();
        // A glance: off it within READ_AFTER, it stays unread.
        go(&mut desk, first.id);
        desk.observe_read(t0 + Duration::from_secs(2));
        assert!(unread(&desk, third.id));
        go(&mut desk, third.id);
        desk.observe_read(t0 + Duration::from_secs(3));

        // Open for longer, it stays unread until the cursor moves off it.
        desk.observe_read(t0 + Duration::from_secs(30));
        assert!(unread(&desk, third.id));
        let before = row_of(&desk, first.id);
        go(&mut desk, first.id);
        desk.observe_read(t0 + Duration::from_secs(31));
        assert!(!unread(&desk, third.id));
        // Read, it leads the read rows instead of going back to its place
        // after the first, and the row the cursor moved to does not move.
        assert_eq!(order(&desk), [second.id, third.id, first.id]);
        assert_eq!(desk.picked().unwrap().id, first.id);
        assert_eq!(row_of(&desk, first.id), before);

        // The next one read goes above it.
        go(&mut desk, second.id);
        desk.observe_read(t0 + Duration::from_secs(40));
        go(&mut desk, third.id);
        desk.observe_read(t0 + Duration::from_secs(46));
        assert!(!unread(&desk, second.id));
        assert_eq!(order(&desk), [second.id, third.id, first.id]);
        assert_eq!(desk.picked().unwrap().id, third.id);
        assert_eq!(desk.read_order[..2], [second.id, third.id]);
    }

    #[test]
    fn an_unread_reply_comes_first_in_its_box_and_the_cursor_stays() {
        let mut store = Sqlite::demo().unwrap();
        let mut add = |title: &str| {
            let item = store.add_with_body(title, "", "user").unwrap();
            store
                .move_to(item.id, item.revision, "next", "user")
                .unwrap()
        };
        let first = add("Synthetic first");
        let second = add("Synthetic second");
        let third = add("Synthetic third");
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        let order = |desk: &Desk| -> Vec<i64> {
            desk.entries[NEXT]
                .iter()
                .map(|i| i.id)
                .filter(|id| [first.id, second.id, third.id].contains(id))
                .collect()
        };
        assert_eq!(order(&desk), [first.id, second.id, third.id]);
        desk.selected_row = desk.entries[NEXT]
            .iter()
            .position(|i| i.id == second.id)
            .unwrap();

        // A reply to the third lifts it above the others, which keep their
        // order; the cursor stays on the second.
        desk.store
            .reply(third.id, third.revision, "Done", "agent")
            .unwrap();
        desk.reload().unwrap();
        assert_eq!(order(&desk), [third.id, first.id, second.id]);
        assert_eq!(desk.entries[NEXT][0].id, third.id);
        assert_eq!(desk.row_item().map(|i| i.id), Some(second.id));

        // Two unread replies keep their own order (by id).
        desk.store
            .reply(second.id, second.revision, "Done", "agent")
            .unwrap();
        desk.reload().unwrap();
        assert_eq!(order(&desk), [second.id, third.id, first.id]);
        assert_eq!(desk.row_item().map(|i| i.id), Some(second.id));

        // Read, the reply goes back to its place.
        let through = desk
            .store
            .conversation(third.id)
            .unwrap()
            .last()
            .unwrap()
            .id;
        desk.store.mark_read(third.id, through).unwrap();
        desk.reload().unwrap();
        assert_eq!(order(&desk), [second.id, first.id, third.id]);
        assert_eq!(desk.row_item().map(|i| i.id), Some(second.id));
    }

    #[test]
    fn an_unread_reply_turns_the_row_green_instead_of_a_mark() {
        let mut store = Sqlite::demo().unwrap();
        let plain = store.add_with_body("Synthetic plain", "", "user").unwrap();
        store
            .move_to(plain.id, plain.revision, "next", "user")
            .unwrap();
        let replied = store
            .add_with_body("Synthetic replied", "", "user")
            .unwrap();
        let replied = store
            .move_to(replied.id, replied.revision, "next", "user")
            .unwrap();
        let replied = store
            .reply(replied.id, replied.revision, "Done", "agent")
            .unwrap();
        assert!(replied.unread_reply);
        assert_eq!(list_mark(&replied, 0), "");
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        let row_of = |desk: &Desk, id| {
            desk.entries[NEXT]
                .iter()
                .position(|i| i.id == id)
                .expect("both are the user's turn")
        };
        // The color of the first letter of a title in the boxes, the left
        // side of the screen (Details on the right repeats the picked title).
        let color = |desk: &mut Desk, title: &str| {
            let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|frame| desk.draw(frame)).unwrap();
            let b = term.backend().buffer();
            let lines = view(desk, 120, 40);
            let (y, x) = lines
                .iter()
                .enumerate()
                .find_map(|(y, line)| {
                    let x = line[..line.find(title)?].chars().count();
                    assert!(!line.contains("● "), "{line}");
                    (x < 50).then_some((y, x))
                })
                .expect("the title is in a box");
            let (x, y) = (u16::try_from(x).unwrap(), u16::try_from(y).unwrap());
            let cell = &b[(x, y)];
            (cell.fg, cell.bg)
        };

        desk.selected_row = row_of(&desk, plain.id);
        assert_eq!(color(&mut desk, "Synthetic replied"), (GREEN, BG));
        assert_eq!(color(&mut desk, "Synthetic plain"), (BG, TEXT));
        desk.selected_row = row_of(&desk, replied.id);
        // The cursor on an unread row stays green, filled.
        assert_eq!(color(&mut desk, "Synthetic replied"), (BG, GREEN));
        assert_eq!(color(&mut desk, "Synthetic plain"), (TEXT, BG));
        // Words written after the reply keep their mark on the green row.
        let replied = desk
            .store
            .send_message(replied.id, replied.revision, "One more", "user")
            .unwrap();
        assert_eq!(list_mark(&replied, 0), "◌ ");
        assert_eq!(row_style(&replied, false), Style::new().fg(GREEN).bg(BG));
    }

    #[test]
    fn next_actions_hold_only_the_users_turn_and_a_reply_passes_it_at_once() {
        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic bound", "", "user").unwrap();
        let item = store
            .move_to(item.id, item.revision, "next", "user")
            .unwrap();
        let item = store
            .instruct(item.id, item.revision, "worker: impl-x\nmore", "agent")
            .unwrap();
        let item = store
            .change_meta(
                item.id,
                item.revision,
                PlanField::YourTurn,
                "Pick one",
                "agent",
            )
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_watch = Some(agent_pane::Watch::for_test());
        desk.select(NEXT);
        desk.selected_row = desk.entries[NEXT]
            .iter()
            .position(|i| i.id == item.id)
            .expect("the user's turn is in Next Actions");
        let screen = view(&mut desk, 120, 40).join("\n");
        assert!(!screen.contains("自分 ·"), "{screen}");
        assert!(!screen.contains("あなたの番 ·"), "{screen}");

        desk.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        desk.paste("B にする");
        desk.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            desk.status.starts_with("worker impl-x 宛てに保存しました"),
            "{}",
            desk.status
        );
        assert!(!desk.entries[NEXT].iter().any(|i| i.id == item.id));
        // The worker holds it now: the Agents pane shows it, Waiting For
        // does not, and picking it from the pane opens it there.
        assert!(!desk.entries[WAITING].iter().any(|i| i.id == item.id));
        desk.focus_held(item.id);
        assert_eq!(desk.selected_box, WAITING);
        assert_eq!(desk.picked().unwrap().id, item.id);
        let screen = view(&mut desk, 120, 40).concat().replace(' ', "");
        assert!(screen.contains("▌自分（未送信）"), "{screen}");
        assert!(screen.contains("▌Bにする"), "{screen}");
        assert!(screen.contains("◌AI·"), "queued mark in the list: {screen}");
        assert!(screen.contains("◌受け取り待ち│"), "{screen}");
        let latest = desk.store.show(item.id).unwrap();
        let messages = desk.store.conversation(item.id).unwrap();
        let text = handling_detail(&latest, &messages, None, 0, None).unwrap();
        assert!(text.contains("\n宛先: worker impl-x\n"), "{text}");
        assert!(screen.contains("窓口がまだ届けていません"), "{screen}");

        let through = desk.store.conversation(item.id).unwrap()[0].id;
        assert_eq!(desk.store.deliver(item.id, through, "impl-x").unwrap(), 1);
        desk.reload().unwrap();
        let screen = view(&mut desk, 120, 40).concat().replace(' ', "");
        assert!(screen.contains("▌自分（impl-xに届けた）"), "{screen}");
        assert!(!desk.store.show(item.id).unwrap().pending_message);
        assert!(!screen.contains("◌AI·"), "{screen}");
        assert!(screen.contains("⠋AI·"), "spinner in the list: {screen}");
        assert!(screen.contains("⠋対応中│"), "{screen}");
        assert!(screen.contains("受け取り:workerimpl-x"), "{screen}");
        desk.tick(Instant::now());
        let screen = view(&mut desk, 120, 40).concat().replace(' ', "");
        assert!(screen.contains("⠙AI·"), "the spinner turns: {screen}");

        // The worker's handback brings the item back to Next Actions.
        let latest = desk.store.show(item.id).unwrap();
        desk.store
            .change_meta(
                latest.id,
                latest.revision,
                PlanField::YourTurn,
                "Review it",
                "agent",
            )
            .unwrap();
        desk.reload().unwrap();
        assert!(desk.entries[NEXT].iter().any(|i| i.id == item.id));
        assert!(!desk.entries[WAITING].iter().any(|i| i.id == item.id));
    }

    #[test]
    fn rows_lead_with_the_next_move_and_whom_an_item_waits_on() {
        let mut store = Sqlite::demo().unwrap();
        let today = store.today().unwrap();
        let item = store
            .add_with_body("Synthetic request", "", "user")
            .unwrap();
        let item = store
            .move_to(item.id, item.revision, "waiting", "user")
            .unwrap();
        let item = store
            .change_meta(
                item.id,
                item.revision,
                PlanField::Who,
                "Synthetic team",
                "user",
            )
            .unwrap();
        let item = store
            .change_meta(
                item.id,
                item.revision,
                PlanField::Since,
                "2026-11-24",
                "user",
            )
            .unwrap();
        let this_year = format!("{}-12-01", &item.planning.since.as_deref().unwrap()[0..4]);
        assert_eq!(
            format_task(&item, WAITING, &this_year),
            "11/24〜 Synthetic team · Synthetic request"
        );
        // Another year's date keeps its year; the title stays as typed.
        assert_eq!(
            format_task(&item, WAITING, "2027-01-05"),
            "2026/11/24〜 Synthetic team · Synthetic request"
        );
        assert_eq!(format_task(&item, INBOX, &today), "Synthetic request");

        // A handback can run to several lines; the row takes the first.
        let mut item = item;
        item.planning.your_turn =
            Some("\nReopen lazygtd and check the rows\nDetails follow".into());
        assert_eq!(
            format_task(&item, NEXT, &today),
            "Reopen lazygtd and check the rows · Synthetic request"
        );
        item.planning.due = Some("2000-01-01".into());
        assert_eq!(
            format_task(&item, NEXT, &today),
            "締切 · Reopen lazygtd and check the rows · Synthetic request"
        );
        assert_eq!(short_date("someday", &today), None);
    }

    #[test]
    fn your_turn_shows_in_next_actions_and_done_items_open_read_only() {
        let mut store = Sqlite::demo().unwrap();
        let item = store
            .add_with_body("Synthetic handed back", "", "user")
            .unwrap();
        let item = store
            .move_to(item.id, item.revision, "reference", "user")
            .unwrap();
        let item = store
            .change_meta(
                item.id,
                item.revision,
                PlanField::YourTurn,
                "Sign the synthetic form",
                "agent",
            )
            .unwrap();
        let item = store
            .change_meta(
                item.id,
                item.revision,
                PlanField::Source,
                "tracker:synthetic-1",
                "user",
            )
            .unwrap();
        let closed = store
            .add_with_body("Synthetic finished", "Closed body", "user")
            .unwrap();
        store.done(closed.id, closed.revision, "user").unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        let row = desk.entries[NEXT]
            .iter()
            .position(|i| i.id == item.id)
            .expect("your turn is in Next Actions");
        assert_eq!(
            format_task(&desk.entries[NEXT][row], NEXT, &desk.today),
            "Sign the synthetic form · Synthetic handed back"
        );
        desk.selected_row = row;
        let screen = view(&mut desk, 120, 40).concat().replace(' ', "");
        assert!(screen.contains("あなたの番（mで済ませる）"), "{screen}");
        assert!(screen.contains("出どころ:tracker:synthetic-1"), "{screen}");
        desk.key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        assert!(
            desk.store
                .show(item.id)
                .unwrap()
                .planning
                .your_turn
                .is_none()
        );
        assert!(!desk.entries[NEXT].iter().any(|i| i.id == item.id));

        desk.key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE));
        let Mode::Closed(items, _) = &desk.mode else {
            panic!("no done view");
        };
        assert_eq!(items[0].id, closed.id);
        let screen = view(&mut desk, 120, 40).concat().replace(' ', "");
        assert!(screen.contains("済んだ項目"), "{screen}");
        assert!(screen.contains("Closedbody"), "{screen}");
        // Keys that change items elsewhere do nothing here.
        for key in ['x', 'e', 'f'] {
            desk.key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        }
        assert!(desk.store.show(closed.id).unwrap().done);
        desk.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(desk.mode == Mode::Desk);
    }

    /// The screen as a terminal shows it: the cell a wide character covers is
    /// left out, so Japanese reads without gaps.
    pub(super) fn view_text(desk: &mut Desk, width: u16, height: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|frame| desk.draw(frame)).unwrap();
        let b = term.backend().buffer();
        (0..height)
            .map(|y| {
                let mut line = String::new();
                let mut skip = 0;
                for x in 0..width {
                    let symbol = b[(x, y)].symbol();
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
                    line.push_str(symbol);
                }
                line
            })
            .collect()
    }

    /// Every wide cell on screen is followed by a blank one, as ratatui's
    /// diff assumes; otherwise it skips the next cell and the terminal shows
    /// the wide character over whatever was drawn there.
    fn assert_wide_cells_are_followed_by_blanks(b: &ratatui::buffer::Buffer) {
        for y in b.area.top()..b.area.bottom() {
            for x in b.area.left()..b.area.right() - 1 {
                if unicode_width::UnicodeWidthStr::width(b[(x, y)].symbol()) > 1 {
                    assert_eq!(
                        b[(x + 1, y)].symbol(),
                        " ",
                        "({x}, {y}) {:?} hides the next cell",
                        b[(x, y)].symbol(),
                    );
                }
            }
        }
    }

    #[test]
    fn popups_keep_their_left_border_over_japanese_text() {
        // Wide characters start at even columns, so one is half under a
        // popup whose left border is at an odd column.
        let row = "日本語の題".repeat(30);
        for width in [99, 100, 101, 120] {
            let mut term = Terminal::new(TestBackend::new(width, 30)).unwrap();
            term.draw(|f| {
                let area = f.area();
                f.render_widget(Paragraph::new(vec![Line::from(row.as_str()); 30]), area);
                popup(f, area, "Add Inbox item", "日本語の入力".into(), 11);
            })
            .unwrap();
            let b = term.backend().buffer();
            assert_wide_cells_are_followed_by_blanks(b);
            let rect = popup_rect(b.area, 11);
            for y in rect.top()..rect.bottom() {
                assert!(
                    ["│", "┌", "└"].contains(&b[(rect.x, y)].symbol()),
                    "width {width} row {y}: {:?}",
                    b[(rect.x, y)].symbol()
                );
            }
        }
    }

    #[test]
    fn add_dialog_over_the_demo_draws_no_hidden_cells() {
        for width in [100, 101, 120, 121] {
            let mut desk = Desk::demo();
            press(&mut desk, '3');
            press(&mut desk, 'c');
            for ch in "日本語の入力をためしています。".chars() {
                press(&mut desk, ch);
            }
            assert!(matches!(desk.mode, Mode::Add(_)));
            let mut term = Terminal::new(TestBackend::new(width, 40)).unwrap();
            term.draw(|frame| desk.draw(frame)).unwrap();
            assert_wide_cells_are_followed_by_blanks(term.backend().buffer());
        }
    }

    #[test]
    fn add_dialog_is_large_but_fits_a_small_terminal() {
        let mut desk = Desk::demo();
        press(&mut desk, 'c');
        for (width, height, expected) in [
            (200, 60, Rect::new(36, 13, 128, 33)),
            (100, 30, Rect::new(0, 0, 100, 30)),
            (
                MIN_WIDTH,
                MIN_HEIGHT,
                Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT),
            ),
        ] {
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|frame| desk.draw(frame)).unwrap();
            assert_eq!(desk.hits.popup, Some(expected), "{width}x{height}");
            let b = term.backend().buffer();
            assert_eq!(b[(expected.x, expected.y)].symbol(), "┌");
            assert_eq!(
                b[(expected.right() - 1, expected.bottom() - 1)].symbol(),
                "┘"
            );
        }
        // The other popups keep their size.
        assert_eq!(
            popup_rect(Rect::new(0, 0, 200, 60), 11),
            Rect::new(68, 24, 64, 11)
        );
    }

    #[test]
    fn question_and_its_typed_answer_are_as_large_as_the_add_dialog() {
        let mut store = Sqlite::demo().unwrap();
        let body = vec!["長い本文"; 80].join("\n");
        let q = serde_json::json!({"kind": "worker", "title": "Synthetic ask", "body": body,
            "choices": [{"id": 1, "label": "A", "recommended": true}]});
        let id = store
            .import_question(&serde_json::from_value(q).unwrap(), questions::now())
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        let sizes = [
            (200, 60, Rect::new(36, 13, 128, 33)),
            (100, 30, Rect::new(0, 0, 100, 30)),
            (
                MIN_WIDTH,
                MIN_HEIGHT,
                Rect::new(0, 0, MIN_WIDTH, MIN_HEIGHT),
            ),
        ];
        for (width, height, expected) in sizes {
            desk.open_question(id);
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|frame| desk.draw(frame)).unwrap();
            assert_eq!(desk.hits.popup, Some(expected), "{width}x{height}");
            let b = term.backend().buffer();
            assert_eq!(b[(expected.x, expected.y)].symbol(), "┌");
            assert_eq!(
                b[(expected.right() - 1, expected.bottom() - 1)].symbol(),
                "┘"
            );
            // A page is what the popup shows, less two lines of context.
            assert_eq!(desk.question_page, expected.height - 4);
            desk.key(KeyEvent::from(KeyCode::Char(' ')));
            assert_eq!(desk.question_scroll, expected.height - 4);
        }
        for (width, height, expected) in sizes {
            desk.mode = Mode::QuestionText(id, false, true, Draft::default());
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|frame| desk.draw(frame)).unwrap();
            assert_eq!(desk.hits.popup, Some(expected), "{width}x{height}");
        }
    }

    #[test]
    fn add_dialog_leaves_room_for_composing_text_before_the_border() {
        // The terminal draws text being composed by an input method from
        // the cursor rightwards over the cells there, so the cursor stays
        // well left of the right border.
        let text = "今日の会議の議題を三つ書いてから資料を集めて送るaz";
        for (width, needed) in [(MIN_WIDTH, 16), (100, 24), (140, 24)] {
            let mut desk = Desk::demo();
            press(&mut desk, 'c');
            for ch in text.chars().cycle().take(300) {
                press(&mut desk, ch);
                let mut term = Terminal::new(TestBackend::new(width, 40)).unwrap();
                term.draw(|frame| desk.draw(frame)).unwrap();
                let popup = desk.hits.popup.unwrap();
                let border = popup.right() - 1;
                let cursor = term.get_cursor_position().unwrap();
                let room = border - cursor.x;
                assert!(
                    room > needed,
                    "width {width}: {room} columns before the border"
                );
                assert_eq!(term.backend().buffer()[(border, cursor.y)].symbol(), "│");
            }
        }
    }

    #[test]
    fn long_details_show_where_they_are_and_how_to_scroll() {
        let mut desk = Desk::demo();
        let item = desk.picked().cloned().unwrap();
        let body = (1..=60)
            .map(|i| format!("行 {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        desk.store
            .edit_body(item.id, item.revision, &body, "user")
            .unwrap();
        desk.reload().unwrap();

        let screen = view_text(&mut desk, 120, 30);
        let footer = screen
            .iter()
            .find(|line| line.contains("Ctrl+D/U PgDn/PgUp・ホイール: スクロール"))
            .unwrap_or_else(|| panic!("{}", screen.join("\n")));
        assert!(footer.contains(" 1-"), "{footer}");
        assert!(footer.contains('▼'), "{footer}");
        assert!(screen.iter().any(|line| line.ends_with('┃')));

        desk.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        let page = desk.detail_page;
        assert_eq!(desk.detail_scroll, page);
        let screen = view_text(&mut desk, 120, 30);
        assert!(
            screen
                .iter()
                .any(|line| line.contains(&format!(" {}-", page + 1))),
            "{}",
            screen.join("\n")
        );

        for _ in 0..30 {
            desk.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert_eq!(desk.detail_scroll, desk.detail_max);
        let screen = view_text(&mut desk, 120, 30);
        let footer = screen
            .iter()
            .find(|line| line.contains("スクロール"))
            .unwrap();
        assert!(!footer.contains('▼'), "{footer}");

        // In the reply field Ctrl+D/U edit the draft; PgDn/PgUp still scroll,
        // and the border names only those.
        desk.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        let before = desk.detail_scroll;
        desk.key(KeyEvent::from(KeyCode::Enter));
        assert!(matches!(desk.mode, Mode::Compose(..)));
        for c in "ab".chars() {
            press(&mut desk, c);
        }
        desk.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        desk.key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(desk.detail_scroll, before);
        let Mode::Compose(_, draft) = &desk.mode else {
            panic!("{:?}", desk.mode)
        };
        assert_eq!(draft.as_str(), "b");
        desk.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(desk.detail_scroll, before - page);
        desk.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(desk.detail_scroll, before);
        let screen = view_text(&mut desk, 120, 30);
        assert!(
            screen
                .iter()
                .any(|line| line.contains("▼ PgDn/PgUp・ホイール: スクロール")),
            "{}",
            screen.join("\n")
        );
        desk.key(KeyEvent::from(KeyCode::Esc));

        // A short item shows no position at all.
        press(&mut desk, 'j');
        let screen = view_text(&mut desk, 120, 30);
        assert!(!screen.iter().any(|line| line.contains("スクロール")));
    }

    #[test]
    fn details_position_drops_the_keys_when_narrow() {
        assert_eq!(
            detail_position(0, 10, 25, 80, &scroll_keys(false, false)),
            " 1-10/25行 ▼ Ctrl+D/U PgDn/PgUp: スクロール "
        );
        assert_eq!(
            detail_position(0, 10, 25, 80, &scroll_keys(false, true)),
            " 1-10/25行 ▼ Ctrl+D/U PgDn/PgUp・ホイール: スクロール "
        );
        assert_eq!(
            detail_position(0, 10, 25, 80, &scroll_keys(true, true)),
            " 1-10/25行 ▼ PgDn/PgUp・ホイール: スクロール "
        );
        assert_eq!(
            detail_position(15, 10, 25, 20, &scroll_keys(false, true)),
            " 16-25/25行 "
        );
    }

    fn mouse_at(desk: &mut Desk, kind: MouseEventKind, (x, y): (u16, u16)) {
        desk.mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn click(desk: &mut Desk, at: (u16, u16)) {
        mouse_at(desk, MouseEventKind::Down(MouseButton::Left), at);
    }

    /// Where `needle` starts on a screen from `view`, one symbol per cell.
    fn locate(screen: &[String], needle: &str) -> (u16, u16) {
        screen
            .iter()
            .enumerate()
            .find_map(|(y, line)| {
                let i = line.find(needle)?;
                Some((line[..i].chars().count() as u16, y as u16))
            })
            .unwrap_or_else(|| panic!("{needle} not on\n{}", screen.join("\n")))
    }

    #[test]
    fn a_click_picks_the_box_and_the_row_under_it() {
        let mut desk = Desk::demo();
        let add = |desk: &mut Desk, title: &str| {
            desk.store.add_with_body(title, "", "user").unwrap();
        };
        add(&mut desk, "Synthetic first");
        add(&mut desk, "Synthetic second");
        desk.reload().unwrap();
        desk.select(INBOX);
        let screen = view(&mut desk, 120, 30);
        let second = locate(&screen, "Synthetic second");
        click(&mut desk, second);
        assert_eq!(desk.picked().unwrap().title, "Synthetic second");

        // Another box's border picks that box; a row of a box not picked
        // picks both the box and the row.
        let rect = desk.hits.boxes[WAITING];
        click(&mut desk, (rect.x + 2, rect.y));
        assert_eq!(desk.selected_box, WAITING);
        let screen = view(&mut desk, 120, 30);
        click(&mut desk, locate(&screen, "Synthetic first"));
        assert_eq!(desk.selected_box, INBOX);
        assert_eq!(desk.picked().unwrap().title, "Synthetic first");

        // A popup on top takes the clicks: nothing behind it changes.
        press(&mut desk, '?');
        view(&mut desk, 120, 30);
        click(&mut desk, (0, 1));
        assert_eq!(desk.mode, Mode::Help);
        assert_eq!(desk.selected_box, INBOX);
    }

    #[test]
    fn a_click_in_details_finds_the_link_under_it_even_when_wrapped() {
        let mut desk = Desk::demo();
        let long = format!("https://example.invalid/{}", "x".repeat(90));
        let body = format!(
            "[memo](file:///tmp/synthetic.md) and <https://example.invalid/a>\n\n{long}\n\nno link here"
        );
        desk.store
            .add_with_body("Synthetic links", &body, "user")
            .unwrap();
        desk.reload().unwrap();
        desk.select(INBOX);
        let screen = view(&mut desk, 120, 30);
        click(&mut desk, locate(&screen, "Synthetic links"));
        let screen = view(&mut desk, 120, 30);
        let at = |(x, y): (u16, u16)| Position::new(x, y);

        // The label and the target of a Markdown link both name it.
        let label = locate(&screen, "memo (file");
        assert_eq!(
            desk.link_at(at(label)).as_deref(),
            Some("file:///tmp/synthetic.md")
        );
        let target = locate(&screen, "synthetic.md");
        assert_eq!(
            desk.link_at(at(target)).as_deref(),
            Some("file:///tmp/synthetic.md")
        );
        let angle = locate(&screen, "example.invalid/a");
        assert_eq!(
            desk.link_at(at(angle)).as_deref(),
            Some("https://example.invalid/a")
        );
        // A bare URL wraps in Details; its second row still opens all of it.
        let (x, y) = locate(&screen, "https://example.invalid/xxx");
        let second = screen[usize::from(y) + 1]
            .chars()
            .position(|c| c == 'x')
            .unwrap();
        assert_eq!(desk.link_at(at((second as u16, y + 1))), Some(long.clone()));
        assert_eq!(desk.link_at(at((x, y))), Some(long));
        // Plain text is no link, and the click still does what it did.
        assert_eq!(desk.link_at(at(locate(&screen, "no link here"))), None);
        assert_eq!(desk.link_at(at(locate(&screen, "and https"))), None);

        // Scrolled, the rows under the click move with the text.
        desk.detail_scroll = 1;
        let screen = view(&mut desk, 120, 30);
        let target = locate(&screen, "synthetic.md");
        assert_eq!(
            desk.link_at(at(target)).as_deref(),
            Some("file:///tmp/synthetic.md")
        );
    }

    #[test]
    fn links_of_a_task_stay_clickable_below_a_question_asked_on_it() {
        let mut store = Sqlite::demo().unwrap();
        let item = store
            .add_with_body(
                "Synthetic asked",
                "[memo](file:///tmp/synthetic.md)",
                "user",
            )
            .unwrap();
        store
            .move_to(item.id, item.revision, "next", "user")
            .unwrap();
        let q = serde_json::json!({"kind": "worker", "title": "Which name", "body": "b",
            "item_id": item.id,
            "choices": [{"id": 1, "label": "A", "recommended": true},
                        {"id": 2, "label": "B", "recommended": false}]});
        store
            .import_question(&serde_json::from_value(q).unwrap(), questions::now())
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        assert!(desk.focused().is_some());
        let screen = view(&mut desk, 120, 40);
        let (x, y) = locate(&screen, "synthetic.md");
        assert_eq!(
            desk.link_at(Position::new(x, y)).as_deref(),
            Some("file:///tmp/synthetic.md")
        );
        // The question's plain lines open nothing.
        let (x, y) = locate(&screen, "Which name");
        assert_eq!(desk.link_at(Position::new(x, y)), None);
    }

    #[test]
    fn links_in_a_question_open_wherever_it_shows_and_answer_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazygtd.db");
        let draft = dir.path().join("draft.md");
        let long = format!("https://example.invalid/{}end", "x".repeat(150));
        let filler = (1..=60)
            .map(|n| format!("step {n}\n\n"))
            .collect::<String>();
        std::fs::write(
            &draft,
            "下書き [題名](https://example.invalid/draft) です\n",
        )
        .unwrap();
        let path = draft.to_str().unwrap();
        let digest = questions::draft_digest(path).unwrap();
        let mut store = Sqlite::open(&db).unwrap();
        let item = store.add_with_body("Synthetic asked", "", "user").unwrap();
        let body =
            format!("[memo](file:///synthetic-missing/synthetic.md) and\n\n{long}\n\n{filler}");
        let send = serde_json::json!({"kind": "send", "title": "Post?", "body": body,
            "destination": "https://example.invalid/pr/1",
            "draft_path": path, "draft_sha256": digest});
        let run = serde_json::json!({"kind": "approval", "title": "Run?",
            "body": "see https://example.invalid/why", "item_id": item.id,
            "command": "curl https://example.invalid/command"});
        let worker = serde_json::json!({"kind": "worker", "title": "Pick", "item_id": item.id,
            "body": "page [p](file:///tmp/synthetic.html)",
            "choices": [{"id": 1, "label": "A", "recommended": true},
                        {"id": 2, "label": "B", "recommended": false}]});
        let ids = [send, run, worker].map(|q| {
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        });
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.select(NEXT);
        for popup in [false, true] {
            for (id, expected) in [
                (
                    ids[0],
                    vec![
                        ("example.invalid/pr/1", "https://example.invalid/pr/1"),
                        ("](https", "https://example.invalid/draft"),
                        ("memo (file", "file:///synthetic-missing/synthetic.md"),
                        ("xxxend", long.as_str()),
                        ("https://example.invalid/xxx", long.as_str()),
                    ],
                ),
                (
                    ids[1],
                    vec![("example.invalid/why", "https://example.invalid/why")],
                ),
                (
                    ids[2],
                    vec![("synthetic.html", "file:///tmp/synthetic.html")],
                ),
            ] {
                desk.mode = Mode::Desk;
                desk.focus_question(Some(id));
                if popup {
                    desk.open_question(id);
                }
                let screen = view(&mut desk, 140, 44);
                let target = |desk: &Desk, (x, y): (u16, u16)| {
                    let at = Position::new(x, y);
                    match if popup {
                        desk.popup_target(at)
                    } else {
                        desk.target_at(at)
                    } {
                        Some(render::Target::Link(url)) => Some(url),
                        _ => None,
                    }
                };
                for (needle, url) in expected {
                    let at = locate(&screen, needle);
                    assert_eq!(target(&desk, at).as_deref(), Some(url), "{popup} {needle}");
                }
                if id == ids[1] {
                    // The command opens nothing.
                    let at = locate(&screen, "example.invalid/command");
                    assert_eq!(target(&desk, at), None);
                }
            }
        }

        // A click opens (here: a file that is missing) and changes nothing
        // else: not what is read, nor the place, nor an answer.
        for popup in [false, true] {
            desk.mode = Mode::Desk;
            desk.focus_question(Some(ids[0]));
            if popup {
                desk.open_question(ids[0]);
            }
            let screen = view(&mut desk, 140, 44);
            let at = locate(&screen, "memo (file");
            desk.status.clear();
            let mode = format!("{:?}", desk.mode);
            click(&mut desk, at);
            assert_eq!(desk.status, "", "waits for the release");
            mouse_at(&mut desk, MouseEventKind::Up(MouseButton::Left), at);
            assert!(desk.status.contains("synthetic.md"), "{}", desk.status);
            view(&mut desk, 140, 44);
            assert_eq!(format!("{:?}", desk.mode), mode);
            assert_eq!(desk.focused().unwrap().id, ids[0]);
            assert_eq!(desk.question_read, None);
            assert_eq!((desk.detail_scroll, desk.question_scroll), (0, 0));
            for id in ids {
                assert_eq!(kept_answer(&db, id), (None, None));
            }
        }
        // Let go elsewhere, the popup opens nothing.
        let screen = view(&mut desk, 140, 44);
        let (x, y) = locate(&screen, "memo (file");
        desk.status.clear();
        click(&mut desk, (x, y));
        mouse_at(&mut desk, MouseEventKind::Up(MouseButton::Left), (x, y + 1));
        assert_eq!(desk.status, "");
    }

    thread_local! {
        static COPIED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_copy(text: &str) -> Result<&'static str, String> {
        COPIED.with(|c| c.borrow_mut().push(text.to_owned()));
        Ok("テスト")
    }

    fn copied() -> Vec<String> {
        COPIED.with(|c| std::mem::take(&mut *c.borrow_mut()))
    }

    /// A press and a release at `at`, as the terminal reports a click.
    fn tap(desk: &mut Desk, at: (u16, u16)) {
        click(desk, at);
        mouse_at(desk, MouseEventKind::Up(MouseButton::Left), at);
    }

    fn drag(desk: &mut Desk, from: (u16, u16), to: (u16, u16)) {
        click(desk, from);
        mouse_at(desk, MouseEventKind::Drag(MouseButton::Left), to);
        mouse_at(desk, MouseEventKind::Up(MouseButton::Left), to);
    }

    fn details_with(body: &str) -> (Desk, Vec<String>) {
        let mut desk = Desk::demo();
        desk.copier = record_copy;
        desk.store
            .add_with_body("Synthetic copy", body, "user")
            .unwrap();
        desk.reload().unwrap();
        desk.select(INBOX);
        let screen = view(&mut desk, 120, 30);
        tap(&mut desk, locate(&screen, "Synthetic copy"));
        let screen = view(&mut desk, 120, 30);
        copied();
        (desk, screen)
    }

    #[test]
    fn a_click_on_code_in_details_copies_all_of_it() {
        let (mut desk, screen) = details_with(
            "run `cargo test --locked` then\n\n```sh\ngit fetch origin\ngit merge origin/main\n```\n\nand https://example.invalid/x",
        );
        tap(&mut desk, locate(&screen, "test --locked"));
        assert_eq!(copied(), ["cargo test --locked"]);
        assert!(desk.status.starts_with("コピーしました"), "{}", desk.status);
        // Any row of a block copies the whole block.
        tap(&mut desk, locate(&screen, "origin/main"));
        assert_eq!(copied(), ["git fetch origin\ngit merge origin/main"]);
        // Plain text copies nothing; a link still opens and is not copied.
        tap(&mut desk, locate(&screen, "then"));
        assert!(copied().is_empty());
        assert_eq!(
            desk.link_at(Position::new(
                locate(&screen, "example.invalid").0,
                locate(&screen, "example.invalid").1
            ))
            .as_deref(),
            Some("https://example.invalid/x")
        );
    }

    #[test]
    fn a_drag_in_details_copies_only_what_details_shows() {
        let (mut desk, screen) = details_with("first line here\nsecond line here\nthird");
        let detail = Block::bordered().inner(desk.hits.detail);
        let (x, y) = locate(&screen, "line here");
        // From "line" in the first row to past the right edge of Details in
        // the second: the row ends there, and nothing beside Details joins.
        drag(&mut desk, (x, y), (119, y + 1));
        assert_eq!(copied(), ["line here\nsecond line here"]);
        assert!(desk.status.contains("2 行"), "{}", desk.status);
        assert_eq!(
            desk.selection.unwrap().span(),
            (
                (usize::from(y - detail.y), x - detail.x),
                (usize::from(y + 1 - detail.y), detail.width - 1)
            )
        );
        // Past the left border, into the boxes, it stops at the row's start.
        drag(&mut desk, (x, y), (0, y + 1));
        assert_eq!(copied(), ["line here\ns"]);
        // The selection shows reversed until the next key.
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| desk.draw(frame)).unwrap();
        let cell = &term.backend().buffer()[(x, y)];
        assert!(cell.modifier.contains(Modifier::REVERSED));
        press(&mut desk, 'j');
        assert_eq!(desk.selection, None);

        // Backwards, from the end of a row to the start of the one above.
        let (x, y) = locate(&screen, "third");
        drag(&mut desk, (x + 2, y), (detail.x, y - 1));
        assert_eq!(copied(), ["second line here\nthi"]);
    }

    #[test]
    fn a_drag_over_the_conversation_leaves_out_its_bars() {
        let mut desk = Desk::demo();
        desk.copier = record_copy;
        let item = desk
            .store
            .add_with_body("Synthetic talk", "", "user")
            .unwrap();
        desk.store
            .send_message(item.id, item.revision, "run make check please", "user")
            .unwrap();
        desk.reload().unwrap();
        desk.select(INBOX);
        desk.focus_item(item.id);
        let screen = view(&mut desk, 120, 30);
        copied();
        let detail = Block::bordered().inner(desk.hits.detail);
        let (_, y) = locate(&screen, "run make check");
        drag(&mut desk, (detail.x, y), (detail.right() - 1, y));
        assert_eq!(copied(), ["run make check please"]);
    }

    #[test]
    fn a_click_on_the_reply_field_opens_it_and_a_draft_keeps_it_open() {
        let mut desk = Desk::demo();
        view(&mut desk, 120, 30);
        let compose = desk.hits.compose;
        click(&mut desk, (compose.x + 3, compose.y + 2));
        assert!(matches!(desk.mode, Mode::Compose(..)));
        for c in "abc".chars() {
            press(&mut desk, c);
        }
        view(&mut desk, 120, 30);
        // The cursor goes where the field is clicked.
        click(&mut desk, (compose.x + 2, compose.y + 1));
        let Mode::Compose(_, draft) = &desk.mode else {
            panic!("{:?}", desk.mode)
        };
        assert_eq!(draft.cursor(), 1);
        // A click elsewhere does not throw the draft away.
        let rect = desk.hits.boxes[WAITING];
        click(&mut desk, (rect.x + 2, rect.y));
        assert!(matches!(desk.mode, Mode::Compose(..)));
        assert!(desk.status.contains("書きかけ"), "{}", desk.status);
        desk.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        for _ in 0..3 {
            desk.key(KeyEvent::from(KeyCode::Backspace));
        }
        view(&mut desk, 120, 30);
        click(&mut desk, (rect.x + 2, rect.y));
        assert_eq!(desk.mode, Mode::Desk);
        assert_eq!(desk.selected_box, WAITING);
    }

    #[test]
    fn the_wheel_scrolls_details_and_its_position_follows() {
        let mut desk = Desk::demo();
        let item = desk.picked().cloned().unwrap();
        let body = (1..=60)
            .map(|i| format!("行 {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        desk.store
            .edit_body(item.id, item.revision, &body, "user")
            .unwrap();
        desk.reload().unwrap();
        view(&mut desk, 120, 30);
        let detail = desk.hits.detail;
        let inside = (detail.x + 5, detail.y + 5);
        mouse_at(&mut desk, MouseEventKind::ScrollDown, inside);
        mouse_at(&mut desk, MouseEventKind::ScrollDown, inside);
        assert_eq!(desk.detail_scroll, 2 * WHEEL_ROWS);
        let screen = view_text(&mut desk, 120, 30);
        assert!(
            screen
                .iter()
                .any(|line| line.contains(&format!(" {}-", 2 * WHEEL_ROWS + 1))),
            "{}",
            screen.join("\n")
        );
        for _ in 0..100 {
            mouse_at(&mut desk, MouseEventKind::ScrollDown, inside);
        }
        assert_eq!(desk.detail_scroll, desk.detail_max);
        for _ in 0..100 {
            mouse_at(&mut desk, MouseEventKind::ScrollUp, inside);
        }
        assert_eq!(desk.detail_scroll, 0);

        // Over a list the wheel moves its selection instead.
        let row = desk.selected_row;
        let list = desk.hits.boxes[desk.selected_box];
        mouse_at(
            &mut desk,
            MouseEventKind::ScrollDown,
            (list.x + 2, list.y + 1),
        );
        assert_eq!(desk.selected_row, row + 1);
        assert_eq!(desk.detail_scroll, 0);

        // M turns the mouse off for the terminal; the hint drops the wheel.
        press(&mut desk, 'M');
        assert!(!desk.mouse);
        assert!(desk.status.contains("オフ"), "{}", desk.status);
        press(&mut desk, 'M');
        assert!(desk.mouse);
    }

    #[test]
    fn clicks_in_popups_pick_their_rows_and_choices() {
        let mut desk = Desk::demo();
        let item = desk
            .store
            .add_with_body("Synthetic move", "", "user")
            .unwrap();
        desk.reload().unwrap();
        desk.select(INBOX);
        desk.selected_row = desk.entries[INBOX]
            .iter()
            .position(|x| x.id == item.id)
            .unwrap();
        press(&mut desk, 'f');
        let screen = view(&mut desk, 120, 30);
        click(&mut desk, locate(&screen, "4 連"));
        assert_eq!(desk.mode, Mode::Desk);
        assert_eq!(desk.store.show(item.id).unwrap().box_id, "waiting");

        for title in ["Synthetic done 1", "Synthetic done 2"] {
            let done = desk.store.add_with_body(title, "", "user").unwrap();
            desk.store.done(done.id, done.revision, "user").unwrap();
        }
        desk.reload().unwrap();
        press(&mut desk, 'X');
        let screen = view(&mut desk, 120, 30);
        click(&mut desk, locate(&screen, "Synthetic done 1"));
        let Mode::Closed(items, row) = &desk.mode else {
            panic!("{:?}", desk.mode)
        };
        assert_eq!(items[*row].title, "Synthetic done 1");
        let popup = desk.hits.popup.unwrap();
        mouse_at(
            &mut desk,
            MouseEventKind::ScrollUp,
            (popup.x + 1, popup.y + 1),
        );
        let Mode::Closed(items, row) = &desk.mode else {
            panic!("{:?}", desk.mode)
        };
        assert_eq!(items[*row].title, "Synthetic done 2");
    }

    #[test]
    fn a_click_on_a_question_row_focuses_it_and_enter_opens_it() {
        let mut store = Sqlite::demo().unwrap();
        let body = vec!["長い本文"; 60].join("\n");
        for title in ["First ask", "Second ask"] {
            let q = serde_json::json!({"kind": "worker", "title": title, "body": body,
                "choices": [{"id": 1, "label": "A", "recommended": true}]});
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap();
        }
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        let screen = view(&mut desk, 140, 40);
        click(&mut desk, locate(&screen, "Second ask"));
        // A click focuses the question and never answers it.
        assert_eq!(desk.mode, Mode::Desk);
        assert_eq!(desk.selected_box, NEXT);
        assert_eq!(desk.focused().unwrap().title, "Second ask");
        assert_eq!(desk.store.questions(questions::now()).unwrap().len(), 2);
        let screen = view(&mut desk, 140, 40);
        click(&mut desk, locate(&screen, "Second ask"));
        assert_eq!(desk.mode, Mode::Desk);
        desk.key(KeyEvent::from(KeyCode::Enter));
        let Mode::Question(id) = desk.mode else {
            panic!("{:?}", desk.mode)
        };
        assert_eq!(
            desk.questions.iter().find(|q| q.id == id).unwrap().title,
            "Second ask"
        );
        // The wheel scrolls the question on top, and only over it.
        view(&mut desk, 140, 40);
        let popup = desk.hits.popup.unwrap();
        mouse_at(&mut desk, MouseEventKind::ScrollDown, (0, 0));
        assert_eq!(desk.question_scroll, 0);
        mouse_at(
            &mut desk,
            MouseEventKind::ScrollDown,
            (popup.x + 1, popup.y + 1),
        );
        assert_eq!(desk.question_scroll, WHEEL_ROWS);
    }

    /// The question's answer as kept in the DB: the choice and the text.
    fn kept_answer(db: &std::path::Path, id: i64) -> (Option<u8>, Option<String>) {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT answer_option, answer_text FROM local_question WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn questions_on_an_item_show_and_are_answered_in_its_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazygtd.db");
        let mut store = Sqlite::open(&db).unwrap();
        let plain = store.add_with_body("Synthetic plain", "", "user").unwrap();
        store
            .move_to(plain.id, plain.revision, "next", "user")
            .unwrap();
        // Waiting For, not the user's turn: only the questions bring it in.
        let item = store.add_with_body("Synthetic held", "", "user").unwrap();
        let item = store
            .move_to(item.id, item.revision, "waiting", "user")
            .unwrap();
        let import = |store: &mut Sqlite, q: serde_json::Value| {
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        };
        let long = (1..=60).map(|n| format!("step {n}\n")).collect::<String>();
        let approval = import(
            &mut store,
            serde_json::json!({"kind": "approval", "title": "Run it?", "item_id": item.id,
                "body": "Synthetic", "command": format!("synthetic-tool\n{long}")}),
        );
        let pick = import(
            &mut store,
            serde_json::json!({"kind": "worker", "title": "Pick one", "body": "b",
                "item_id": item.id,
                "choices": [{"id": 1, "label": "Keep", "recommended": true},
                            {"id": 2, "label": "Drop", "recommended": false}]}),
        );
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        let compact = |desk: &mut Desk| view(desk, 120, 40).join("\n").replace(' ', "");

        // One row for the item, on top, with its questions in it; no rows
        // of their own. It stays under Waiting For too, with the same mark.
        assert!(desk.question_rows().is_empty());
        let next: Vec<i64> = desk.entries[NEXT].iter().map(|x| x.id).collect();
        assert_eq!(next, [item.id, plain.id]);
        assert!(desk.entries[WAITING].iter().any(|x| x.id == item.id));
        desk.select(NEXT);
        assert_eq!(desk.focused().unwrap().id, approval);
        assert_eq!(desk.selected_row, 0);
        assert!(desk.picked().is_none());
        assert_eq!(desk.detail_item().unwrap().id, item.id);
        let screen = compact(&mut desk);
        assert!(screen.contains("◆問い2件·Syntheticheld"), "{screen}");
        assert!(!screen.contains("承認の問い:"), "{screen}");
        assert!(screen.contains("◆この項目への問い1/2"), "{screen}");
        assert!(screen.contains("1of2"), "{screen}");

        // j steps through the item's questions in its row, then on.
        press(&mut desk, 'j');
        assert_eq!(desk.focused().unwrap().id, pick);
        assert_eq!(desk.selected_row, 0);
        press(&mut desk, 'j');
        assert!(desk.focused().is_none());
        assert_eq!(desk.picked().unwrap().id, plain.id);
        press(&mut desk, 'k');
        press(&mut desk, 'k');
        assert_eq!(desk.focused().unwrap().id, approval);

        // The item shows below the question in Details; y needs the
        // question read to its end, not the item's.
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, approval), (None, None));
        for _ in 0..40 {
            view(&mut desk, 120, 40);
            press(&mut desk, ' ');
        }
        let screen = compact(&mut desk);
        assert!(screen.contains("Syntheticheld"), "{screen}");
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, approval).0, Some(1));
        // The next question on the same item takes its place.
        assert_eq!(desk.focused().unwrap().id, pick);
        assert_eq!(desk.picked(), None);
        let screen = compact(&mut desk);
        assert!(screen.contains("◆workerの問い·Syntheticheld"), "{screen}");

        // Answered all: the item goes back to Waiting For only, and the
        // cursor is on the task rows.
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, pick).0, Some(1));
        assert!(desk.focused().is_none());
        let next: Vec<i64> = desk.entries[NEXT].iter().map(|x| x.id).collect();
        assert_eq!(next, [plain.id]);
        assert_eq!(desk.picked().unwrap().id, plain.id);
    }

    #[test]
    fn next_actions_answers_its_questions_in_place_with_y_n_and_o() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazygtd.db");
        let mut store = Sqlite::open(&db).unwrap();
        let item = store.add_with_body("Synthetic task", "", "user").unwrap();
        let item = store
            .move_to(item.id, item.revision, "next", "user")
            .unwrap();
        let import = |store: &mut Sqlite, q: serde_json::Value| {
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        };
        let long = (1..=80).map(|n| format!("step {n}\n")).collect::<String>();
        let approval = import(
            &mut store,
            serde_json::json!({"kind": "approval", "title": "Run the synthetic tool?",
                "body": "Synthetic", "command": format!("synthetic-tool\n{long}")}),
        );
        let pair = import(
            &mut store,
            serde_json::json!({"kind": "worker", "title": "Pick a name", "body": "b",
                "choices": [{"id": 1, "label": "Keep", "recommended": true},
                            {"id": 2, "label": "Drop", "recommended": false}]}),
        );
        let three = import(
            &mut store,
            serde_json::json!({"kind": "desk", "title": "Which plan", "body": "b",
                "choices": [{"id": 1, "label": "Plan A", "recommended": false},
                            {"id": 2, "label": "Plan B", "recommended": true},
                            {"id": 3, "label": "Plan C", "recommended": false}]}),
        );
        let written = import(
            &mut store,
            serde_json::json!({"kind": "worker", "title": "Anything to add", "body": "b",
                "choices": [{"id": 1, "label": "No", "recommended": true}]}),
        );
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        let ids = |desk: &Desk| desk.questions.iter().map(|q| q.id).collect::<Vec<_>>();
        assert_eq!(ids(&desk), [approval, pair, three, written]);
        let compact = |desk: &mut Desk| view(desk, 120, 40).join("\n").replace(' ', "");

        // Next Actions opens on its first question, shown in full in Details.
        desk.select(NEXT);
        assert_eq!(desk.focused().unwrap().id, approval);
        assert!(desk.picked().is_none());
        let screen = compact(&mut desk);
        assert!(
            screen.contains(&format!("承認の問い#{approval}")),
            "{screen}"
        );
        assert!(screen.contains("──実行するコマンド（全文）──"), "{screen}");
        assert!(screen.contains("↓残り67行をSpaceで読むとy"), "{screen}");
        assert!(screen.contains("1of5"), "{screen}");

        // Task keys do nothing to the task hidden under a question.
        press(&mut desk, 'x');
        assert!(!desk.store.show(item.id).unwrap().done);

        // y before the end of the text does not approve; it says to read on.
        press(&mut desk, 'y');
        assert!(desk.inline_nudged);
        assert!(desk.status.contains("最後まで読む"), "{}", desk.status);
        assert_eq!(kept_answer(&db, approval), (None, None));
        // Moving away and back starts it from the top: read again.
        press(&mut desk, ' ');
        assert!(desk.detail_scroll > 0);
        press(&mut desk, 'j');
        press(&mut desk, 'k');
        assert_eq!(desk.focused().unwrap().id, approval);
        assert_eq!(desk.detail_scroll, 0);
        assert!(!desk.inline_nudged);
        for _ in 0..30 {
            view(&mut desk, 120, 40);
            press(&mut desk, ' ');
        }
        let screen = compact(&mut desk);
        assert!(
            screen.contains("読み終えました　yで答えられます"),
            "{screen}"
        );
        // Scrolling back up after reading it all still lets y approve.
        desk.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, approval).0, Some(1));
        // The next question takes its place.
        assert_eq!(desk.focused().unwrap().id, pair);

        // n asks for a second n; any other key takes it back.
        press(&mut desk, 'n');
        assert_eq!(desk.pending_no, Some(pair));
        assert!(compact(&mut desk).contains("もう一度nで「Drop」"));
        press(&mut desk, 'x');
        assert_eq!(desk.pending_no, None);
        assert_eq!(kept_answer(&db, pair), (None, None));
        press(&mut desk, 'n');
        press(&mut desk, 'n');
        assert_eq!(kept_answer(&db, pair).0, Some(2));
        assert_eq!(desk.focused().unwrap().id, three);

        // Three choices: y is the recommended one, n has none to pick, and
        // Enter opens the popup to pick by number.
        let screen = compact(&mut desk);
        assert!(screen.contains("y:PlanB"), "{screen}");
        press(&mut desk, 'n');
        assert_eq!(desk.pending_no, None);
        assert!(desk.status.contains("Enter"), "{}", desk.status);
        desk.key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(desk.mode, Mode::Question(three));
        press(&mut desk, 'q');
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, three).0, Some(2));

        // o writes the answer; Esc leaves the field for Next Actions.
        assert_eq!(desk.focused().unwrap().id, written);
        press(&mut desk, 'o');
        assert!(matches!(desk.mode, Mode::QuestionText(id, false, false, _) if id == written));
        desk.key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(desk.mode, Mode::Desk);
        press(&mut desk, 'o');
        for c in "Synthetic note".chars() {
            press(&mut desk, c);
        }
        desk.key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            kept_answer(&db, written),
            (None, Some("Synthetic note".into()))
        );

        // With every question answered, the task rows have the cursor again.
        assert!(desk.focused().is_none());
        assert_eq!(desk.picked().unwrap().id, item.id);
        let screen = compact(&mut desk);
        assert!(!screen.contains("◆"), "{screen}");
    }

    #[test]
    fn y_on_a_send_in_next_actions_approves_only_the_draft_details_showed() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("lazygtd.db");
        let draft = dir.path().join("draft.md");
        std::fs::write(&draft, "Synthetic comment body\n").unwrap();
        let path = draft.to_str().unwrap();
        let digest = questions::draft_digest(path).unwrap();
        let mut store = Sqlite::open(&db).unwrap();
        let send = store
            .import_question(
                &serde_json::from_value(serde_json::json!({"kind": "send",
                    "title": "Post?", "body": "b", "destination": "example.invalid/pr/1",
                    "draft_path": path, "draft_sha256": digest}))
                .unwrap(),
                questions::now(),
            )
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        desk.select(NEXT);
        // Not drawn yet: nothing has been shown, so y does not approve.
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, send), (None, None));
        let screen = view(&mut desk, 120, 40).concat();
        assert!(screen.contains("Synthetic comment body"), "{screen}");
        assert_eq!(desk.shown_draft, Some((send, digest)));
        // The draft changed after it was shown: y refuses.
        std::fs::write(&draft, "Changed after review\n").unwrap();
        press(&mut desk, 'y');
        assert!(desk.status.contains("変わりました"), "{}", desk.status);
        assert_eq!(kept_answer(&db, send), (None, None));
        std::fs::write(&draft, "Synthetic comment body\n").unwrap();
        view(&mut desk, 120, 40);
        press(&mut desk, 'y');
        assert_eq!(kept_answer(&db, send).0, Some(1));
    }

    #[test]
    fn an_approval_takes_no_text_and_a_question_gone_elsewhere_frees_the_keys() {
        let mut store = Sqlite::demo().unwrap();
        let import = |store: &mut Sqlite, q: serde_json::Value| {
            store
                .import_question(&serde_json::from_value(q).unwrap(), questions::now())
                .unwrap()
        };
        let approval = import(
            &mut store,
            serde_json::json!({"kind": "approval", "title": "Short", "body": "b",
                "command": "synthetic-tool"}),
        );
        let other = import(
            &mut store,
            serde_json::json!({"kind": "worker", "title": "Later", "body": "b",
                "choices": [{"id": 1, "label": "A", "recommended": true}]}),
        );
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.questions = desk.store.questions(questions::now()).unwrap();
        desk.select(NEXT);
        assert_eq!(desk.focused().unwrap().id, approval);
        press(&mut desk, 'o');
        assert_eq!(desk.mode, Mode::Desk);
        assert!(
            desk.status.contains("文で答えられません"),
            "{}",
            desk.status
        );
        // Answered from elsewhere: the focus goes back to the tasks, not to
        // the next question, so a key meant for this one answers nothing.
        desk.store
            .answer(approval, questions::Answer::Choice(2), questions::now())
            .unwrap();
        desk.tick(Instant::now());
        assert!(desk.focused().is_none());
        assert!(desk.questions.iter().any(|q| q.id == other));
    }

    #[test]
    fn waiting_for_leaves_out_what_the_agents_pane_holds() {
        let mut store = Sqlite::demo().unwrap();
        let person = store
            .create(&store::NewItem {
                title: "Synthetic reply from a person",
                box_id: Some("waiting"),
                meta: vec![(planning::PlanField::Who, "synthetic-person".into())],
                actor: "user",
                ..Default::default()
            })
            .unwrap();
        let bound = store
            .create(&store::NewItem {
                title: "Synthetic worker item",
                box_id: Some("waiting"),
                assignee: Some("agent"),
                actor: "user",
                ..Default::default()
            })
            .unwrap();
        let bound = store
            .instruct(bound.id, bound.revision, "worker: impl-synthetic", "user")
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        let waiting = |desk: &Desk| -> Vec<i64> {
            desk.entries[WAITING].iter().map(|item| item.id).collect()
        };
        // Each open item shows in the pane or under Waiting For, not both.
        let split = |desk: &Desk| {
            let sessions = match &desk.agent_list {
                Some(Ok(list)) => Some(list.as_slice()),
                _ => None,
            };
            for item in &desk.open {
                if agent_pane::holds(item, sessions) {
                    assert!(!waiting(desk).contains(&item.id), "#{}", item.id);
                }
            }
        };
        split(&desk);
        // A worker that is not running holds nothing yet.
        assert!(waiting(&desk).contains(&person.id));
        assert!(waiting(&desk).contains(&bound.id));

        let running = |running: bool| {
            Some(Ok(vec![agent_pane::Session {
                name: "impl-synthetic".into(),
                running,
                ..Default::default()
            }]))
        };
        desk.agent_list = running(true);
        desk.reload().unwrap();
        split(&desk);
        assert!(waiting(&desk).contains(&person.id));
        assert!(!waiting(&desk).contains(&bound.id));
        let rows = agent_pane::rows(
            &desk.open,
            Some(&[agent_pane::Session {
                name: "impl-synthetic".into(),
                running: true,
                ..Default::default()
            }]),
            false,
        );
        assert!(rows.iter().any(|r| r.item == Some(bound.id)));

        desk.agent_list = running(false);
        desk.reload().unwrap();
        split(&desk);
        assert!(waiting(&desk).contains(&bound.id));
    }

    #[test]
    fn a_reply_leaves_next_actions_and_its_worker_shows_in_the_agents_pane() {
        let mut store = Sqlite::demo().unwrap();
        let item = store.add_with_body("Synthetic ask", "", "user").unwrap();
        let item = store
            .move_to(item.id, item.revision, "next", "user")
            .unwrap();
        let item = store
            .instruct(
                item.id,
                item.revision,
                "worker: impl-synthetic",
                "orchestrator",
            )
            .unwrap();
        let mut desk = Desk::new(Box::new(store), false).unwrap();
        desk.agent_watch = Some(agent_pane::Watch::for_test());
        let pane = |desk: &mut Desk| -> String {
            let height = view(desk, 160, 60).len();
            let rect = desk.hits.agents;
            view_text(desk, 160, height as u16)[usize::from(rect.y)..usize::from(rect.bottom())]
                .join("\n")
        };
        assert!(pane(&mut desk).contains("動いているエージェントはいません"));

        desk.select(NEXT);
        desk.focus_item(item.id);
        assert_eq!(desk.picked().unwrap().id, item.id);
        desk.key(KeyEvent::from(KeyCode::Enter));
        for ch in "Go ahead".chars() {
            press(&mut desk, ch);
        }
        desk.key(KeyEvent::from(KeyCode::Enter));
        // Answered: gone from Next Actions, and held by the worker in the
        // Agents pane, not under Waiting For.
        assert!(!desk.entries[NEXT].iter().any(|it| it.id == item.id));
        assert!(!desk.entries[WAITING].iter().any(|it| it.id == item.id));
        let text = pane(&mut desk);
        assert!(
            text.contains(&format!("◌ impl-synthetic #{}", item.id))
                && text.contains(" · 窓口の届け待ち · Synthetic ask"),
            "{text}"
        );

        let through = desk.store.conversation(item.id).unwrap().last().unwrap().id;
        desk.store
            .deliver(item.id, through, "impl-synthetic")
            .unwrap();
        desk.reload().unwrap();
        let text = pane(&mut desk);
        assert!(
            text.contains(&format!("impl-synthetic #{}", item.id)) && text.contains(" · 届けて"),
            "{text}"
        );
        assert!(text.contains("1 件動作中"), "{text}");

        // The session list adds the step the worker is on.
        desk.agent_list = Some(Ok(vec![
            agent_pane::Session {
                name: agent_pane::ORCHESTRATOR.into(),
                running: true,
                busy: true,
                ..Default::default()
            },
            agent_pane::Session {
                name: "impl-synthetic".into(),
                running: true,
                busy: true,
                step: Some("Synthetic step".into()),
                done: 1,
                total: 2,
                ..Default::default()
            },
        ]));
        let text = pane(&mut desk);
        assert!(
            text.contains(" · Synthetic step（1/2） · Synthetic ask"),
            "{text}"
        );
        // The goal of the worker's task list says what it was given to do.
        if let Some(Ok(list)) = desk.agent_list.as_mut() {
            list[1].goal = Some("Synthetic goal".into());
        }
        let text = pane(&mut desk);
        assert!(
            text.contains(" · Synthetic step（1/2） · Synthetic goal"),
            "{text}"
        );
        if let Some(Ok(list)) = desk.agent_list.as_mut() {
            list[1].goal = None;
        }
        // Short of room, each agent takes one line, and the idle orchestrator goes last.
        let rows = view_text(&mut desk, 160, 30);
        let rect = desk.hits.agents;
        let text = rows[usize::from(rect.y)..usize::from(rect.bottom())].join("\n");
        assert!(
            text.contains(&format!(
                "impl-synthetic #{} · Synthetic step（1/2） · Synthetic ask",
                item.id
            )),
            "{text}"
        );
        assert!(!text.contains("窓口"), "{text}");

        // A click on the worker's row picks it, a second one opens its item.
        desk.select(INBOX);
        let screen = view(&mut desk, 160, 40);
        click(&mut desk, locate(&screen, "impl-synthetic"));
        assert!(desk.picked_agent().is_some_and(|r| r.item == Some(item.id)));
        assert!(desk.picked().is_none());
        let screen = view(&mut desk, 160, 40);
        click(&mut desk, locate(&screen, "impl-synthetic"));
        assert_eq!(desk.selected_box, WAITING);
        assert_eq!(desk.picked().unwrap().id, item.id);
        // It stays there while selected, and leaves once the selection moves.
        desk.tick(Instant::now());
        assert_eq!(desk.picked().unwrap().id, item.id);
        desk.select(INBOX);
        desk.tick(Instant::now());
        assert!(!desk.entries[WAITING].iter().any(|it| it.id == item.id));

        // A failed list keeps the store's rows and says so.
        desk.agent_watch = Some(agent_pane::Watch::for_test());
        desk.agent_list = Some(Err("synthetic failure".into()));
        let text = pane(&mut desk);
        assert!(text.contains("一覧を読めません"), "{text}");
        assert!(text.contains("impl-synthetic"), "{text}");
    }
}
