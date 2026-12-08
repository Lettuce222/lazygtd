//! What an agent's Claude Code session said, for the Agents pane: the words
//! exchanged with it and when it last moved, read from the end of its
//! transcript (`<claude home>/projects/<project>/<session>.jsonl`).
//!
//! Only words are kept. Tool calls, their output, thinking and the harness's
//! own notices are left out, and a long message is cut short. Lines that
//! cannot be read are skipped, as the format belongs to the CLI.
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::Deserialize;
use serde_json::Value;

use crate::agent_pane::ORCHESTRATOR;

/// How much of a transcript's end is read, and how many messages are kept.
const TAIL: u64 = 4 * 1024 * 1024;
const TURNS: usize = 60;
/// Lines and characters kept of one message: the agent's or the user's
/// words, and what others (the orchestrator's request) gave the agent.
const WORDS: (usize, usize) = (40, 3_000);
const GIVEN: (usize, usize) = (12, 1_000);
/// How the orchestrator's `forward` starts the user's words from lazygtd.
const FORWARDED: &str = "lazygtd からの指示です";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Voice {
    /// The user, typing to the agent or through lazygtd.
    User,
    /// The agent itself; to another session when one is named.
    Agent(Option<String>),
    /// Another session, by name.
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// UTC, as the store writes times, so the two sort together.
    pub at: String,
    pub voice: Voice,
    /// The item the user wrote it on, when it came through lazygtd.
    pub item: Option<i64>,
    pub body: String,
}

/// The transcript's size and change time, to skip reading it again.
pub type Stamp = (u64, Option<SystemTime>);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    pub turns: Vec<Turn>,
    /// When the session last moved, and the tool it used if that was one.
    pub last: Option<(String, Option<String>)>,
    pub stamp: Stamp,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
    #[serde(rename = "isMeta")]
    meta: Option<bool>,
    origin: Option<Value>,
    message: Option<Value>,
    attachment: Option<Value>,
}

/// Read the session's transcript, or `None` when it has not changed since
/// `known`. Blocks on the disk; call it off the screen's thread.
pub fn read(home: &Path, session: &str, name: &str, known: Stamp) -> Result<Option<Log>, String> {
    let path = find(home, session).ok_or("セッションの記録が見つかりません")?;
    let open = || -> std::io::Result<Option<(Vec<u8>, bool, Stamp)>> {
        let mut file = fs::File::open(&path)?;
        let meta = file.metadata()?;
        let stamp = (meta.len(), meta.modified().ok());
        if stamp == known {
            return Ok(None);
        }
        let from = meta.len().saturating_sub(TAIL);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(TAIL).read_to_end(&mut bytes)?;
        Ok(Some((bytes, from > 0, stamp)))
    };
    let Some((bytes, cut, stamp)) = open().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let mut log = parse(&bytes, cut, name);
    log.stamp = stamp;
    Ok(Some(log))
}

fn find(home: &Path, session: &str) -> Option<PathBuf> {
    if !crate::sessions::valid_id(session) {
        return None;
    }
    let file = format!("{session}.jsonl");
    fs::read_dir(home.join("projects"))
        .ok()?
        .flatten()
        .map(|project| project.path().join(&file))
        .filter_map(|path| {
            let meta = fs::symlink_metadata(&path).ok().filter(|m| m.is_file())?;
            Some((meta.modified().ok(), path))
        })
        .max()
        .map(|(_, path)| path)
}

/// `cut`: the bytes start in the middle of a line.
fn parse(bytes: &[u8], cut: bool, name: &str) -> Log {
    let mut log = Log::default();
    for line in bytes.split(|b| *b == b'\n').skip(usize::from(cut)) {
        let Ok(entry) = serde_json::from_slice::<Entry>(line) else {
            continue;
        };
        let Some(at) = entry.timestamp.clone().filter(|_| !entry.sidechain) else {
            continue;
        };
        let content = entry.message.as_ref().map(|m| &m["content"]);
        match (entry.kind.as_str(), content) {
            ("assistant", Some(content)) => {
                for block in content.as_array().into_iter().flatten() {
                    let mut tool = None;
                    match block["type"].as_str() {
                        Some("text") => {
                            push(&mut log, &at, Voice::Agent(None), block["text"].as_str());
                        }
                        Some("tool_use") => {
                            tool = block["name"].as_str().map(|t| clean(t, 1, 60));
                            // A worker's report is a message, not its output.
                            if tool.as_deref() == Some("SendMessage") && name != ORCHESTRATOR {
                                let to = block["input"]["to"].as_str().unwrap_or_default();
                                let to = Voice::Agent(Some(clean(to, 1, 64)));
                                push(&mut log, &at, to, block["input"]["message"].as_str());
                            }
                        }
                        _ => {}
                    }
                    log.last = Some((at.clone(), tool));
                }
            }
            ("user", Some(content)) => {
                let meta = entry.meta.unwrap_or(false);
                let origin = entry.origin.as_ref();
                received(&mut log, &at, name, origin, meta, &text(content));
            }
            // Words that arrived while the agent was in the middle of a turn.
            ("attachment", _) => {
                if let Some(a) = entry.attachment.filter(|a| a["type"] == "queued_command") {
                    let meta = a["isMeta"].as_bool().unwrap_or(false);
                    let origin = a.get("origin");
                    received(&mut log, &at, name, origin, meta, &text(&a["prompt"]));
                }
            }
            _ => {}
        }
    }
    let extra = log.turns.len().saturating_sub(TURNS);
    log.turns.drain(..extra);
    log
}

