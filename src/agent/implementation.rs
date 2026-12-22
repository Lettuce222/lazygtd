//! Each implementation worker owns one private app-server, thread and turn.
//! We relay decisions to that RPC, never execute server-provided shell text.
use super::*;
use crate::{
    approval_server::{Io, deny},
    questions,
    store::Sqlite,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};

const RULES: &str = "この項目専用の Git worktree で依頼を実装し、関連テストを実行してください。ユーザーの変更は保持してください。作業場所やブランチの変更、他の checkout の編集、コミット、push、投稿は行わず、変更をレビュー用に残してください。権限が必要なら Codex の許可要求を使ってください。自分で許可や回答を記録しないでください。完了時には変更点・検証結果・未解決点を簡潔に報告してください。";

pub(super) fn run(
    store: &mut Sqlite,
    item: i64,
    run: i64,
    config: &Config,
    plan: &worktree::Plan,
    input: &str,
) -> Result<(String, String)> {
    if !config.trusted()
        || config.permission_mode.as_deref() != Some("workspace-write")
        || config.session_mode != SessionMode::Persist
        || config.workspace != plan.path
    {
        return Err("invalid implementation worker configuration".into());
    }
    let mut command = config.cli(&[
        "app-server",
        "--stdio",
        "--disable",
        "plugins",
        "--disable",
        "apps",
        "-c",
        "mcp_servers={}",
        "-c",
        "web_search=\"disabled\"",
    ])?;
    command.envs(run_env(store, item, run));
    let mut io = Io::open(&mut command, Duration::from_secs(3600))?;
    io.send(json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"lazygtd","version":env!("CARGO_PKG_VERSION")}}}))?;
    io.wait_response(1)?;
    io.send(json!({"method":"initialized"}))?;
    let mut params = json!({"cwd":plan.path,"model":config.model,"modelProvider":"openai","approvalPolicy":"on-request","approvalsReviewer":"user","sandbox":"workspace-write","developerInstructions":RULES});
    let method = if let Some(session) = &config.resume_session {
        params["threadId"] = json!(session);
        params["excludeTurns"] = json!(true);
        "thread/resume"
    } else {
        "thread/start"
    };
    io.send(json!({"id":2,"method":method,"params":params}))?;
    let started = io.wait_response(2)?;
    let session = started["thread"]["id"]
        .as_str()
        .filter(|s| sessions::valid_id(s))
        .ok_or("missing Codex thread id")?;
    if config
        .resume_session
        .as_deref()
        .is_some_and(|id| id != session)
        || started["cwd"].as_str() != plan.path.to_str()
        || started["approvalPolicy"] != "on-request"
        || started["approvalsReviewer"] != "user"
        || started["sandbox"]["type"] != "workspaceWrite"
        || started["sandbox"]["networkAccess"] != false
        || !started["sandbox"]["writableRoots"]
            .as_array()
            .is_some_and(|roots| roots.iter().all(|r| r.as_str() == plan.path.to_str()))
    {
        return Err(
            "Codex did not confirm the requested workspace, approval policy or session".into(),
        );
    }
    plan.verify()?;
    store.set_background_session(run, session)?;
    io.send(json!({"id":3,"method":"turn/start","params":{"threadId":session,"cwd":plan.path,
        "approvalPolicy":"on-request","approvalsReviewer":"user","sandboxPolicy":{"type":"workspaceWrite","writableRoots":[],"networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true},
        "input":[{"type":"text","text":input,"text_elements":[]}]}}))?;
    let response = io.wait_response(3)?;
    let turn = response["turn"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("missing turn id")?;
    store.progress(run, "working")?;
    let mut report = None;
    let mut seen = HashSet::new();
    let mut files = HashMap::new();
    let mut next = Instant::now();
    let mut steering = None;
    let mut serial = 3;
    let mut approvals: Vec<Pending> = Vec::new();
    loop {
        if Instant::now() >= next {
            next = Instant::now() + Duration::from_millis(300);
            let message = store.worker_input(item, run)?;
            if steering.is_none()
                && let Some((end, text)) = message
            {
                serial += 1;
                io.send(json!({"id":serial,"method":"turn/steer","params":{"threadId":session,
                    "expectedTurnId":turn,"input":[{"type":"text","text":text,"text_elements":[]}]}}))?;
                steering = Some(end);
            }
            for i in (0..approvals.len()).rev() {
                let req = &approvals[i];
                let choice = store.answer_of(req.question)?;
                let expired = questions::now() >= req.deadline || Instant::now() >= req.until;
                if expired || choice.is_some() {
                    let allowed = !expired && matches!(choice, Some((Some(1), _)));
                    io.send(if allowed {
                        req.accept.clone()
                    } else {
                        req.decline.clone()
                    })?;
                    approvals.swap_remove(i);
                    if approvals.is_empty() {
                        store.progress(run, "working")?;
                    }
                }
            }
        }
        let Some(value) = io.poll(Duration::from_millis(300))? else {
            continue;
        };
        let p = &value["params"];
        let method = value["method"].as_str();
        let matching = p["threadId"] == session && p["turnId"] == turn;
        if method.is_some()
            && let Some(rpc) = value.get("id")
        {
            let decline = deny(&value, false).ok_or("invalid server request id")?;
            if !seen.insert(rpc.clone()) {
                return Err("duplicate server request id".into());
            }
            if matching && let Some(pending) = ask(store, item, run, &value, &files, &decline)? {
                approvals.push(pending);
                store.progress(run, "blocked")?;
            } else {
                io.send(decline)?;
            }
            continue;
        }
        match method {
            None if value["id"] == serial && steering.is_some() => {
                if value["result"]["turnId"] != turn {
                    return Err(
                        "Codex did not acknowledge additional instructions; check unsent messages"
                            .into(),
                    );
                }
                store.worker_ack(item, run, steering.take().unwrap())?;
            }
            Some("item/started") if matching => {
                let data = &p["item"];
                if data["type"] == "fileChange"
                    && let Some(id) = data["id"].as_str()
                {
                    files.insert(id.to_owned(), data["changes"].clone());
                }
                if approvals.is_empty()
                    && let Some(kind) = data["type"].as_str()
                {
                    let activity = match kind {
                        "commandExecution" => "実行中",
                        "fileChange" => "ファイルを編集中",
                        "agentMessage" => "回答中",
                        _ => "working",
                    };
                    store.progress(run, activity)?;
                }
            }
            Some("item/completed") if matching => {
                let data = &p["item"];
                if let Some(id) = data["id"].as_str() {
                    files.remove(id);
                }
                if data["type"] == "agentMessage"
                    && let Some(text) = data["text"].as_str()
                {
                    report = Some(clean(text));
                }
            }
            Some("turn/completed") if p["threadId"] == session && p["turn"]["id"] == turn => {
                if p["turn"]["status"] != "completed" {
                    return Err("Codex implementation turn failed or was interrupted".into());
                }
                plan.verify()?;
                return Ok((
                    report
                        .filter(|s| !s.trim().is_empty())
                        .ok_or("missing worker report")?,
                    session.to_owned(),
                ));
            }
            _ => {}
        }
    }
}

struct Pending {
    accept: Value,
    decline: Value,
    question: i64,
    deadline: i64,
    until: Instant,
}

fn approval_detail(value: &Value, files: &HashMap<String, Value>) -> Option<String> {
    let p = &value["params"];
    let id = p["itemId"].as_str().filter(|s| !s.is_empty())?;
    let mut details = value.clone();
    match value["method"].as_str()? {
        "item/commandExecution/requestApproval"
            if p["kind"].as_str().unwrap_or("command") == "command"
                && !p["command"].as_str()?.trim().is_empty()
                && !p["cwd"].as_str()?.is_empty() => {}
        "item/permissions/requestApproval" => {
            let requests = p["permissions"].as_object()?;
            if !requests.values().any(Value::is_object)
                || requests.iter().any(|(key, v)| {
                    !matches!(key.as_str(), "network" | "fileSystem")
                        || !(v.is_object() || v.is_null())
                })
            {
                return None;
            }
        }
        "item/fileChange/requestApproval" if p["grantRoot"].is_null() => {
            let changes = files.get(id)?.as_array()?;
            if changes.is_empty()
                || changes
                    .iter()
                    .any(|ch| !ch["diff"].is_string() || !ch["path"].is_string())
            {
                return None;
            }
            details["changes"] = json!(changes);
        }
        _ => return None,
    }
    serde_json::to_string_pretty(&details)
        .ok()
        .filter(|s| s.len() <= 16_384)
}

fn ask(
    store: &mut Sqlite,
    item: i64,
    run: i64,
    value: &Value,
    files: &HashMap<String, Value>,
    decline: &Value,
) -> Result<Option<Pending>> {
    let Some(detail) = approval_detail(value, files) else {
        return Ok(None);
    };
    let (title, result) = if value["method"] == "item/permissions/requestApproval" {
        (
            "このターン終了まで以下の権限を許可しますか",
            json!({"permissions":value["params"]["permissions"],"scope":"turn"}),
        )
    } else {
        (
            "この操作を一度だけ許可しますか",
            json!({"decision":"accept"}),
        )
    };
    let now = questions::now();
    let new: questions::ImportQuestion =
        serde_json::from_value(json!({"kind":"permission","item_id":item,"run_id":run,
        "title":format!("Codex 実行 #{run} · {title}"),"body":detail}))?;
    match store.import_timed_question(&new, now, 180) {
        Ok(question) => Ok(Some(Pending {
            accept: json!({"id":value["id"],"result":result}),
            decline: decline.clone(),
            question,
            deadline: now + 180,
            until: Instant::now() + Duration::from_secs(180),
        })),
        Err(questions::Error::Invalid(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_permission_requires_the_matching_diff_and_cannot_grant_a_directory() {
        let mut request = json!({
            "method": "item/fileChange/requestApproval",
            "params": {"itemId": "patch"}
        });
        let mut files = HashMap::new();
        let changes = json!([{"path":"src/main.rs","diff":"+new line"}]);
        files.insert("different".into(), changes.clone());
        assert!(approval_detail(&request, &files).is_none());
        files.insert("patch".into(), changes.clone());
        let body = approval_detail(&request, &files).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["changes"],
            changes
        );
        request["params"]["grantRoot"] = json!("/tmp");
        assert!(approval_detail(&request, &files).is_none());
        request["params"]["grantRoot"] = Value::Null;
        files.insert(
            "patch".into(),
            json!([{"path":"file","diff":"x".repeat(16384)}]),
        );
        assert!(approval_detail(&request, &files).is_none());
    }
}
