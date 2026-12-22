//! Background reservations are shared across providers. Only Claude runs
//! need polling. A detached Codex worker records its own completion.
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::store::{Result, StoreError};

pub const SCHEMA: &str = "
CREATE TABLE agent_background (
    run_id INTEGER PRIMARY KEY REFERENCES agent_run(id),
    name TEXT NOT NULL UNIQUE,
    handle TEXT,
    cleaned INTEGER NOT NULL DEFAULT 0 CHECK(cleaned IN (0,1))
) STRICT;
";

/// v12: the session UUID seen in the CLI's list while the run is running,
/// so its task list can be read before the run ends.
pub const V12: &str = "ALTER TABLE agent_background ADD COLUMN session TEXT;";

pub fn set_session(c: &Connection, run: i64, session: &str) -> Result<()> {
    if !crate::sessions::valid_id(session) {
        return Err(StoreError::Invalid("invalid native session"));
    }
    c.execute(
        "UPDATE agent_background SET session=? WHERE run_id=?",
        params![session, run],
    )?;
    Ok(())
}

/// Claude handles identify a session for attach/logs/rm. A Codex handle
/// identifies the detached lazygtd worker that owns this reservation.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Run {
    pub provider: String,
    pub run_id: i64,
    pub item_id: i64,
    pub name: String,
    pub handle: Option<String>,
    pub running: bool,
    pub cleaned: bool,
}

/// The session name lazygtd gives a background run, so the CLI's list can
/// be matched without trusting free text printed by the launch command.
pub fn name(item: i64, run: i64) -> String {
    format!("lazygtd-{item}-{run}")
}

/// Accept only the short, plain ids the CLI prints, never a flag or path.
pub fn valid_handle(handle: &str) -> bool {
    (1..=64).contains(&handle.len())
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !handle.starts_with('-')
}

pub fn count_running(c: &Connection) -> Result<usize> {
    let n: i64 = c.query_row(
        "SELECT count(*) FROM agent_run WHERE state='running'",
        [],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

pub fn reserve(c: &Connection, run: i64, item: i64) -> Result<String> {
    let name = name(item, run);
    c.execute(
        "INSERT INTO agent_background(run_id,name) VALUES(?,?)",
        params![run, name],
    )?;
    Ok(name)
}

pub fn bind(c: &Connection, run: i64, handle: &str) -> Result<()> {
    if !valid_handle(handle) {
        return Err(StoreError::Invalid("invalid background session handle"));
    }
    let changed = c.execute(
        "UPDATE agent_background SET handle=? WHERE run_id=? AND handle IS NULL",
        params![handle, run],
    )?;
    if changed != 1 {
        return Err(StoreError::Invalid("background run is already bound"));
    }
    Ok(())
}

const SELECT: &str =
    "SELECT b.run_id,a.item_id,b.name,b.handle,a.state='running',b.cleaned,a.provider
    FROM agent_background b JOIN agent_run a ON a.id=b.run_id";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        run_id: r.get(0)?,
        item_id: r.get(1)?,
        name: r.get(2)?,
        handle: r.get(3)?,
        running: r.get(4)?,
        cleaned: r.get(5)?,
        provider: r.get(6)?,
    })
}

pub fn running(c: &Connection) -> Result<Vec<Run>> {
    let mut stmt = c.prepare(&format!(
        "{SELECT} WHERE a.state='running' AND a.provider='claude' ORDER BY b.run_id"
    ))?;
    Ok(stmt
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn get(c: &Connection, item: i64, run: i64) -> Result<Option<Run>> {
    Ok(c.query_row(
        &format!("{SELECT} WHERE b.run_id=? AND a.item_id=?"),
        params![run, item],
        row,
    )
    .optional()?)
}

pub fn mark_cleaned(c: &Connection, run: i64) -> Result<()> {
    let changed = c.execute(
        "UPDATE agent_background SET cleaned=1 WHERE run_id=? AND cleaned=0
         AND run_id IN (SELECT id FROM agent_run WHERE state<>'running')",
        [run],
    )?;
    if changed != 1 {
        return Err(StoreError::Invalid(
            "only a finished background run can be cleaned up once",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_plain_ids() {
        assert!(valid_handle("2659bee0"));
        for bad in ["", "-rf", "../x", "a b", "a\n", &"a".repeat(65)] {
            assert!(!valid_handle(bad), "{bad:?}");
        }
    }
}