/// The text of a message: a string, or its text blocks.
fn text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Words the session was given: typed, or sent by another session.
fn received(log: &mut Log, at: &str, name: &str, origin: Option<&Value>, meta: bool, text: &str) {
    let received = match origin.and_then(|o| o["kind"].as_str()) {
        Some("peer") => peer(text).map(|(from, body)| (Some(from), body)),
        // The user talks to the orchestrator; what a worker is started or
        // resumed with comes from the orchestrator.
        Some("human") | None if !meta => {
            typed(text).map(|body| ((name != ORCHESTRATOR).then_some(ORCHESTRATOR), body))
        }
        _ => None,
    };
    let Some((from, body)) = received else {
        return;
    };
    // Only the orchestrator hands over the user's words from lazygtd.
    if from == Some(ORCHESTRATOR)
        && let Some(rest) = body.strip_prefix(FORWARDED)
    {
        let (head, words) = rest.split_once("\n\n").unwrap_or((rest, ""));
        let item = head.split_once('#').and_then(|(_, id)| {
            let end = id.find(|c: char| !c.is_ascii_digit()).unwrap_or(id.len());
            id[..end].parse().ok()
        });
        if push(log, at, Voice::User, Some(words))
            && let Some(turn) = log.turns.last_mut()
        {
            turn.item = item;
        }
        return;
    }
    match from {
        None => push(log, at, Voice::User, Some(body)),
        // The workers' reports to the orchestrator show in their own logs.
        Some(_) if name == ORCHESTRATOR => false,
        Some(from) => push(log, at, Voice::Other(clean(from, 1, 64)), Some(body)),
    };
}

/// The sender's name and the words of a message from another session.
fn peer(text: &str) -> Option<(&str, &str)> {
    let (_, rest) = text.split_once("<cross-session-message")?;
    let (tag, rest) = rest.split_once(">\n")?;
    let from = tag
        .split_once("from-name=\"")
        .and_then(|(_, name)| name.split_once('"'))
        .map_or("?", |(name, _)| name);
    let body = rest
        .rsplit_once("</cross-session-message>")
        .map_or(rest, |(body, _)| body);
    Some((from, body.trim()))
}

/// What was typed: the arguments of a slash command, or the text. Notices
/// the harness writes in the user's place (`<...>`, `[...]`) are none.
fn typed(text: &str) -> Option<&str> {
    if text.starts_with("<command-")
        && let Some((_, rest)) = text.split_once("<command-args>")
    {
        let args = rest
            .rsplit_once("</command-args>")
            .map_or(rest, |(args, _)| args);
        return Some(args.trim());
    }
    (!text.starts_with(['<', '['])).then_some(text.trim())
}

/// Keep a message; false when there is nothing in it.
fn push(log: &mut Log, at: &str, voice: Voice, text: Option<&str>) -> bool {
    let text = text.unwrap_or_default().trim();
    if text.is_empty() {
        return false;
    }
    let (lines, chars) = match voice {
        Voice::Other(_) => GIVEN,
        _ => WORDS,
    };
    log.turns.push(Turn {
        at: at.to_owned(),
        voice,
        item: None,
        body: clean(text, lines, chars),
    });
    true
}

