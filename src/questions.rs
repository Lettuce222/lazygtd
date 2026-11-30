//! Local question queue. Answering records a decision only; it never executes a tool.
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA: &str = "
CREATE TABLE local_question (
    id INTEGER PRIMARY KEY,
    item_id INTEGER REFERENCES item(id),
    kind TEXT NOT NULL CHECK(kind IN ('desk','approval','permission','worker')),
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    choices TEXT NOT NULL CHECK(json_valid(choices)),
    hidden INTEGER NOT NULL CHECK(hidden IN (0,1)),
    created_at INTEGER NOT NULL CHECK(created_at >= 0),
    deadline INTEGER,
    answer_option INTEGER CHECK(answer_option BETWEEN 1 AND 9),
    answer_text TEXT,
    answered_at INTEGER,
    CHECK((kind='permission' AND deadline IS NOT NULL AND deadline > created_at)
          OR (kind <> 'permission' AND deadline IS NULL)),
    CHECK((answered_at IS NULL AND answer_option IS NULL AND answer_text IS NULL)
       OR (answered_at IS NOT NULL AND (answer_option IS NOT NULL OR answer_text IS NOT NULL))),
    CHECK(answered_at IS NULL OR (answered_at >= created_at AND
                                  (deadline IS NULL OR answered_at < deadline)))
) STRICT;
CREATE INDEX local_question_pending ON local_question(hidden,deadline,id)
    WHERE answered_at IS NULL;
";

/// v9: a question may name the run that asked it, so the answer can go back.
/// An answer to a desk or worker question with a run is delivered by
/// resuming that run's session: `delivery` is pending, sent or failed.
pub const V9: &str = "
ALTER TABLE local_question ADD COLUMN run_id INTEGER REFERENCES agent_run(id);
ALTER TABLE local_question ADD COLUMN delivery TEXT CHECK(delivery IN ('pending','sent','failed'));
ALTER TABLE local_question ADD COLUMN delivery_note TEXT;
ALTER TABLE local_question ADD COLUMN delivery_run INTEGER REFERENCES agent_run(id);
";

/// v10: send-confirmation questions, the command and draft an approval is
/// about, and what `on_approval` returned. The kind CHECK changes, so the
/// table is rebuilt.
pub const V10: &str = "
CREATE TABLE local_question_v10 (
    id INTEGER PRIMARY KEY,
    item_id INTEGER REFERENCES item(id),
    kind TEXT NOT NULL CHECK(kind IN ('desk','approval','permission','worker','send')),
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    choices TEXT NOT NULL CHECK(json_valid(choices)),
    hidden INTEGER NOT NULL CHECK(hidden IN (0,1)),
    created_at INTEGER NOT NULL CHECK(created_at >= 0),
    deadline INTEGER,
    answer_option INTEGER CHECK(answer_option BETWEEN 1 AND 9),
    answer_text TEXT,
    answered_at INTEGER,
    run_id INTEGER REFERENCES agent_run(id),
    delivery TEXT CHECK(delivery IN ('pending','sent','failed')),
    delivery_note TEXT,
    delivery_run INTEGER REFERENCES agent_run(id),
    command TEXT,
    draft_path TEXT,
    draft_sha256 TEXT,
    destination TEXT,
    hook_status INTEGER,
    hook_note TEXT,
    CHECK((kind='permission' AND deadline IS NOT NULL AND deadline > created_at)
          OR (kind <> 'permission' AND deadline IS NULL)),
    CHECK((answered_at IS NULL AND answer_option IS NULL AND answer_text IS NULL)
       OR (answered_at IS NOT NULL AND (answer_option IS NOT NULL OR answer_text IS NOT NULL))),
    CHECK(answered_at IS NULL OR (answered_at >= created_at AND
                                  (deadline IS NULL OR answered_at < deadline))),
    CHECK((kind='send') = (destination IS NOT NULL AND draft_path IS NOT NULL AND draft_sha256 IS NOT NULL)),
    CHECK(kind IN ('approval','send') OR (command IS NULL AND draft_path IS NULL))
) STRICT;
INSERT INTO local_question_v10(id,item_id,kind,title,body,choices,hidden,created_at,deadline,
    answer_option,answer_text,answered_at,run_id,delivery,delivery_note,delivery_run)
SELECT id,item_id,kind,title,body,choices,hidden,created_at,deadline,
    answer_option,answer_text,answered_at,run_id,delivery,delivery_note,delivery_run FROM local_question;
DROP TABLE local_question;
ALTER TABLE local_question_v10 RENAME TO local_question;
CREATE INDEX local_question_pending ON local_question(hidden,deadline,id)
    WHERE answered_at IS NULL;
";

