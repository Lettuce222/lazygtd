//! One item can be the dispatcher: new inbox items are announced to its
//! conversation, and its agent sorts them with the CLI (`move`, `assign`,
//! `reply --as agent`). lazygtd only announces; it never moves items itself.
use rusqlite::{Connection, params};

use crate::store::{Item, Result};

pub const SCHEMA: &str = "
CREATE TABLE dispatch_seen (
    item_id INTEGER PRIMARY KEY REFERENCES item(id),
    dispatcher INTEGER NOT NULL REFERENCES item(id),
    seen_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
) STRICT;
";

/// Open inbox items that were never announced, oldest first, excluding the
/// dispatcher itself. At most 50 at a time.
pub fn unseen(c: &Connection, dispatcher: i64) -> Result<Vec<(i64, String)>> {
    let mut stmt = c.prepare(
        "SELECT id,title FROM item WHERE box_id='inbox' AND done=0 AND archived=0 AND id<>?
         AND id NOT IN (SELECT item_id FROM dispatch_seen) ORDER BY id LIMIT 50",
    )?;
    Ok(stmt
        .query_map([dispatcher], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn mark_seen(c: &Connection, dispatcher: i64, items: &[i64]) -> Result<()> {
    for item in items {
        c.execute(
            "INSERT OR IGNORE INTO dispatch_seen(item_id,dispatcher) VALUES(?,?)",
            params![item, dispatcher],
        )?;
    }
    Ok(())
}

/// The message queued on the dispatcher item.
pub fn message(items: &[(i64, String)]) -> String {
    let mut text = String::from("新しい inbox の項目:");
    for (id, title) in items {
        text.push_str(&format!("\n- #{id} {title}"));
    }
    text
}

pub fn check_dispatcher(item: &Item) -> Result<()> {
    if item.done || item.archived {
        return Err(crate::store::StoreError::Invalid(
            "the dispatcher item is closed; reopen it or change dispatcher_item",
        ));
    }
    Ok(())
}
