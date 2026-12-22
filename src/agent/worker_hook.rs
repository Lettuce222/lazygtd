//! Per-launch Claude Code hooks. They don't rely on any global hooks or skills.
//! No tool output is stored. A permission answer only goes back to its caller.
use super::*;
use crate::{questions, store::Sqlite};
use serde_json::json;

pub(super) fn install(cmd: &mut Command) -> Result<()> {
    let path = env::current_exe()?;
    let path = path.to_str().ok_or("worker-hook path must be UTF-8")?;
    let command = format!("'{}' worker-hook", path.replace('\'', "'\\''"));
    let settings = json!({"hooks":{
        "PermissionRequest":[{"hooks":[{"type":"command","command":command,"timeout":200}]}],
        "PostToolUse":[{"hooks":[{"type":"command","command":command,"timeout":10}]}]
    }});
    cmd.arg("--settings").arg(settings.to_string());
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    // A malformed or oversized event cannot grant permission.
    let event: Value = serde_json::from_reader(io::stdin().lock().take(1024 * 1024))?;
    let db = PathBuf::from(env::var_os("LAZYGTD_DB").ok_or("missing LAZYGTD_DB")?);
    if !db.is_absolute() || !db.is_file() {
        return Err("invalid worker database".into());
    }
    let item = env::var("LAZYGTD_ITEM")?.parse::<i64>()?;
    let run = env::var("LAZYGTD_RUN")?.parse::<i64>()?;
    let mut store = Sqlite::open(&db)?;
    let active = |store: &Sqlite| -> Result<bool> {
        Ok(store
            .latest_run(item)?
            .is_some_and(|r| r.id == run && r.state == "running" && r.provider == "claude"))
    };
    if !active(&store)? {
        return Err("stale Claude worker".into());
    }
    let tool = event["tool_name"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() < 128
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        })
        .ok_or("invalid hook tool")?;
    match event["hook_event_name"].as_str() {
        Some("PostToolUse") => {
            store.progress(run, &format!("完了: {tool}"))?;
            println!("{{}}");
        }
        Some("PermissionRequest") if event["tool_input"].is_object() => {
            let body = serde_json::to_string_pretty(
                &json!({"tool_name":tool,"tool_input":event["tool_input"],"cwd":event["cwd"],"session":event["session_id"]}),
            )?;
            let q: questions::ImportQuestion = serde_json::from_value(
                json!({"kind":"permission","item_id":item,"run_id":run,
                "title":format!("Claude 実行 #{run} · {tool} を一度だけ許可しますか"), "body":body}),
            )?;
            let now = questions::now();
            let id = store.import_timed_question(&q, now, 180)?;
            store.progress(run, "blocked")?;
            let end = Instant::now() + Duration::from_secs(180);
            let mut allow = false;
            while Instant::now() < end && questions::now() < now + 180 && active(&store)? {
                if let Some((choice, _)) = store.answer_of(id)? {
                    allow = choice == Some(1);
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
            store.progress(run, "working")?;
            let behavior = if allow { "allow" } else { "deny" };
            println!(
                "{}",
                json!({"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":behavior}}})
            );
        }
        _ => return Err("invalid worker hook event".into()),
    }
    Ok(())
}