/// v14: what an approval or send hands to `on_approval` besides the command
/// and the draft (an MCP tool and its arguments, who runs it). lazygtd does
/// not interpret it; the TUI shows it in full and passes it through.
pub const V14: &str = "
ALTER TABLE local_question ADD COLUMN action TEXT
    CHECK(action IS NULL OR (kind IN ('approval','send') AND json_valid(action)
                             AND json_type(action)='object'));
";

/// The largest `action` accepted, as compact JSON.
pub const ACTION_MAX: usize = 16_384;

/// The mark at the head of every delivered answer.
pub const ANSWER_MARK: &str = "lazygtd からの答えです（承認ではありません）";

/// Where an answer to a run's question stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Delivery {
    pub question: i64,
    pub item_id: i64,
    pub run_id: i64,
    pub state: String,
    pub note: Option<String>,
    pub delivery_run: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Desk,
    Approval,
    Permission,
    Worker,
    /// Confirm an outbound draft before it is sent.
    Send,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Desk => "エージェントの問い",
            Self::Approval => "承認の問い",
            Self::Permission => "許可の確認",
            Self::Worker => "worker の問い",
            Self::Send => "送信の確認待ち",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Desk => "desk",
            Self::Approval => "approval",
            Self::Permission => "permission",
            Self::Worker => "worker",
            Self::Send => "send",
        }
    }

    fn from_key(key: &str) -> rusqlite::Result<Self> {
        match key {
            "desk" => Ok(Self::Desk),
            "approval" => Ok(Self::Approval),
            "permission" => Ok(Self::Permission),
            "worker" => Ok(Self::Worker),
            "send" => Ok(Self::Send),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: u8,
    pub label: String,
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    pub id: i64,
    pub item_id: Option<i64>,
    pub run_id: Option<i64>,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub choices: Vec<Choice>,
    pub created_at: i64,
    pub deadline: Option<i64>,
    /// The full command an approval or send is about.
    pub command: Option<String>,
    /// The draft an approval or send is about (absolute path).
    pub draft_path: Option<String>,
    /// For kind send: the sha256 the draft must still have.
    pub draft_sha256: Option<String>,
    /// For kind send: where the draft goes.
    pub destination: Option<String>,
    /// Approval or send: the object passed to `on_approval` unchanged.
    pub action: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer<'a> {
    Choice(u8),
    Text(&'a str),
    Reason(&'a str),
}

#[derive(Debug)]
pub enum Error {
    Unavailable,
    Expired,
    Answered,
    Invalid(&'static str),
    Sql(rusqlite::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("問いは表示・回答できません"),
            Self::Expired => f.write_str("許可の回答期限を過ぎています"),
            Self::Answered => f.write_str("この問いにはすでに回答があります"),
            Self::Invalid(message) => f.write_str(message),
            Self::Sql(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

fn choice(id: u8, label: &str, recommended: bool) -> Choice {
    Choice {
        id,
        label: label.into(),
        recommended,
    }
}

fn fixed_choices(kind: Kind) -> Option<Vec<Choice>> {
    match kind {
        Kind::Approval => Some(vec![
            choice(1, "承認する", false),
            choice(2, "見送る", false),
        ]),
        Kind::Send => Some(vec![
            choice(1, "送る（承認）", false),
            choice(2, "見送る", false),
        ]),
        Kind::Permission => Some(vec![
            choice(1, "許可する", false),
            choice(2, "拒否", false),
            choice(3, "理由を書く", false),
            choice(4, "ターミナルで決める（引継ぎを記録）", false),
        ]),
        _ => None,
    }
}

/// What an approval or send question carries besides its text.
#[derive(Default)]
struct Extra<'a> {
    command: Option<&'a str>,
    draft_path: Option<&'a str>,
    draft_sha256: Option<&'a str>,
    destination: Option<&'a str>,
    action: Option<String>,
    /// Seconds a permission question stays open (180 at most).
    ttl: Option<i64>,
}

struct Draft<'a> {
    item_id: Option<i64>,
    run_id: Option<i64>,
    extra: Extra<'a>,
    kind: Kind,
    title: &'a str,
    body: &'a str,
    choices: &'a [Choice],
    hidden: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportQuestion {
    pub item_id: Option<i64>,
    /// The running run that asks; it must belong to `item_id`.
    pub run_id: Option<i64>,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub hidden: bool,
    /// Approval or send: the full command to run if approved.
    pub command: Option<String>,
    /// Approval or send: the absolute path of the draft to send.
    pub draft_path: Option<String>,
    /// Send: the sha256 (lowercase hex) of the draft as registered.
    pub draft_sha256: Option<String>,
    /// Send: where the draft goes (a PR, a channel, an address).
    pub destination: Option<String>,
    /// Approval or send: a JSON object for `on_approval` (an MCP tool and its
    /// arguments, who runs it). Shown in full, never interpreted.
    pub action: Option<serde_json::Value>,
}

pub fn register(c: &Connection, new: &ImportQuestion, now: i64) -> Result<i64> {
    register_with_ttl(c, new, now, None)
}

/// Register a question; a permission question closes after `ttl` seconds.
pub fn register_with_ttl(
    c: &Connection,
    new: &ImportQuestion,
    now: i64,
    ttl: Option<i64>,
) -> Result<i64> {
    if !matches!(new.kind, Kind::Approval | Kind::Send)
        && (new.command.is_some() || new.draft_path.is_some())
    {
        return Err(Error::Invalid(
            "command と draft_path は承認と送信の確認の問いだけです",
        ));
    }
    if !matches!(new.kind, Kind::Approval | Kind::Send)
        && (new.draft_sha256.is_some() || new.action.is_some())
    {
        return Err(Error::Invalid(
            "draft_sha256 と action は承認と送信の確認の問いだけです",
        ));
    }
    if new.kind != Kind::Send && new.destination.is_some() {
        return Err(Error::Invalid("destination は送信の確認の問いだけです"));
    }
    let action = match &new.action {
        None => None,
        Some(value @ serde_json::Value::Object(_)) => {
            let text = serde_json::to_string(value)
                .map_err(|_| Error::Invalid("action を保存できません"))?;
            if text.len() > ACTION_MAX {
                return Err(Error::Invalid("action は 16 KiB までです"));
            }
            Some(text)
        }
        Some(_) => return Err(Error::Invalid("action は JSON の object です")),
    };
    if new
        .command
        .as_deref()
        .is_some_and(|c| !safe_text(c, 16_384, true))
        || new
            .destination
            .as_deref()
            .is_some_and(|d| !safe_text(d, 512, false))
    {
        return Err(Error::Invalid("command または destination が不正です"));
    }
    if let Some(path) = &new.draft_path {
        // Whatever is approved with a draft is approved for these exact bytes.
        let digest = draft_digest(path)?;
        let registered = new
            .draft_sha256
            .as_deref()
            .ok_or(Error::Invalid("下書きには draft_sha256 が要ります"))?;
        if registered != digest {
            return Err(Error::Invalid("draft_sha256 が下書きの中身と合いません"));
        }
    } else if new.draft_sha256.is_some() {
        return Err(Error::Invalid("draft_sha256 には draft_path が要ります"));
    }
    if new.kind == Kind::Send && (new.destination.is_none() || new.draft_path.is_none()) {
        return Err(Error::Invalid(
            "送信の確認には destination と draft_path が要ります",
        ));
    }
    if let Some(run) = new.run_id {
        let item = new
            .item_id
            .ok_or(Error::Invalid("run_id には item_id が要ります"))?;
        crate::store::require_running(c, item, run)
            .map_err(|_| Error::Invalid("run_id がこの項目の動いている実行ではありません"))?;
    }
    insert(
        c,
        Draft {
            item_id: new.item_id,
            run_id: new.run_id,
            extra: Extra {
                command: new.command.as_deref(),
                draft_path: new.draft_path.as_deref(),
                draft_sha256: new.draft_sha256.as_deref(),
                destination: new.destination.as_deref(),
                action,
                ttl,
            },
            kind: new.kind,
            title: &new.title,
            body: &new.body,
            choices: &new.choices,
            hidden: new.hidden,
        },
        now,
    )
}

fn safe_text(value: &str, max: usize, multiline: bool) -> bool {
    !value.trim().is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|c| !c.is_control() || (multiline && matches!(c, '\n' | '\t')))
}

fn insert(c: &Connection, draft: Draft<'_>, now: i64) -> Result<i64> {
    let Draft {
        item_id,
        run_id,
        extra,
        kind,
        title,
        body,
        choices,
        hidden,
    } = draft;
    let choices = fixed_choices(kind).unwrap_or_else(|| choices.to_vec());
    if !safe_text(title, 512, false)
        || !safe_text(body, 16_384, true)
        || choices.len() > 8
        || choices.iter().filter(|choice| choice.recommended).count() > 1
        || choices.iter().enumerate().any(|(index, choice)| {
            usize::from(choice.id) != index + 1 || !safe_text(&choice.label, 256, false)
        })
    {
        return Err(Error::Invalid("問いの本文または選択肢が不正です"));
    }
    let deadline = if kind == Kind::Permission {
        let ttl = extra.ttl.unwrap_or(180);
        if !(1..=180).contains(&ttl) {
            return Err(Error::Invalid("回答期限は 1〜180 秒です"));
        }
        Some(
            now.checked_add(ttl)
                .ok_or(Error::Invalid("回答期限が不正です"))?,
        )
    } else {
        None
    };
    let choices =
        serde_json::to_string(&choices).map_err(|_| Error::Invalid("選択肢を保存できません"))?;
    c.execute(
        "INSERT INTO local_question(item_id,kind,title,body,choices,hidden,created_at,deadline,run_id,
             command,draft_path,draft_sha256,destination,action)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        params![
            item_id,
            kind.key(),
            title,
            body,
            choices,
            hidden,
            now,
            deadline,
            run_id,
            extra.command,
            extra.draft_path,
            extra.draft_sha256,
            extra.destination,
            extra.action
        ],
    )?;
    Ok(c.last_insert_rowid())
}

pub fn list(c: &Connection, now: i64) -> Result<Vec<Question>> {
    let mut statement = c.prepare(
        "SELECT id,item_id,kind,title,body,choices,created_at,deadline,run_id,
             command,draft_path,draft_sha256,destination,action
         FROM local_question WHERE hidden=0 AND answered_at IS NULL
         AND (deadline IS NULL OR deadline>?1)
         ORDER BY deadline IS NULL, deadline, id",
    )?;
    let rows = statement.query_map([now], |row| {
        let kind = Kind::from_key(&row.get::<_, String>(2)?)?;
        let choices = if let Some(fixed) = fixed_choices(kind) {
            fixed
        } else {
            let json: String = row.get(5)?;
            serde_json::from_str(&json).map_err(|_| rusqlite::Error::InvalidQuery)?
        };
        Ok(Question {
            id: row.get(0)?,
            item_id: row.get(1)?,
            run_id: row.get(8)?,
            kind,
            title: row.get(3)?,
            body: row.get(4)?,
            choices,
            created_at: row.get(6)?,
            deadline: row.get(7)?,
            command: row.get(9)?,
            draft_path: row.get(10)?,
            draft_sha256: row.get(11)?,
            destination: row.get(12)?,
            action: row
                .get::<_, Option<String>>(13)?
                .map(|text| serde_json::from_str(&text))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn answer(c: &Connection, id: i64, response: Answer<'_>, now: i64) -> Result<()> {
    let (kind, options, created, deadline, answered) = c
        .query_row(
            "SELECT kind,choices,created_at,deadline,answered_at FROM local_question WHERE id=?1 AND hidden=0",
            [id],
            |row| Ok((
                Kind::from_key(&row.get::<_, String>(0)?)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            )),
        )
        .optional()?
        .ok_or(Error::Unavailable)?;
    if answered.is_some() {
        return Err(Error::Answered);
    }
    if deadline.is_some_and(|deadline| now >= deadline) {
        return Err(Error::Expired);
    }
    if now < created {
        return Err(Error::Invalid("回答時刻が問いより前です"));
    }
    let options = match fixed_choices(kind) {
        Some(options) => options,
        None => serde_json::from_str(&options).map_err(|_| Error::Invalid("選択肢を読めません"))?,
    };
    let (option, note) = match response {
        Answer::Choice(3) if kind == Kind::Permission => {
            return Err(Error::Invalid("理由を入力してください"));
        }
        Answer::Choice(code) if options.iter().any(|option| option.id == code) => {
            (Some(code), None)
        }
        Answer::Text(text)
            if matches!(kind, Kind::Desk | Kind::Worker | Kind::Send)
                && safe_text(text, 16_000, true) =>
        {
            (None, Some(text.trim()))
        }
        Answer::Reason(text) if kind == Kind::Permission && safe_text(text, 16_000, true) => {
            (Some(3), Some(text.trim()))
        }
        _ => return Err(Error::Invalid("この問いにはその方法で回答できません")),
    };
    let updated = c.execute(
        "UPDATE local_question SET answer_option=?1,answer_text=?2,answered_at=?3,
             delivery=CASE WHEN run_id IS NOT NULL AND (kind IN ('desk','worker')
                 OR (kind='send' AND ?2 IS NOT NULL)) THEN 'pending' END
         WHERE id=?4 AND hidden=0 AND answered_at IS NULL
         AND (deadline IS NULL OR deadline>?3)",
        params![option, note, now, id],
    )?;
    if updated != 1 {
        return Err(Error::Answered);
    }
    Ok(())
}

const DELIVERY: &str = "SELECT id,item_id,run_id,delivery,delivery_note,delivery_run
    FROM local_question WHERE delivery IS NOT NULL";

fn delivery_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Delivery> {
    Ok(Delivery {
        question: row.get(0)?,
        item_id: row.get(1)?,
        run_id: row.get(2)?,
        state: row.get(3)?,
        note: row.get(4)?,
        delivery_run: row.get(5)?,
    })
}

pub fn delivery(c: &Connection, question: i64) -> Result<Option<Delivery>> {
    Ok(
        c.query_row(&format!("{DELIVERY} AND id=?1"), [question], delivery_row)
            .optional()?,
    )
}

pub fn deliveries(c: &Connection, item: i64) -> Result<Vec<Delivery>> {
    let mut statement = c.prepare(&format!("{DELIVERY} AND item_id=?1 ORDER BY id"))?;
    Ok(statement
        .query_map([item], delivery_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Pending answers whose run stopped and whose item has no running run.
pub fn ready(c: &Connection) -> Result<Vec<i64>> {
    let mut statement = c.prepare(
        "SELECT q.id FROM local_question q WHERE q.delivery='pending' AND q.delivery_run IS NULL
         AND NOT EXISTS(SELECT 1 FROM agent_run r WHERE r.item_id=q.item_id AND r.state='running')
         ORDER BY q.id",
    )?;
    Ok(statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The text sent to the agent: the mark, then the chosen option or the text.
pub fn answer_message(c: &Connection, question: i64) -> Result<String> {
    let (kind, title, choices, option, text): (String, String, String, Option<u8>, Option<String>) =
        c.query_row(
            "SELECT kind,title,choices,answer_option,answer_text FROM local_question
             WHERE id=?1 AND answered_at IS NOT NULL",
            [question],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?
        .ok_or(Error::Unavailable)?;
    // A send question's chosen option goes to on_approval, never to the agent.
    if !(matches!(kind.as_str(), "desk" | "worker") || (kind == "send" && text.is_some())) {
        return Err(Error::Invalid(
            "承認と許可の問いの答えは、エージェントに送りません",
        ));
    }
    let answer = match (option, text) {
        (_, Some(text)) if kind == "send" => format!("下書きの直しを頼みます: {text}"),
        (_, Some(text)) => text,
        (Some(option), None) => {
            let choices: Vec<Choice> =
                serde_json::from_str(&choices).map_err(|_| Error::Invalid("選択肢を読めません"))?;
            let label = choices
                .iter()
                .find(|choice| choice.id == option)
                .map(|choice| choice.label.as_str())
                .ok_or(Error::Invalid("選んだ選択肢がありません"))?;
            format!("{option}. {label}")
        }
        (None, None) => return Err(Error::Unavailable),
    };
    Ok(format!("{ANSWER_MARK}\n\n問い: {title}\n答え: {answer}"))
}

/// The sha256 (lowercase hex) of a draft file: an absolute path to a regular
/// file of at most 1 MiB.
/// Whether this answer approves: only the TUI may give it, because only the
/// TUI shows the whole question and calls `on_approval`.
pub fn approves(kind: Kind, answer: Answer<'_>) -> bool {
    matches!(kind, Kind::Approval | Kind::Send) && answer == Answer::Choice(1)
}

/// The kind of an open question, if there is one with this id.
pub fn kind_of(c: &Connection, id: i64) -> Result<Option<Kind>> {
    Ok(c.query_row(
        "SELECT kind FROM local_question WHERE id=?1 AND hidden=0",
        [id],
        |row| Kind::from_key(&row.get::<_, String>(0)?),
    )
    .optional()?)
}

pub fn draft_digest(path: &str) -> Result<String> {
    Ok(read_draft(path)?.1)
}

/// The draft's text and sha256, read once so the two always match.
pub fn read_draft(path: &str) -> Result<(String, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let path = std::path::Path::new(path);
    if !path.is_absolute() || !safe_text(&path.to_string_lossy(), 4096, false) {
        return Err(Error::Invalid("draft_path は絶対パスです"));
    }
    let metadata =
        std::fs::symlink_metadata(path).map_err(|_| Error::Invalid("下書きを読めません"))?;
    if !metadata.is_file() {
        return Err(Error::Invalid(
            "下書きは普通のファイルです（symlink は不可）",
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(1_048_577).read_to_end(&mut bytes))
        .map_err(|_| Error::Invalid("下書きを読めません"))?;
    if bytes.len() > 1_048_576 {
        return Err(Error::Invalid("下書きは 1 MiB までです"));
    }
    let digest = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let text = String::from_utf8(bytes).map_err(|_| Error::Invalid("下書きは UTF-8 の文です"))?;
    Ok((text, digest))
}

/// What `on_approval` returned for an answered approval or send question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookResult {
    pub question: i64,
    pub kind: Kind,
    pub title: String,
    pub status: Option<i64>,
    pub note: Option<String>,
}

pub fn set_hook_result(
    c: &Connection,
    question: i64,
    status: Option<i64>,
    note: &str,
) -> Result<()> {
    c.execute(
        "UPDATE local_question SET hook_status=?2,hook_note=?3
         WHERE id=?1 AND kind IN ('approval','send')",
        params![question, status, note],
    )?;
    Ok(())
}

pub fn hook_results(c: &Connection, item: i64) -> Result<Vec<HookResult>> {
    let mut statement = c.prepare(
        "SELECT id,kind,title,hook_status,hook_note FROM local_question
         WHERE item_id=?1 AND hook_note IS NOT NULL AND hidden=0 ORDER BY id",
    )?;
    Ok(statement
        .query_map([item], |row| {
            Ok(HookResult {
                question: row.get(0)?,
                kind: Kind::from_key(&row.get::<_, String>(1)?)?,
                title: row.get(2)?,
                status: row.get(3)?,
                note: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The answer of a question: the option and the text, once answered.
pub fn answer_of(c: &Connection, question: i64) -> Result<Option<(Option<u8>, Option<String>)>> {
    Ok(c.query_row(
        "SELECT answer_option,answer_text FROM local_question WHERE id=?1 AND answered_at IS NOT NULL",
        [question],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?)
}

pub fn set_delivery(
    c: &Connection,
    question: i64,
    state: &str,
    note: Option<&str>,
    run: Option<i64>,
) -> Result<()> {
    c.execute(
        "UPDATE local_question SET delivery=?2,delivery_note=?3,delivery_run=?4
         WHERE id=?1 AND delivery IS NOT NULL",
        params![question, state, note, run],
    )?;
    Ok(())
}

pub fn seed_demo(c: &Connection, now: i64) -> Result<()> {
    let desk_choices = [
        choice(1, "概要を先に読む", true),
        choice(2, "詳細から読む", false),
    ];
    let worker_choices = [
        choice(1, "色の比較を続ける", true),
        choice(2, "いったん保留", false),
    ];
    for (kind, title, body, choices) in [
        (
            Kind::Desk,
            "どちらから確認しますか？",
            "## デモの問い\n短い概要と、詳しいメモがあります。",
            desk_choices.as_slice(),
        ),
        (
            Kind::Approval,
            "下書きを送る設定にしますか？",
            "## 模擬の承認\n送信先はサンプルです。答えても外へ送信しません。",
            &[][..],
        ),
        (
            Kind::Permission,
            "比較用のコマンドを許可しますか？",
            "## 模擬の許可確認\nここでは判断の記録だけを行い、コマンドは実行しません。",
            &[][..],
        ),
        (
            Kind::Worker,
            "次にどの比較を進めますか？",
            "## worker のデモ\n違いが見やすい例を追加するか判断してください。",
            worker_choices.as_slice(),
        ),
    ] {
        insert(
            c,
            Draft {
                item_id: None,
                run_id: None,
                extra: Extra::default(),
                kind,
                title,
                body,
                choices,
                hidden: false,
            },
            now,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cx() -> Connection {
        let cx = Connection::open_in_memory().unwrap();
        cx.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; CREATE TABLE item(id INTEGER PRIMARY KEY);").unwrap();
        cx.execute_batch(
            "CREATE TABLE agent_run(id INTEGER PRIMARY KEY, item_id INTEGER, state TEXT);",
        )
        .unwrap();
        cx.execute_batch(SCHEMA).unwrap();
        cx.execute_batch(V9).unwrap();
        cx.execute_batch(V10).unwrap();
        cx.execute_batch(V14).unwrap();
        cx
    }

    #[test]
    fn demo_models_four_distinct_questions_and_strict_deadline() {
        let c = cx();
        seed_demo(&c, 10).unwrap();
        let all = list(&c, 10).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].kind, Kind::Permission);
        assert_eq!(all[0].deadline, Some(190));
        assert_eq!(
            all[0].choices.iter().map(|x| x.id).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(all[1].kind, Kind::Desk);
        assert!(all[1].choices[0].recommended);
        assert!(matches!(
            answer(&c, all[0].id, Answer::Choice(1), 190),
            Err(Error::Expired)
        ));
        assert_eq!(list(&c, 190).unwrap().len(), 3);
        answer(&c, all[0].id, Answer::Choice(2), 189).unwrap();
        assert!(matches!(
            answer(&c, all[0].id, Answer::Choice(1), 189),
            Err(Error::Answered)
        ));
        let saved: i64 = c
            .query_row(
                "SELECT answer_option FROM local_question WHERE id=?1",
                [all[0].id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, 2);
    }

    #[test]
    fn plaintext_reply_cannot_authorize_or_answer_hidden_questions() {
        let c = cx();
        seed_demo(&c, 100).unwrap();
        let all = list(&c, 110).unwrap();
        let approval = all.iter().find(|q| q.kind == Kind::Approval).unwrap();
        let worker = all.iter().find(|q| q.kind == Kind::Worker).unwrap();
        assert!(matches!(
            answer(&c, approval.id, Answer::Text("許可"), 110),
            Err(Error::Invalid(_))
        ));
        answer(
            &c,
            worker.id,
            Answer::Text("この方針で。\n補足があります。"),
            110,
        )
        .unwrap();
        let hidden = insert(
            &c,
            Draft {
                item_id: None,
                run_id: None,
                extra: Extra::default(),
                kind: Kind::Approval,
                title: "非表示",
                body: "非表示",
                choices: &[],
                hidden: true,
            },
            100,
        )
        .unwrap();
        assert!(!list(&c, 110).unwrap().iter().any(|q| q.id == hidden));
        assert!(matches!(
            answer(&c, hidden, Answer::Choice(1), 110),
            Err(Error::Unavailable)
        ));
        assert!(list(&c, 110).unwrap().iter().any(|q| q.id == approval.id));
    }

    #[test]
    fn simultaneous_opposite_answers_have_exactly_one_winner() {
        use std::sync::{Arc, Barrier};
        use std::thread;
        use std::time::Duration;

        let path = std::env::temp_dir().join(format!(
            "lazygtd-question-race-{}.sqlite3",
            std::process::id()
        ));
        let cx = Connection::open(&path).unwrap();
        cx.execute_batch("CREATE TABLE item(id INTEGER PRIMARY KEY); CREATE TABLE agent_run(id INTEGER PRIMARY KEY);")
            .unwrap();
        cx.execute_batch(SCHEMA).unwrap();
        cx.execute_batch(V9).unwrap();
        cx.execute_batch(V10).unwrap();
        cx.execute_batch(V14).unwrap();
        seed_demo(&cx, 100).unwrap();
        let id = list(&cx, 110).unwrap()[0].id;
        let barrier = Arc::new(Barrier::new(2));
        let attempts = [1_u8, 2]
            .map(|code| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let connection = Connection::open(path).unwrap();
                    connection.busy_timeout(Duration::from_secs(3)).unwrap();
                    barrier.wait();
                    (code, answer(&connection, id, Answer::Choice(code), 110))
                })
            })
            .map(|handle| handle.join().unwrap());
        let winners: Vec<_> = attempts
            .iter()
            .filter(|(_, result)| result.is_ok())
            .collect();
        assert_eq!(winners.len(), 1);
        assert!(
            attempts
                .iter()
                .any(|(_, result)| matches!(result, Err(Error::Answered)))
        );
        let saved: u8 = cx
            .query_row(
                "SELECT answer_option FROM local_question WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved, winners[0].0);
        drop(cx);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reason_is_not_allow_and_requires_explicit_text() {
        let c = cx();
        seed_demo(&c, 100).unwrap();
        let permission = &list(&c, 110).unwrap()[0];
        assert!(matches!(
            answer(&c, permission.id, Answer::Choice(3), 110),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            answer(&c, permission.id, Answer::Reason("　"), 110),
            Err(Error::Invalid(_))
        ));
        answer(
            &c,
            permission.id,
            Answer::Reason("判断材料が足りません"),
            110,
        )
        .unwrap();
        let saved: (i64, String) = c
            .query_row(
                "SELECT answer_option,answer_text FROM local_question WHERE id=?1",
                [permission.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved, (3, "判断材料が足りません".into()));
    }

    #[test]
    fn answers_to_a_run_are_marked_and_only_desk_and_worker_are_delivered() {
        let c = cx();
        c.execute_batch("INSERT INTO item VALUES(1); INSERT INTO agent_run VALUES(5,1,'running');")
            .unwrap();
        let ask = |kind: Kind| {
            register(
                &c,
                &ImportQuestion {
                    item_id: Some(1),
                    run_id: Some(5),
                    kind,
                    title: "Synthetic question".into(),
                    body: "Synthetic body".into(),
                    choices: vec![choice(1, "Keep going", true)],
                    hidden: false,
                    command: None,
                    draft_path: None,
                    draft_sha256: None,
                    destination: None,
                    action: None,
                },
                10,
            )
            .unwrap()
        };
        let (worker, desk, approval) = (ask(Kind::Worker), ask(Kind::Desk), ask(Kind::Approval));
        answer(&c, worker, Answer::Choice(1), 11).unwrap();
        answer(&c, desk, Answer::Text("Use the second file"), 11).unwrap();
        answer(&c, approval, Answer::Choice(1), 11).unwrap();
        let message = answer_message(&c, worker).unwrap();
        assert!(message.starts_with(ANSWER_MARK));
        assert!(message.ends_with("答え: 1. Keep going"));
        assert!(
            answer_message(&c, desk)
                .unwrap()
                .ends_with("答え: Use the second file")
        );
        assert!(answer_message(&c, approval).is_err());
        assert!(delivery(&c, approval).unwrap().is_none());
        assert_eq!(
            deliveries(&c, 1)
                .unwrap()
                .iter()
                .map(|d| d.question)
                .collect::<Vec<_>>(),
            [worker, desk]
        );
        // The asking run is still running, so nothing is ready yet.
        assert!(ready(&c).unwrap().is_empty());
        c.execute("UPDATE agent_run SET state='review'", [])
            .unwrap();
        assert_eq!(ready(&c).unwrap(), [worker, desk]);
    }

    #[test]
    fn a_change_request_on_a_send_question_goes_back_to_its_run() {
        let c = cx();
        c.execute_batch("INSERT INTO item VALUES(1); INSERT INTO agent_run VALUES(5,1,'running');")
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        std::fs::write(&draft, "Synthetic draft").unwrap();
        let draft = draft.to_str().unwrap().to_owned();
        let digest = draft_digest(&draft).unwrap();
        let ask = || {
            register(
                &c,
                &ImportQuestion {
                    item_id: Some(1),
                    run_id: Some(5),
                    kind: Kind::Send,
                    title: "Post the synthetic comment?".into(),
                    body: "Synthetic".into(),
                    choices: vec![],
                    hidden: false,
                    command: None,
                    draft_path: Some(draft.clone()),
                    draft_sha256: Some(digest.clone()),
                    destination: Some("example.invalid/pr/1".into()),
                    action: None,
                },
                10,
            )
            .unwrap()
        };
        let (change, approve) = (ask(), ask());
        answer(&c, change, Answer::Text("Shorten the second paragraph"), 11).unwrap();
        answer(&c, approve, Answer::Choice(1), 11).unwrap();
        assert_eq!(delivery(&c, change).unwrap().unwrap().state, "pending");
        assert!(delivery(&c, approve).unwrap().is_none());
        let message = answer_message(&c, change).unwrap();
        assert!(message.starts_with(ANSWER_MARK));
        assert!(message.ends_with("下書きの直しを頼みます: Shorten the second paragraph"));
        assert!(answer_message(&c, approve).is_err());
    }

    fn import(kind: Kind, extra: serde_json::Value) -> ImportQuestion {
        let mut value =
            serde_json::json!({"kind": kind, "title": "Synthetic", "body": "Synthetic"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn action_is_an_object_kept_unchanged_only_on_approvals_and_sends() {
        let c = cx();
        let action = serde_json::json!({"type": "mcp", "tool": "mcp__x__send", "params": {"channel": "C1"}, "worker": null});
        let id = register(
            &c,
            &import(
                Kind::Approval,
                serde_json::json!({"command": "echo synthetic", "action": action}),
            ),
            10,
        )
        .unwrap();
        let listed = list(&c, 11).unwrap();
        assert_eq!(
            listed.iter().find(|q| q.id == id).unwrap().action,
            Some(action.clone())
        );
        for (kind, extra) in [
            (Kind::Desk, serde_json::json!({"action": {"type": "bash"}})),
            (
                Kind::Worker,
                serde_json::json!({"action": {"type": "bash"}}),
            ),
            (
                Kind::Approval,
                serde_json::json!({"action": ["not", "an", "object"]}),
            ),
            (Kind::Approval, serde_json::json!({"action": "text"})),
            (
                Kind::Approval,
                serde_json::json!({"action": {"pad": "x".repeat(ACTION_MAX)}}),
            ),
        ] {
            assert!(register(&c, &import(kind, extra), 10).is_err());
        }
        // The column refuses what the importer would, too.
        assert!(
            c.execute("UPDATE local_question SET action='[1]' WHERE id=?1", [id])
                .is_err()
        );
    }

    #[test]
    fn an_approval_with_a_draft_needs_its_digest() {
        let c = cx();
        let dir = tempfile::tempdir().unwrap();
        let draft = dir.path().join("draft.md");
        std::fs::write(&draft, "Synthetic draft").unwrap();
        let path = draft.to_str().unwrap();
        let digest = draft_digest(path).unwrap();
        assert!(
            register(
                &c,
                &import(Kind::Approval, serde_json::json!({"draft_path": path})),
                10
            )
            .is_err()
        );
        assert!(
            register(
                &c,
                &import(
                    Kind::Approval,
                    serde_json::json!({"draft_path": path, "draft_sha256": "0".repeat(64)})
                ),
                10
            )
            .is_err()
        );
        assert!(
            register(
                &c,
                &import(Kind::Approval, serde_json::json!({"draft_sha256": digest})),
                10
            )
            .is_err()
        );
        assert!(
            register(
                &c,
                &import(
                    Kind::Approval,
                    serde_json::json!({"draft_path": path, "draft_sha256": digest})
                ),
                10
            )
            .is_ok()
        );
        assert!(
            register(
                &c,
                &import(
                    Kind::Approval,
                    serde_json::json!({"destination": "example.invalid"})
                ),
                10
            )
            .is_err()
        );
    }

    #[test]
    fn only_choice_one_of_an_approval_or_send_approves() {
        assert!(approves(Kind::Approval, Answer::Choice(1)));
        assert!(approves(Kind::Send, Answer::Choice(1)));
        assert!(!approves(Kind::Send, Answer::Choice(2)));
        assert!(!approves(Kind::Send, Answer::Text("直して")));
        assert!(!approves(Kind::Worker, Answer::Choice(1)));
        assert!(!approves(Kind::Permission, Answer::Choice(1)));
    }
}
