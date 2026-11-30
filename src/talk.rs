use rusqlite::{Connection, params};
use serde::Serialize;

pub const SCHEMA: &str = "
CREATE TABLE task_message(
 id INTEGER PRIMARY KEY,
 item_id INTEGER NOT NULL REFERENCES item(id),
 role TEXT NOT NULL CHECK(role IN ('user','agent')),
 body TEXT NOT NULL CHECK(length(body)>0),
 run_id INTEGER REFERENCES agent_run(id),
 read INTEGER NOT NULL CHECK(read IN (0,1)),
 written_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
) STRICT;
CREATE INDEX message_for_item ON task_message(item_id,id);
CREATE INDEX message_status ON task_message(item_id,role,run_id,read);
";

/// v13: a user message can be handed to an agent outside a lazygtd run (for
/// example a worker the orchestrator forwards it to). It then stops waiting
/// for the next run.
pub const V13: &str = "
ALTER TABLE task_message ADD COLUMN delivered_to TEXT
    CHECK(delivered_to IS NULL OR length(delivered_to) BETWEEN 1 AND 64);
ALTER TABLE task_message ADD COLUMN delivered_at TEXT;
";

#[derive(Debug, Serialize)]
pub struct Message {
    pub id: i64,
    pub role: String,
    pub body: String,
    pub run_id: Option<i64>,
    pub read: bool,
    pub written_at: String,
    /// Who the message was handed to outside a run, if anyone.
    pub delivered_to: Option<String>,
}

pub fn list(c: &Connection, id: i64) -> rusqlite::Result<Vec<Message>> {
    let mut stmt = c.prepare(
        "SELECT id,role,body,run_id,read,written_at,delivered_to FROM
      (SELECT * FROM task_message WHERE item_id=? ORDER BY id DESC LIMIT 40) ORDER BY id",
    )?;
    stmt.query_map([id], |r| {
        Ok(Message {
            id: r.get(0)?,
            role: r.get(1)?,
            body: r.get(2)?,
            run_id: r.get(3)?,
            read: r.get(4)?,
            written_at: r.get(5)?,
            delivered_to: r.get(6)?,
        })
    })?
    .collect()
}

pub fn user(c: &Connection, id: i64, text: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO task_message(item_id,role,body,read) VALUES(?,'user',?,1)",
        params![id, text],
    )?;
    Ok(())
}

pub fn agent(c: &Connection, id: i64, run: i64, text: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO task_message(item_id,role,body,run_id,read) VALUES(?,'agent',?,?,0)",
        params![id, text, run],
    )?;
    Ok(())
}

/// An agent's reply written outside a run, e.g. through the CLI. It is unread
/// so the task shows up for the user.
pub fn reply(c: &Connection, id: i64, text: &str) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO task_message(item_id,role,body,read) VALUES(?,'agent',?,0)",
        params![id, text],
    )?;
    Ok(())
}

pub fn claim(c: &Connection, id: i64, run: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE task_message SET run_id=? WHERE item_id=? AND role='user' AND run_id IS NULL
         AND delivered_to IS NULL",
        params![run, id],
    )?;
    Ok(())
}

/// Mark the user's waiting messages up to `through` as handed to `to`.
/// Returns how many were marked.
pub fn deliver(c: &Connection, id: i64, through: i64, to: &str) -> rusqlite::Result<usize> {
    c.execute(
        "UPDATE task_message SET delivered_to=?,delivered_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE item_id=? AND id<=? AND role='user' AND run_id IS NULL AND delivered_to IS NULL",
        params![to, id, through],
    )
}

pub fn mark_read(c: &Connection, id: i64, through: i64) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE task_message SET read=1 WHERE item_id=? AND id<=? AND role='agent' AND read=0",
        params![id, through],
    )?;
    Ok(())
}