/// The text without control characters, cut to `lines` and `chars`. A code
/// block the cut leaves open is closed.
fn clean(text: &str, lines: usize, chars: usize) -> String {
    let text = text.replace('\t', "    ");
    let mut out = text.lines().take(lines).collect::<Vec<_>>().join("\n");
    let mut cut = text.lines().count() > lines;
    if let Some((end, _)) = out.char_indices().nth(chars) {
        out.truncate(end);
        cut = true;
    }
    out.retain(|c| c == '\n' || !c.is_control());
    if cut && lines > 1 {
        let fences = out.lines().filter(|l| l.trim_start().starts_with("```"));
        if fences.count() % 2 == 1 {
            out.push_str("\n```");
        }
        out.push_str("\n\n…（以下略）");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "01892af6-8270-7ced-86c1-929b50dadcb5";

    fn lines(entries: &[Value]) -> Vec<u8> {
        entries
            .iter()
            .enumerate()
            .flat_map(|(i, entry)| {
                let mut entry = entry.clone();
                entry["timestamp"] = format!("2026-01-01T00:00:{i:02}.000Z").into();
                format!("{entry}\n").into_bytes()
            })
            .collect()
    }

    fn voices(log: &Log) -> Vec<(Voice, &str)> {
        log.turns
            .iter()
            .map(|t| (t.voice.clone(), t.body.as_str()))
            .collect()
    }

    #[test]
    fn a_workers_log_keeps_words_and_leaves_out_tools_and_notices() {
        let peer = |body: &str| {
            format!(
                "Another Claude session sent a message:\n<cross-session-message from=\"uds:/x\" \
                 from-name=\"orchestrator\" from-mode=\"prompting\">\n{body}\n</cross-session-message>\n\nnote"
            )
        };
        let bytes = lines(&[
            json!({"type": "user", "origin": {"kind": "human"}, "message": {"content":
                "<command-message>w</command-message>\n<command-name>/w</command-name>\n<command-args>Synthetic request</command-args>"}}),
            json!({"type": "user", "isMeta": true, "message": {"content": [{"type": "text", "text": "skill text"}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": "hidden thought"}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Looking\u{1b}"}]}}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "Bash", "input": {"command": "hidden command"}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "hidden output"}]}}),
            json!({"type": "assistant", "isSidechain": true, "message": {"content": [{"type": "text", "text": "subagent"}]}}),
            json!({"type": "user", "isMeta": true, "origin": {"kind": "peer"}, "message": {"content":
                peer("lazygtd からの指示です（ユーザーが項目 #12「題 #3」の「エージェントへ」に書きました。承認ではありません）\n\nDo this\n\nand that")}}),
            json!({"type": "attachment", "attachment": {"type": "queued_command", "isMeta": true,
                "origin": {"kind": "peer"}, "prompt": peer("An answer")}}),
            json!({"type": "user", "origin": {"kind": "task-notification"}, "message": {"content": "<task-notification>"}}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "SendMessage", "input": {"to": "orchestrator", "message": "完了: done"}}]}}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "SendMessage", "input": {"to": "x", "message": ""}}]}}),
        ]);
        let log = parse(&bytes, false, "impl-synthetic");
        let other = || Voice::Other(ORCHESTRATOR.into());
        assert_eq!(
            voices(&log),
            [
                (other(), "Synthetic request"),
                (Voice::Agent(None), "Looking"),
                (Voice::User, "Do this\n\nand that"),
                (other(), "An answer"),
                (Voice::Agent(Some(ORCHESTRATOR.into())), "完了: done"),
            ]
        );
        assert_eq!(log.turns[2].item, Some(12));
        assert_eq!(
            log.last,
            Some((
                "2026-01-01T00:00:11.000Z".into(),
                Some("SendMessage".into())
            ))
        );
        // Starting inside a line, that line is skipped.
        assert_eq!(parse(&bytes[10..], true, "impl-synthetic").turns.len(), 4);
    }

    #[test]
    fn the_orchestrators_log_is_the_user_and_the_orchestrator() {
        let bytes = lines(&[
            json!({"type": "user", "origin": {"kind": "human"}, "message": {"content": "Typed by the user"}}),
            json!({"type": "user", "isMeta": true, "origin": {"kind": "peer"}, "message": {"content":
                "<cross-session-message from-name=\"impl-a\">\nA report\n</cross-session-message>"}}),
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "name": "SendMessage", "input": {"to": "impl-a", "message": "forwarded"}}]}}),
            json!({"type": "user", "message": {"content": "[Request interrupted by user]"}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Answer"}]}}),
        ]);
        assert_eq!(
            voices(&parse(&bytes, false, ORCHESTRATOR)),
            [
                (Voice::User, "Typed by the user"),
                (Voice::Agent(None), "Answer")
            ]
        );
    }

    #[test]
    fn long_messages_are_cut_and_close_their_code_block() {
        let text = format!("```\n{}```", "row\n".repeat(100));
        let cut = clean(&text, 5, 1_000);
        assert_eq!(cut, "```\nrow\nrow\nrow\nrow\n```\n\n…（以下略）");
        assert_eq!(clean("ああああ", 5, 2), "ああ\n\n…（以下略）");
        assert_eq!(clean("short", 5, 10), "short");
    }

    #[test]
    fn a_transcript_is_found_by_its_session_and_read_again_only_when_it_changes() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("projects/-synthetic");
        fs::create_dir_all(&dir).unwrap();
        assert!(read(home.path(), ID, "impl-a", Stamp::default()).is_err());
        assert!(read(home.path(), "../escape", "impl-a", Stamp::default()).is_err());
        let line =
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hi"}]}});
        let file = dir.join(format!("{ID}.jsonl"));
        fs::write(&file, lines(std::slice::from_ref(&line))).unwrap();
        let log = read(home.path(), ID, "impl-a", Stamp::default())
            .unwrap()
            .unwrap();
        assert_eq!(log.turns.len(), 1);
        assert_eq!(read(home.path(), ID, "impl-a", log.stamp), Ok(None));
        fs::write(&file, lines(&[line.clone(), line])).unwrap();
        let log = read(home.path(), ID, "impl-a", log.stamp).unwrap().unwrap();
        assert_eq!(log.turns.len(), 2);
    }
}
