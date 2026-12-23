use std::{
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::Value;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p =
            std::env::temp_dir().join(format!("lazygtd-test-{}-{id}-{unique}", std::process::id()));
        std::fs::create_dir(&p).unwrap();
        Self(p)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &self.0)
            .env("LOCALAPPDATA", &self.0)
            .env("XDG_DATA_HOME", &self.0)
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &[u8]) -> Output {
        use std::io::Write;
        let mut child = Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &self.0)
            .env("LOCALAPPDATA", &self.0)
            .env("XDG_DATA_HOME", &self.0)
            .current_dir(&self.0)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    fn events(&self, id: i64) -> Vec<(i64, String, String)> {
        let c = rusqlite::Connection::open(self.0.join("agent.db")).unwrap();
        c.prepare("SELECT revision,kind,actor FROM event WHERE item_id=? ORDER BY revision")
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fails(out: Output, message: &str) -> Output {
    assert!(!out.status.success(), "unexpected success");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(message), "{stderr}");
    out
}

fn json(out: Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn help_version_and_invalid_use_do_not_create_profile() {
    let t = Temp::new();
    let version = t.run(&["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("lazygtd ", env!("CARGO_PKG_VERSION"))
    );
    assert!(String::from_utf8_lossy(&t.run(&["--help"]).stdout).contains("--demo"));
    assert!(!t.run(&["--gtd-home", "no-such-directory"]).status.success());
    assert!(String::from_utf8_lossy(&t.run(&[]).stderr).contains("interactive terminal"));
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
}

#[test]
fn independently_started_commands_persist_and_reject_stale_revisions() {
    let t = Temp::new();
    let add = json(t.run(&["add", "受け付けるq"]));
    assert_eq!(add["title"], "受け付けるq");
    assert_eq!(add["box_id"], "inbox");
    assert_eq!(add["revision"], 1);
    assert_eq!(json(t.run(&["list", "--json"])), serde_json::json!([add]));
    assert_eq!(json(t.run(&["show", "1"])), add);
    let moved = json(t.run(&["move", "1", "1", "next"]));
    assert_eq!(moved["revision"], 2);
    assert_eq!(moved["box_id"], "next");
    let stale = t.run(&["done", "1", "1"]);
    assert_eq!(stale.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&stale.stderr).contains("current 2"));
    let done = json(t.run(&["done", "1", "2"]));
    assert_eq!(done["done"], true);
    assert_eq!(done["revision"], 3);
    assert_eq!(json(t.run(&["show", "1"])), done);
}

#[test]
fn demo_is_disposable_and_does_not_open_default_or_custom_storage() {
    let t = Temp::new();
    let initial = json(t.run(&["--demo", "list", "--json"]));
    let examples = initial.as_array().unwrap();
    assert_eq!(examples.len(), 46);
    let boxes: std::collections::BTreeSet<_> = examples
        .iter()
        .map(|item| item["box_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        boxes,
        [
            "review",
            "desk",
            "inbox",
            "next",
            "projects",
            "waiting",
            "someday",
            "reference"
        ]
        .into_iter()
        .collect()
    );
    json(t.run(&["--demo", "add", "discard me"]));
    json(t.run(&["--demo", "done", "1", "2"]));
    assert_eq!(json(t.run(&["--demo", "list", "--json"])), initial);
    assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
    assert_eq!(
        json(t.run(&["--db", "separate.db", "list", "--json"])),
        serde_json::json!([])
    );
    assert!(t.0.join("separate.db").is_file());
}

#[cfg(unix)]
#[test]
fn agent_provider_switch_progress_and_handback_without_network() {
    use serde_json::{Value, json};
    use std::{
        fs,
        io::Write,
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
        thread,
        time::Duration,
    };
    let dir = std::env::temp_dir().join(format!("lazygtd-agents-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let db = dir.join("test.sqlite");
    let config = dir.join("agent.json");
    for (provider, start, finish) in [
        (
            "codex",
            json!({"type":"item.started","item":{"type":"command_execution"}}),
            vec![
                json!({"type":"item.completed","item":{"type":"agent_message","text":"prepared report"}}),
                json!({"type":"turn.completed"}),
            ],
        ),
        (
            "claude",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read"}]}}),
            vec![
                json!({"type":"result","subtype":"success","is_error":false,"result":"prepared report","permission_denials":[]}),
            ],
        ),
    ] {
        let file = dir.join(provider);
        let mut fixture = fs::File::create(&file).unwrap();
        writeln!(fixture, "#!/bin/sh").unwrap();
        writeln!(fixture,"input=$(cat); [ \"$input\" = \"$(printf 'Task: Try the preview\\n\\n- list three options')\" ] || exit 9").unwrap();
        let flag = if provider == "codex" {
            "read-only"
        } else {
            "Read,Glob,Grep"
        };
        writeln!(
            fixture,
            "case \" $* \" in *' {flag} '*) ;; *) exit 10 ;; esac"
        )
        .unwrap();
        writeln!(fixture, "printf '%s\\n' '{start}'").unwrap();
        writeln!(
            fixture,
            "while [ ! -e release-{provider} ]; do sleep 0.03; done"
        )
        .unwrap();
        for event in finish {
            writeln!(fixture, "printf '%s\\n' '{event}'").unwrap();
        }
        drop(fixture);
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            &config,
            json!({"provider":provider,"workspace":dir,"executable":dir.join(provider),"allow_file_reads":true})
                .to_string(),
        )
        .unwrap();
        let path = format!(
            "{}:{}",
            dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let cmd = |args: &[&str]| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_lazygtd"));
            command.arg("--db").arg(&db).args(args).env("PATH", &path);
            command
        };
        let call = |args: &[&str]| {
            let out = cmd(args).output().unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        let item = call(&["add", "Try the preview"]);
        let id = item["id"].as_i64().unwrap().to_string();
        call(&["assign", &id, "1", "agent"]);
        call(&["instruct", &id, "2", "- list three options"]);
        let config_path = config.to_str().unwrap();
        let preview = call(&["agent-preview", &id, config_path]);
        assert_eq!(preview["provider"], provider);
        assert!(call(&["agent-status", &id]).is_null());
        assert!(
            !cmd(&["agent-run", &id, "3", config_path])
                .output()
                .unwrap()
                .status
                .success()
        );
        let child = cmd(&["agent-run", &id, "3", config_path, "--send"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reading = false;
        for _ in 0..100 {
            if call(&["agent-status", &id])["activity"] == "reading" {
                reading = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let duplicate = cmd(&["agent-run", &id, "3", config_path, "--send"])
            .output()
            .unwrap();
        assert!(!duplicate.status.success());
        assert!(String::from_utf8_lossy(&duplicate.stderr).contains("an agent run is active"));
        fs::write(dir.join(format!("release-{provider}")), []).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(reading);
        let status = call(&["agent-status", &id]);
        assert_eq!(status["state"], "review");
        assert_eq!(status["result"], "prepared report");
        let item = call(&["show", &id]);
        assert_eq!(item["box_id"], "review");
        assert_eq!(item["assignee"], "me");
        assert_eq!(item["done"], false);
        assert_eq!(item["revision"], 4);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn default_db_is_private_and_rejects_public_files_and_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let t = Temp::new();
    json(t.run(&["add", "private body"]));
    #[cfg(target_os = "macos")]
    let root =
        t.0.join("Library")
            .join("Application Support")
            .join("lazygtd");
    #[cfg(not(target_os = "macos"))]
    let root = t.0.join("lazygtd");
    let db = root.join("work.sqlite3");
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&db).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let link = t.0.join("link.sqlite3");
    symlink(&db, &link).unwrap();
    assert!(
        !t.run(&["--db", link.to_str().unwrap(), "list"])
            .status
            .success()
    );
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!t.run(&["list"]).status.success());
}

#[cfg(unix)]
#[test]
fn database_can_live_under_os_ancestor_alias_but_not_a_symlinked_leaf() {
    use std::os::unix::fs::symlink;
    let t = Temp::new();
    let real = t.0.join("real");
    std::fs::create_dir_all(real.join("db")).unwrap();
    symlink(&real, t.0.join("alias")).unwrap();
    let aliased = t.0.join("alias/db/task.sqlite");
    json(t.run(&[
        "--db",
        aliased.to_str().unwrap(),
        "add",
        "path normalization",
    ]));
    let real_leaf = real.join("db/task.sqlite");
    let malicious = t.0.join("other.sqlite");
    symlink(&real_leaf, &malicious).unwrap();
    assert!(
        !t.run(&["--db", malicious.to_str().unwrap(), "list"])
            .status
            .success()
    );
}

const DB: [&str; 2] = ["--db", "agent.db"];

fn db<'a>(args: &[&'a str]) -> Vec<&'a str> {
    DB.iter().chain(args).copied().collect()
}

#[test]
fn add_creates_box_assignee_and_planning_at_once_or_nothing() {
    let t = Temp::new();
    let item = json(t.run(&db(&[
        "add",
        "wait for the reviewer",
        "--box",
        "waiting",
        "--assignee",
        "agent",
        "--meta",
        "who=reviewer",
        "--meta",
        "since=2026-01-02",
        "--meta",
        "source=https://example.invalid/thread/1",
        "--meta",
        "links=https://example.invalid/a",
        "--meta",
        "links=https://example.invalid/b",
        "--by",
        "importer",
    ])));
    assert_eq!(item["revision"], 1);
    assert_eq!(item["box_id"], "waiting");
    assert_eq!(item["assignee"], "agent");
    assert_eq!(item["archived"], false);
    assert_eq!(item["planning"]["who"], "reviewer");
    assert_eq!(item["planning"]["since"], "2026-01-02");
    assert_eq!(
        item["planning"]["source"],
        "https://example.invalid/thread/1"
    );
    assert_eq!(
        item["planning"]["links"],
        serde_json::json!(["https://example.invalid/a", "https://example.invalid/b"])
    );
    assert_eq!(t.events(1), [(1, "add".into(), "agent:importer".into())]);

    for (args, message) in [
        (
            vec!["add", "x", "--box", "next", "--meta", "who=someone"],
            "waiting fields",
        ),
        (
            vec!["add", "x", "--meta", "due=2026-02-30"],
            "calendar date",
        ),
        (
            vec!["add", "x", "--meta", "nonsense=1"],
            "unknown planning field",
        ),
        (vec!["add", "x", "--meta", "due"], "KEY=VALUE"),
        (vec!["add", "x", "--box", "nowhere"], "unknown box"),
        (vec!["add", "x", "--assignee", "robot"], "assignee"),
        (vec!["add", "x", "--by", "has space"], "--by NAME"),
        (vec!["add", "x", "--by", "a", "--by", "b"], "more than once"),
        (vec!["add", "x", "--with", "steps"], "does not take --with"),
        (vec!["add", "x", "--body", "text"], "--body only accepts -"),
        (vec!["add", "x", "body", "--body-file", "f"], "only once"),
    ] {
        fails(t.run(&db(&args)), message);
    }
    assert_eq!(
        json(t.run(&db(&["list", "--json", "--all"])))
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn bodies_from_file_and_stdin_match_the_argument() {
    let t = Temp::new();
    let body = "## 見出し\n\n- \"quoted\" and 'single' $HOME `tick`\n- 二行目\n\n```sh\necho -n --body\n```\n";
    std::fs::write(t.0.join("body.md"), body).unwrap();
    let from_arg = json(t.run(&db(&["add", "arg", body])));
    let from_file = json(t.run(&db(&["add", "file", "--body-file", "body.md"])));
    let from_stdin = json(t.run_stdin(&db(&["add", "stdin", "--body", "-"]), body.as_bytes()));
    assert_eq!(from_arg["body"], body);
    assert_eq!(from_file["body"], body);
    assert_eq!(from_stdin["body"], body);

    let edited = json(t.run_stdin(&db(&["edit-body", "1", "1", "-"]), b"new\r\nbody"));
    assert_eq!(edited["body"], "new\nbody");
    assert_eq!(edited["revision"], 2);
    let edited = json(t.run(&db(&[
        "edit-body",
        "1",
        "2",
        "--body-file",
        "body.md",
        "--by",
        "bot",
    ])));
    assert_eq!(edited["body"], body);
    let edited = json(t.run(&db(&["edit-body", "1", "3", "plain argument"])));
    assert_eq!(edited["body"], "plain argument");
    fails(t.run(&db(&["edit-body", "1", "4"])), "edit-body needs");
    fails(t.run(&db(&["add", "x", "--body-file", "missing.md"])), "");
    std::fs::write(t.0.join("big.md"), "a".repeat(32_001)).unwrap();
    fails(
        t.run(&db(&["add", "x", "--body-file", "big.md"])),
        "exceeds 32000",
    );
    fails(
        t.run_stdin(&db(&["add", "x", "--body", "-"]), &[0xff, 0xfe]),
        "UTF-8",
    );

    let project = json(t.run(&db(&["add", "project", "--box", "projects"])));
    let id = project["id"].as_i64().unwrap().to_string();
    json(t.run_stdin(
        &db(&["step-add", &id, "1", "step", "--body", "-"]),
        body.as_bytes(),
    ));
    let step = &json(t.run(&db(&["show", &id, "--with", "steps"])))["steps"][0];
    let step = json(t.run(&db(&["show", &step["id"].as_i64().unwrap().to_string()])));
    assert_eq!(step["body"], body);
    assert_eq!(
        t.events(1).into_iter().map(|e| e.2).collect::<Vec<_>>(),
        ["user", "user", "agent:bot", "user"]
    );
}

#[test]
fn retitle_archive_reopen_and_reply_check_revisions() {
    let t = Temp::new();
    json(t.run(&db(&["add", "draft title"])));
    assert_eq!(
        t.run(&db(&["retitle", "1", "2", "x"])).status.code(),
        Some(3)
    );
    let item = json(t.run(&db(&["retitle", "1", "1", "final title", "--by", "bot"])));
    assert_eq!(
        (item["title"].as_str(), item["revision"].as_i64()),
        (Some("final title"), Some(2))
    );

    fails(t.run(&db(&["reply", "1", "2", "text"])), "--as agent");
    fails(
        t.run(&db(&["reply", "1", "2", "--as", "user", "text"])),
        "--as agent",
    );
    assert_eq!(
        t.run(&db(&["reply", "1", "1", "--as", "agent", "x"]))
            .status
            .code(),
        Some(3)
    );
    let item = json(t.run_stdin(
        &db(&["reply", "1", "2", "--as", "agent", "-", "--by", "bot"]),
        "調べた結果です。\n".as_bytes(),
    ));
    assert_eq!(item["unread_reply"], true);
    assert_eq!(item["pending_message"], false);
    let shown = json(t.run(&db(&["show", "1", "--with", "conversation"])));
    assert_eq!(shown["conversation"][0]["role"], "agent");
    assert_eq!(shown["conversation"][0]["body"], "調べた結果です。");
    assert_eq!(shown["conversation"][0]["read"], false);
    assert!(shown["conversation"][0]["run_id"].is_null());
    assert!(shown.get("steps").is_none());
    assert_eq!(shown["title"], "final title");

    assert_eq!(t.run(&db(&["archive", "1", "2"])).status.code(), Some(3));
    let item = json(t.run(&db(&["archive", "1", "3", "--by", "bot"])));
    assert_eq!(item["archived"], true);
    assert_eq!(item["done"], false);
    assert_eq!(json(t.run(&db(&["list", "--json"]))), serde_json::json!([]));
    assert_eq!(json(t.run(&db(&["list", "--json", "--all"])))[0]["id"], 1);
    assert!(String::from_utf8_lossy(&t.run(&db(&["list", "--all"])).stdout).contains("archived"));
    fails(t.run(&db(&["retitle", "1", "4", "again"])), "archived");
    assert_eq!(t.run(&db(&["reopen", "1", "3"])).status.code(), Some(3));
    let item = json(t.run(&db(&["reopen", "1", "4"])));
    assert_eq!(item["archived"], false);
    assert_eq!(item["box_id"], "inbox");
    json(t.run(&db(&["move", "1", "5", "next"])));
    json(t.run(&db(&["done", "1", "6"])));
    let item = json(t.run(&db(&["reopen", "1", "7", "--by", "bot"])));
    assert_eq!(
        (item["done"].as_bool(), item["box_id"].as_str()),
        (Some(false), Some("next"))
    );
    assert_eq!(
        t.events(1),
        [
            (1, "add".into(), "user".into()),
            (2, "retitle".into(), "agent:bot".into()),
            (3, "reply".into(), "agent:bot".into()),
            (4, "archive".into(), "agent:bot".into()),
            (5, "reopen".into(), "user".into()),
            (6, "move".into(), "user".into()),
            (7, "done".into(), "user".into()),
            (8, "reopen".into(), "agent:bot".into()),
        ]
    );
}

#[test]
fn list_filters_and_show_with_steps_and_conversation() {
    let t = Temp::new();
    json(t.run(&db(&["add", "inbox mine"])));
    json(t.run(&db(&[
        "add",
        "next agent",
        "--box",
        "next",
        "--assignee",
        "agent",
    ])));
    json(t.run(&db(&["add", "next mine", "--box", "next"])));
    json(t.run(&db(&["done", "3", "1"])));
    json(t.run(&db(&["add", "archived", "--box", "next"])));
    json(t.run(&db(&["archive", "4", "1"])));
    let ids = |args: &[&str]| {
        let mut all = vec!["list", "--json"];
        all.extend(args);
        json(t.run(&db(&all)))
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&[]), [1, 2, 3]);
    assert_eq!(ids(&["--all"]), [1, 2, 3, 4]);
    assert_eq!(ids(&["--box", "next"]), [2, 3]);
    assert_eq!(ids(&["--box", "next", "--all"]), [2, 3, 4]);
    assert_eq!(ids(&["--assignee", "agent"]), [2]);
    assert_eq!(ids(&["--done"]), [3]);
    assert_eq!(ids(&["--open"]), [1, 2]);
    assert_eq!(ids(&["--open", "--all"]), [1, 2, 4]);
    fails(
        t.run(&db(&["list", "--done", "--open"])),
        "either --done or --open",
    );
    fails(t.run(&db(&["list", "--box", "desk2"])), "unknown box");
    fails(t.run(&db(&["list", "--by", "bot"])), "does not take --by");

    let project = json(t.run(&db(&["add", "project", "--box", "projects"])));
    let id = project["id"].as_i64().unwrap().to_string();
    json(t.run(&db(&["step-add", &id, "1", "first", "--by", "bot"])));
    json(t.run(&db(&["message", &id, "2", "please plan"])));
    let shown = json(t.run(&db(&["show", &id, "--with", "conversation,steps"])));
    assert_eq!(shown["id"], project["id"]);
    assert_eq!(shown["revision"], 3);
    assert_eq!(shown["steps"][0]["title"], "first");
    assert_eq!(shown["steps"][0]["state"], "next");
    assert_eq!(shown["conversation"][0]["role"], "user");
    assert_eq!(shown["conversation"][0]["body"], "please plan");
    assert_eq!(json(t.run(&db(&["show", &id]))).get("steps"), None);
    fails(
        t.run(&db(&["show", &id, "--with", "events"])),
        "--with takes",
    );
    // `--` keeps option-like text positional.
    let odd = json(t.run(&db(&["add", "--", "--json"])));
    assert_eq!(odd["title"], "--json");
}

#[cfg(unix)]
#[test]
fn standalone_command_uses_literal_args_and_the_confirmed_prompt() {
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("work space");
    fs::create_dir(&workspace).unwrap();
    let exe = root.join("local agent");
    fs::write(
        &exe,
        r#"#!/bin/sh
set -eu
cat > input
test "$#" = 2
test "$1" = '--stdin'
test "$2" = '$(touch unexpected) *'
test "$LAZYGTD_ITEM" = 1
test "$LAZYGTD_RUN" = 1
test -f "$LAZYGTD_DB"
printf 'first line\n返事'
"#,
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let config = json!({"provider":"command", "mode":"trusted", "workspace":workspace,
        "executable":exe, "args":["--stdin","$(touch unexpected) *"]});
    let write = |value: &Value| fs::write(root.join("agent.json"), value.to_string()).unwrap();
    let call = |args: &[&str]| t.run(&db(args));
    json(call(&["add", "Offline task", "Task notes"]));
    json(call(&["message", "1", "1", "Please check"]));
    let preview = || call(&["agent-preview", "1", "agent.json"]);
    for (field, value, error) in [
        ("mode", json!("readonly"), "requires mode: trusted"),
        (
            "provider",
            json!("codex"),
            "args requires provider: command",
        ),
        (
            "provider",
            json!("claude"),
            "args requires provider: command",
        ),
        ("session_mode", json!("persist"), "only ephemeral"),
        ("background", json!(true), "background requires"),
        ("args", json!(["bad\narg"]), "display control"),
    ] {
        let mut invalid = config.clone();
        invalid[field] = value;
        write(&invalid);
        fails(preview(), error);
    }
    write(&config);
    let shown = json(preview());
    assert_eq!(shown["args"], config["args"]);
    assert!(
        shown["trusted_warning"]
            .as_str()
            .unwrap()
            .contains("コマンド")
    );
    assert!(
        !call(&["agent-run", "1", "2", "agent.json"])
            .status
            .success()
    );
    assert!(!workspace.join("input").exists());
    let run = json(call(&["agent-run", "1", "2", "agent.json", "--send"]));
    assert_eq!(run["provider"], "command");
    assert_eq!(run["state"], "review");
    assert_eq!(
        fs::read_to_string(workspace.join("input")).unwrap(),
        shown["prompt"]
    );
    assert!(!workspace.join("unexpected").exists());
    let item = json(call(&["show", "1", "--with", "conversation"]));
    assert_eq!(item["pending_message"], false);
    assert_eq!(item["unread_reply"], true);
    assert_eq!(item["conversation"][1]["body"], "first line\n返事");
    assert_eq!(item["conversation"][1]["run_id"], run["id"]);

    for (script, error) in [
        ("echo hidden; exit 1", "successful report"),
        ("echo", "no report"),
        ("printf '\\377'", "utf-8"),
    ] {
        fs::write(&exe, format!("#!/bin/sh\ncat >/dev/null\n{script}\n")).unwrap();
        let rev = json(call(&["show", "1"]))["revision"].to_string();
        let queued = json(call(&["message", "1", &rev, "retry"]));
        fails(
            call(&[
                "agent-run",
                "1",
                &queued["revision"].to_string(),
                "agent.json",
                "--send",
            ]),
            error,
        );
        assert_eq!(json(call(&["agent-status", "1"]))["state"], "failed");
    }
}

#[cfg(unix)]
#[test]
fn trusted_launch_uses_normal_settings_rules_file_and_is_announced() {
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let record = root.join("args.txt");
    let exe = root.join("claude");
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\ncat >/dev/null\n: > {rec}\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {rec}; done\nprintf 'mark=%s\\n' \"${{LAZYGTD_FIXTURE_MARK:-}}\" >> {rec}\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"synthetic report\",\"permission_denials\":[]}}'\n",
            rec = record.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let rules = root.join("rules.md");
    fs::write(&rules, "- synthetic rule\n").unwrap();
    fs::set_permissions(&rules, fs::Permissions::from_mode(0o600)).unwrap();
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .env("LAZYGTD_FIXTURE_MARK", "inherited")
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let write_config = |value: Value| fs::write(&config, value.to_string()).unwrap();
    let config_arg = config.to_str().unwrap();
    let base = json!({"provider":"claude","executable":exe,"workspace":workspace});
    let run = |rev: i64| -> Vec<String> {
        let item = json(lazygtd(&["add", "Synthetic task", "--assignee", "agent"]));
        let id = item["id"].to_string();
        json(lazygtd(&[
            "instruct",
            &id,
            &rev.to_string(),
            "synthetic directions",
        ]));
        json(lazygtd(&[
            "agent-run",
            &id,
            &(rev + 1).to_string(),
            config_arg,
            "--send",
        ]));
        fs::read_to_string(&record)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    };

    write_config(base.clone());
    let readonly = run(1);
    assert!(readonly.iter().any(|a| a == "--safe-mode"));
    assert!(readonly.iter().any(|a| a == "--setting-sources"));
    assert!(readonly.iter().any(|a| a == "mark="));
    let item = json(lazygtd(&["list", "--json"]))[0]["id"].to_string();
    let preview = json(lazygtd(&["agent-preview", &item, config_arg]));
    assert_eq!(preview["mode"], "read-only");
    assert!(preview["trusted_warning"].is_null());

    let mut trusted = base.clone();
    trusted["mode"] = json!("trusted");
    trusted["permission_mode"] = json!("acceptEdits");
    trusted["rules_file"] = json!(rules);
    trusted["inherit_env"] = json!(true);
    write_config(trusted.clone());
    let preview = json(lazygtd(&["agent-preview", &item, config_arg]));
    assert_eq!(preview["mode"], "trusted");
    assert_eq!(preview["permission_mode"], "acceptEdits");
    assert_eq!(preview["rules_file"], json!(rules));
    assert_eq!(preview["inherit_env"], true);
    assert!(
        preview["trusted_warning"]
            .as_str()
            .unwrap()
            .contains("hooks")
    );
    let args = run(1);
    for restricted in [
        "--safe-mode",
        "--setting-sources",
        "--tools",
        "--strict-mcp-config",
        "--disallowedTools",
    ] {
        assert!(
            !args.iter().any(|a| a == restricted),
            "{restricted}: {args:?}"
        );
    }
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--permission-mode" && w[1] == "acceptEdits")
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--append-system-prompt-file" && w[1] == rules.to_str().unwrap())
    );
    assert!(args.iter().any(|a| a == "mark=inherited"));

    // Without inherit_env the environment is still narrowed.
    trusted["inherit_env"] = json!(false);
    write_config(trusted.clone());
    assert!(run(1).iter().any(|a| a == "mark="));

    let rejected = |value: Value, message: &str| {
        write_config(value);
        fails(lazygtd(&["agent-preview", &item, config_arg]), message);
    };
    fs::set_permissions(&rules, fs::Permissions::from_mode(0o620)).unwrap();
    rejected(trusted.clone(), "rules_file must be owned by you");
    fs::set_permissions(&rules, fs::Permissions::from_mode(0o600)).unwrap();
    let mut relative = trusted.clone();
    relative["rules_file"] = json!("rules.md");
    rejected(relative, "rules_file must be an absolute");
    let mut bypass = trusted.clone();
    bypass["permission_mode"] = json!("bypassPermissions");
    rejected(bypass, "permission_mode for claude must be one of");
    let mut readonly_rules = base.clone();
    readonly_rules["rules_file"] = json!(rules);
    rejected(readonly_rules, "require mode: trusted");
    let mut codex_rules = trusted.clone();
    codex_rules["provider"] = json!("codex");
    codex_rules["permission_mode"] = json!("workspace-write");
    rejected(codex_rules, "rules_file is supported for claude only");

    write_config(trusted);
    fails(
        t.run(&["--demo", "--agent-config", config_arg]),
        "not available in demo",
    );
    fails(t.run(&["--demo", "agent-preview", "1", config_arg]), "");
}

/// A fake Claude Code with `--bg`, `agents --json --all` and `rm`. Sessions
/// live in a plain file the test edits to change their state.
#[cfg(unix)]
fn fake_background_claude(root: &std::path::Path) -> PathBuf {
    use std::{fs, os::unix::fs::PermissionsExt};
    let exe = root.join("claude");
    fs::write(root.join("sessions"), "").unwrap();
    fs::write(
        &exe,
        format!(
            r#"#!/bin/sh
dir='{dir}'
case "$1" in
agents)
  printf '['; sep=''
  while read h s n st; do
    printf '%s{{"id":"%s","sessionId":"%s","name":"%s","kind":"background","state":"%s","cwd":"/fixture"}}' "$sep" "$h" "$s" "$n" "$st"; sep=','
  done < "$dir/sessions"
  printf ']\n'; exit 0;;
rm)
  printf '%s\n' "$2" >> "$dir/removed"
  grep -v "^$2 " "$dir/sessions" > "$dir/sessions.new"; mv "$dir/sessions.new" "$dir/sessions"; exit 0;;
esac
[ -e "$dir/fail" ] && exit 1
: > "$dir/args"
env | grep '^LAZYGTD_' | sort > "$dir/env"
for a in "$@"; do printf '%s\n' "$a" >> "$dir/args"; done
name=''; prev=''
for a in "$@"; do [ "$prev" = --name ] && name=$a; prev=$a; done
n=$(wc -l < "$dir/sessions" | tr -d ' ')
printf 'bg0000%s 0000000%s-8270-7ced-86c1-929b50dadcb5 %s working\n' "$n" "$n" "$name" >> "$dir/sessions"
printf 'started bg0000%s\n' "$n"
"#,
            dir = root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    exe
}

#[cfg(unix)]
fn set_session_state(root: &std::path::Path, handle: &str, state: &str) {
    let path = root.join("sessions");
    let text = std::fs::read_to_string(&path).unwrap();
    let text = text
        .lines()
        .map(|line| {
            let mut parts = line.split(' ').collect::<Vec<_>>();
            if parts[0] == handle {
                parts[3] = state;
            }
            parts.join(" ") + "\n"
        })
        .collect::<String>();
    std::fs::write(path, text).unwrap();
}

#[cfg(unix)]
#[test]
fn background_runs_launch_finish_from_the_list_respect_the_limit_and_clean_up() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let exe = fake_background_claude(&root);
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let config_arg = config.to_str().unwrap();
    let base = json!({"provider":"claude","executable":exe,"workspace":workspace,
        "mode":"trusted","session_mode":"persist","background":true});
    fs::write(&config, base.to_string()).unwrap();
    let task = |title: &str| {
        let item = json(lazygtd(&["add", title, "--assignee", "agent"]));
        let id = item["id"].to_string();
        json(lazygtd(&["instruct", &id, "1", "synthetic directions"]));
        id
    };
    let first = task("Synthetic first");
    let second = task("Synthetic second");

    let preview = json(lazygtd(&["agent-preview", &first, config_arg]));
    assert_eq!(preview["background"], true);
    assert_eq!(preview["max_parallel"], 1);

    let run = json(lazygtd(&["agent-run", &first, "2", config_arg, "--send"]));
    assert_eq!(run["state"], "running");
    assert_eq!(run["background"], "bg00000");
    let run_id = run["id"].to_string();
    let args = fs::read_to_string(root.join("args")).unwrap();
    let args = args.lines().collect::<Vec<_>>();
    assert_eq!(args[..2], ["--bg", "--name"]);
    assert_eq!(args[2], format!("lazygtd-{first}-{run_id}"));
    assert!(!args.contains(&"-p"));
    let dash = args.iter().position(|a| *a == "--").unwrap();
    assert!(args[dash + 1..].join("\n").contains("synthetic directions"));

    // The limit counts runs that are still running in the background.
    fails(
        lazygtd(&["agent-run", &second, "2", config_arg, "--send"]),
        "max_parallel",
    );
    assert!(json(lazygtd(&["agent-status", &second])).is_null());
    fails(
        lazygtd(&["agent-cleanup", &first, &run_id, config_arg]),
        "still running",
    );

    set_session_state(&root, "bg00000", "blocked");
    let status = json(lazygtd(&["agent-status", &first, config_arg]));
    assert_eq!(
        (status["state"].as_str(), status["activity"].as_str()),
        (Some("running"), Some("blocked"))
    );

    let session = "00000000-8270-7ced-86c1-929b50dadcb5";
    let projects = root.join(".claude/projects/-fixture");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join(format!("{session}.jsonl")),
        [
            json!({"type":"assistant","message":{"content":[{"type":"text","text":"early text"}]}}),
            json!({"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent text"}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read"},{"type":"text","text":"synthetic background report"}]}}),
            json!({"type":"system","subtype":"turn_duration"}),
        ]
        .map(|v| v.to_string())
        .join("\n"),
    )
    .unwrap();
    set_session_state(&root, "bg00000", "done");
    let status = json(lazygtd(&["agent-status", &first, config_arg]));
    assert_eq!(status["state"], "review");
    assert_eq!(status["result"], "synthetic background report");
    assert_eq!(status["session_id"], session);
    let item = json(lazygtd(&["show", &first]));
    assert_eq!(item["assignee"], "me");
    assert_eq!(item["agent_active"], false);

    let cleaned = json(lazygtd(&["agent-cleanup", &first, &run_id, config_arg]));
    assert_eq!(cleaned["cleaned"], true);
    assert_eq!(
        fs::read_to_string(root.join("removed")).unwrap(),
        "bg00000\n"
    );
    assert!(workspace.is_dir());
    fails(
        lazygtd(&["agent-cleanup", &first, &run_id, config_arg]),
        "already cleaned",
    );

    // With the first run finished, the second may start. A session that
    // disappears from the list ends its run as failed.
    let run = json(lazygtd(&["agent-run", &second, "2", config_arg, "--send"]));
    assert_eq!(run["state"], "running");
    fs::write(root.join("sessions"), "").unwrap();
    let status = json(lazygtd(&["agent-status", &second, config_arg]));
    assert_eq!(status["state"], "failed");

    let rejected = |value: Value, message: &str| {
        fs::write(&config, value.to_string()).unwrap();
        fails(lazygtd(&["agent-preview", &first, config_arg]), message);
    };
    let mut readonly = base.clone();
    readonly["mode"] = json!("readonly");
    rejected(
        readonly,
        "background requires provider: claude and mode: trusted",
    );
    let mut other = base.clone();
    other["provider"] = json!("command");
    other["session_mode"] = json!("ephemeral");
    rejected(other, "background requires");
    let mut ephemeral = base.clone();
    ephemeral["session_mode"] = json!("ephemeral");
    rejected(ephemeral, "set session_mode: persist");
    let mut foreground = base.clone();
    foreground["background"] = json!(false);
    foreground["max_parallel"] = json!(2);
    rejected(foreground, "max_parallel requires background");
    let mut too_many = base.clone();
    too_many["max_parallel"] = json!(99);
    rejected(too_many, "max_parallel must be 1 to");
}

/// A session that ends its turn with a question is listed as `blocked`. Its
/// reply must reach the item and free its place under `max_parallel`, while
/// one stopped at a tool call keeps running.
#[cfg(unix)]
#[test]
fn a_blocked_background_run_ends_only_when_its_turn_is_over() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let exe = fake_background_claude(&root);
    let config = root.join("agent.json");
    fs::write(
        &config,
        json!({"provider":"claude","executable":exe,"workspace":workspace,
            "mode":"trusted","session_mode":"persist","background":true})
        .to_string(),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(root.join("agent.db"))
            .args(args)
            .output()
            .unwrap()
    };
    let start = |title: &str| {
        let id = json(lazygtd(&["add", title, "--assignee", "agent"]))["id"].to_string();
        json(lazygtd(&["instruct", &id, "1", "synthetic directions"]));
        let run = json(lazygtd(&["agent-run", &id, "2", config, "--send"]));
        assert_eq!(run["state"], "running");
        id
    };
    let first = start("Synthetic question");
    set_session_state(&root, "bg00000", "blocked");

    let projects = root.join(".claude/projects/-fixture");
    fs::create_dir_all(&projects).unwrap();
    let status = |rows: &[Value]| {
        let text = rows.iter().map(|v| format!("{v}\n")).collect::<String>();
        let file = projects.join("00000000-8270-7ced-86c1-929b50dadcb5.jsonl");
        fs::write(file, text).unwrap();
        json(lazygtd(&["agent-status", &first, config]))
    };
    let says = |stop: &str, part: Value| json!({"type":"assistant","message":{"stop_reason":stop,"content":[part]}});
    let question = says("end_turn", json!({"type":"text","text":"May I merge it?"}));
    let user = json!({"type":"user","message":{"content":"yes"}});
    let thinking = says("end_turn", json!({"type":"thinking","thinking":""}));
    let intro = says("tool_use", json!({"type":"text","text":"I will run it."}));
    let tool = says("tool_use", json!({"type":"tool_use","name":"Bash"}));
    for rows in [
        // A tool call waits for permission or an answer.
        vec![intro.clone(), tool.clone()],
        vec![intro],
        vec![question.clone(), user.clone(), tool],
        // The owner answered in the session itself.
        vec![question.clone(), user.clone()],
        // The reply is still being written.
        vec![question.clone(), user, thinking.clone()],
    ] {
        let status = status(&rows);
        assert_eq!(status["state"], "running", "{rows:?}");
        assert_eq!(status["activity"], "blocked", "{rows:?}");
    }

    let status = status(&[
        thinking,
        question,
        json!({"type":"user","isSidechain":true,"message":{"content":"subagent"}}),
        json!({"type":"system","subtype":"turn_duration"}),
    ]);
    assert_eq!(status["state"], "review");
    assert_eq!(status["result"], "May I merge it?");
    assert_eq!(
        json(lazygtd(&["show", &first]))["assignee"],
        "me",
        "the owner has the turn"
    );
    // max_parallel is 1, so this starts only once the first run has ended.
    start("Synthetic next");
}

#[cfg(unix)]
#[test]
fn codex_worker_outlives_agent_run_and_finishes_without_polling_a_provider() {
    use serde_json::json;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("chosen workspace");
    fs::create_dir(&workspace).unwrap();
    let exe = root.join("codex");
    fs::write(
        &exe,
        r#"#!/bin/sh
set -eu
case " $* " in
  *" agents "*|*" rm "*) touch wrong-command; exit 1 ;;
  *" exec --json "*) ;;
  *) exit 2 ;;
esac
printf '%s\n' "$@" > args
cat > prompt
test -f "$LAZYGTD_DB"
test "$LAZYGTD_ITEM" = 1
echo '{"type":"thread.started","thread_id":"01892af6-8270-7ced-86c1-929b50dadcb5"}'
echo '{"type":"turn.started"}'
i=0
while [ ! -e release ]; do
    i=$((i+1))
    if [ "$i" -gt 300 ]; then exit 3; fi
    sleep 0.05
done
if [ -f fail ]; then exit 4; fi
echo '{"type":"item.completed","item":{"type":"agent_message","text":"background reply"}}'
echo '{"type":"turn.completed"}'
"#,
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let mut config = json!({"provider":"codex","executable":exe,"workspace":root.join("default"),
        "workspaces":[{"name":"picked","path":workspace}],"session_mode":"persist",
        "background":true, "max_parallel":1});
    fs::create_dir(root.join("default")).unwrap();
    let write = |v: &Value| fs::write(root.join("agent.json"), v.to_string()).unwrap();
    write(&config);
    let call = |args: &[&str]| t.run(&db(args));
    json(call(&["add", "first"]));
    json(call(&["meta", "1", "1", "workspace", "picked"]));
    json(call(&["message", "1", "2", "synthetic-private"]));
    json(call(&["add", "second"]));
    json(call(&["message", "2", "1", "queued"]));
    let preview = json(call(&["agent-preview", "1", "agent.json"]));
    assert_eq!(preview["mode"], "read-only");
    let started = json(call(&["agent-run", "1", "3", "agent.json", "--send"]));
    assert_eq!(started["state"], "running");
    assert!(
        started["background"]
            .as_str()
            .unwrap()
            .starts_with("codex-")
    );
    let wait = |field: &str, value: &str| {
        let begin = Instant::now();
        loop {
            let status = json(call(&["agent-status", "1"]));
            if status[field] == value {
                return status;
            }
            assert!(begin.elapsed() < Duration::from_secs(8), "{status}");
            std::thread::sleep(Duration::from_millis(40));
        }
    };
    wait("activity", "working");
    assert_eq!(
        fs::read_to_string(workspace.join("prompt")).unwrap(),
        preview["prompt"]
    );
    let args = fs::read_to_string(workspace.join("args")).unwrap();
    assert!(args.contains("read-only") && !args.contains("synthetic-private"));
    fails(
        call(&["agent-run", "2", "2", "agent.json", "--send"]),
        "max_parallel",
    );
    assert_eq!(json(call(&["show", "2"]))["pending_message"], true);
    // Even a Claude poll on the same DB must leave this run alone.
    let mut claude = config.clone();
    claude["provider"] = json!("claude");
    claude["mode"] = json!("trusted");
    write(&claude);
    assert_eq!(
        json(call(&["agent-status", "1", "agent.json"]))["state"],
        "running"
    );
    fs::write(workspace.join("release"), "").unwrap();
    let done = wait("state", "review");
    assert_eq!(done["result"], "background reply");
    assert_eq!(done["session_id"], "01892af6-8270-7ced-86c1-929b50dadcb5");
    fails(
        call(&["agent-cleanup", "1", "1", "agent.json"]),
        "no background run",
    );
    assert!(!workspace.join("wrong-command").exists());
    config["mode"] = json!("trusted");
    config["permission_mode"] = json!("workspace-write");
    config["resume_session"] = done["session_id"].clone();
    write(&config);
    let rev = json(call(&["show", "1"]))["revision"].to_string();
    let message = json(call(&["message", "1", &rev, "follow-up"]));
    fs::write(workspace.join("fail"), "").unwrap();
    json(call(&[
        "agent-run",
        "1",
        &message["revision"].to_string(),
        "agent.json",
        "--send",
    ]));
    wait("state", "failed");
    let args = fs::read_to_string(workspace.join("args")).unwrap();
    assert!(
        args.contains("workspace-write")
            && args.contains("resume\n01892af6-8270-7ced-86c1-929b50dadcb5")
    );
    assert_eq!(json(call(&["show", "1"]))["agent_active"], false);
}

#[cfg(unix)]
#[test]
fn items_choose_a_configured_workspace_and_optional_worktree() {
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let [default, alpha, beta] = ["ws", "alpha", "beta"].map(|name| {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        dir
    });
    let record = root.join("args.txt");
    let exe = root.join("claude");
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\ncat >/dev/null\npwd > {rec}\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> {rec}; done\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"synthetic report\",\"permission_denials\":[]}}'\n",
            rec = record.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let config_arg = config.to_str().unwrap();
    let base = json!({"provider":"claude","executable":exe,"workspace":default,"mode":"trusted",
        "workspaces":[{"name":"alpha","path":alpha},{"name":"beta","path":beta,"worktree":true}]});
    fs::write(&config, base.to_string()).unwrap();
    let task = |meta: Option<&str>| {
        let mut args = vec!["add", "Synthetic task", "--assignee", "agent"];
        if let Some(meta) = meta {
            args.extend(["--meta", meta]);
        }
        let id = json(lazygtd(&args))["id"].to_string();
        json(lazygtd(&["instruct", &id, "1", "synthetic directions"]));
        id
    };
    let run = |id: &str| -> Vec<String> {
        json(lazygtd(&["agent-run", id, "2", config_arg, "--send"]));
        fs::read_to_string(&record)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    };

    let chosen = task(Some("workspace=beta"));
    assert_eq!(
        json(lazygtd(&["show", &chosen]))["planning"]["workspace"],
        "beta"
    );
    let preview = json(lazygtd(&["agent-preview", &chosen, config_arg]));
    assert_eq!(preview["workspace"], json!(beta));
    assert_eq!(preview["workspace_name"], "beta");
    assert_eq!(preview["worktree"], format!("lazygtd-{chosen}"));
    let args = run(&chosen);
    assert_eq!(args[0], beta.to_str().unwrap());
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--worktree" && w[1] == format!("lazygtd-{chosen}"))
    );

    let plain = task(Some("workspace=alpha"));
    let args = run(&plain);
    assert_eq!(args[0], alpha.to_str().unwrap());
    assert!(!args.iter().any(|a| a == "--worktree"));

    let unset = task(None);
    let preview = json(lazygtd(&["agent-preview", &unset, config_arg]));
    assert_eq!(preview["workspace"], json!(default));
    assert!(preview["worktree"].is_null());
    assert_eq!(run(&unset)[0], default.to_str().unwrap());

    // A name the configuration does not list is refused before any launch.
    let unknown = task(Some("workspace=gamma"));
    fails(
        lazygtd(&["agent-preview", &unknown, config_arg]),
        "workspace gamma is not in the agent configuration",
    );
    fails(
        lazygtd(&["agent-run", &unknown, "2", config_arg, "--send"]),
        "not in the agent configuration",
    );
    assert!(json(lazygtd(&["agent-status", &unknown])).is_null());
    fails(
        lazygtd(&["add", "Bad name", "--meta", "workspace=../x"]),
        "workspace must be a configured name",
    );

    let rejected = |value: Value, message: &str| {
        fs::write(&config, value.to_string()).unwrap();
        fails(lazygtd(&["agent-preview", &unset, config_arg]), message);
    };
    let mut readonly = base.clone();
    readonly["mode"] = json!("readonly");
    rejected(
        readonly,
        "worktree requires provider: claude and mode: trusted",
    );
    let mut twice = base.clone();
    twice["workspaces"][1]["name"] = json!("alpha");
    rejected(twice, "workspace alpha is listed twice");
    let mut missing = base.clone();
    missing["workspaces"][0]["path"] = json!(root.join("missing"));
    rejected(missing, "existing absolute local directory");
    let mut relative = base.clone();
    relative["workspaces"][0]["path"] = json!("alpha");
    rejected(relative, "existing absolute local directory");
}

#[cfg(unix)]
#[test]
fn a_running_agent_reports_and_asks_on_its_own_run() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let exe = fake_background_claude(&root);
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let config_arg = config.to_str().unwrap();
    fs::write(
        &config,
        json!({"provider":"claude","executable":exe,"workspace":workspace,
            "mode":"trusted","session_mode":"persist","background":true})
        .to_string(),
    )
    .unwrap();
    let item = json(lazygtd(&["add", "Synthetic task", "--assignee", "agent"]))["id"].to_string();
    json(lazygtd(&["instruct", &item, "1", "synthetic directions"]));
    let other = json(lazygtd(&["add", "Synthetic other"]))["id"].to_string();
    let run = json(lazygtd(&["agent-run", &item, "2", config_arg, "--send"]))["id"].to_string();

    let env = fs::read_to_string(root.join("env")).unwrap();
    assert!(env.contains(&format!("LAZYGTD_ITEM={item}\n")), "{env}");
    assert!(env.contains(&format!("LAZYGTD_RUN={run}\n")), "{env}");
    assert!(
        env.contains(&format!("LAZYGTD_DB={}\n", db.display())),
        "{env}"
    );

    let reported = json(lazygtd(&[
        "agent-report",
        &item,
        "--run",
        &run,
        "halfway there",
    ]));
    assert_eq!(reported["unread_reply"], true);
    let conversation = json(lazygtd(&["conversation", &item]));
    let last = conversation.as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (
            last["role"].as_str(),
            last["body"].as_str(),
            last["run_id"].to_string()
        ),
        (Some("agent"), Some("halfway there"), run.clone())
    );
    assert_eq!(t.events(item.parse().unwrap()).last().unwrap().1, "reply");
    let body = root.join("report.md");
    fs::write(&body, "from a file\n").unwrap();
    json(lazygtd(&[
        "agent-report",
        &item,
        "--run",
        &run,
        "--body-file",
        body.to_str().unwrap(),
        "--by",
        "worker-1",
    ]));
    assert_eq!(
        t.events(item.parse().unwrap()).last().unwrap().2,
        "agent:worker-1"
    );
    fails(
        lazygtd(&["agent-report", &item, "--run", "999", "x"]),
        "not the running run",
    );
    fails(
        lazygtd(&["agent-report", &other, "--run", &run, "x"]),
        "not the running run",
    );
    fails(lazygtd(&["agent-report", &item, "x"]), "needs --run");

    let question = |value: Value| {
        let path = root.join("question.json");
        fs::write(&path, value.to_string()).unwrap();
        lazygtd(&["question-import", path.to_str().unwrap()])
    };
    let asked = |item: &str, run: Option<&str>| {
        let mut q = json!({"item_id": item.parse::<i64>().unwrap(), "kind": "worker",
            "title": "Which fixture next?", "body": "Synthetic choice",
            "choices": [{"id": 1, "label": "First", "recommended": true}]});
        if let Some(run) = run {
            q["run_id"] = json!(run.parse::<i64>().unwrap());
        }
        q
    };
    assert!(question(asked(&item, Some(&run))).status.success());
    let listed = json(lazygtd(&["questions"]));
    assert_eq!(listed[0]["run_id"].to_string(), run);
    fails(question(asked(&other, Some(&run))), "run_id");
    let mut orphan = asked(&item, Some(&run));
    orphan.as_object_mut().unwrap().remove("item_id");
    fails(question(orphan), "item_id");

    set_session_state(&root, "bg00000", "done");
    json(lazygtd(&["agent-status", &item, config_arg]));
    fails(
        lazygtd(&["agent-report", &item, "--run", &run, "late"]),
        "not the running run",
    );
    fails(question(asked(&item, Some(&run))), "run_id");
}

#[cfg(unix)]
#[test]
fn answers_to_a_run_resume_its_session_once_it_stops() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let exe = fake_background_claude(&root);
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let config_arg = config.to_str().unwrap();
    fs::write(
        &config,
        json!({"provider":"claude","executable":exe,"workspace":workspace,
            "mode":"trusted","session_mode":"persist","background":true})
        .to_string(),
    )
    .unwrap();
    let item = json(lazygtd(&["add", "Synthetic task", "--assignee", "agent"]))["id"].to_string();
    json(lazygtd(&["instruct", &item, "1", "synthetic directions"]));
    let run = json(lazygtd(&["agent-run", &item, "2", config_arg, "--send"]))["id"].to_string();
    let import = |kind: &str| {
        let path = root.join("question.json");
        fs::write(
            &path,
            json!({"item_id": item.parse::<i64>().unwrap(), "run_id": run.parse::<i64>().unwrap(),
                "kind": kind, "title": "Which fixture next?", "body": "Synthetic choice",
                "choices": [{"id": 1, "label": "First fixture", "recommended": true},
                            {"id": 2, "label": "Second fixture", "recommended": false}]})
            .to_string(),
        )
        .unwrap();
        let out = lazygtd(&["question-import", path.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let worker = import("worker");
    let approval = import("approval");
    assert!(lazygtd(&["questions", &worker, "1"]).status.success());
    // The CLI cannot approve; only "見送る" can be written from here.
    fails(
        lazygtd(&["questions", &approval, "1"]),
        "承認は TUI で答えてください",
    );
    assert!(lazygtd(&["questions", &approval, "2"]).status.success());
    assert_eq!(
        json(lazygtd(&["question-status", &worker]))["state"],
        "pending"
    );
    fails(
        lazygtd(&["question-status", &approval]),
        "no answer to deliver",
    );

    // While the asking run is running, the answer waits.
    fails(
        lazygtd(&["question-deliver", &worker, config_arg]),
        "still running",
    );
    assert_eq!(
        json(lazygtd(&["question-status", &worker]))["state"],
        "pending"
    );
    set_session_state(&root, "bg00000", "done");
    json(lazygtd(&["agent-status", &item, config_arg]));

    // A failed launch is shown as not delivered and can be sent again.
    fs::write(root.join("fail"), "").unwrap();
    fails(
        lazygtd(&["question-deliver", &worker, config_arg]),
        "did not start",
    );
    let status = json(lazygtd(&["question-status", &worker]));
    assert_eq!(status["state"], "failed");
    assert!(status["note"].as_str().unwrap().contains("did not start"));
    fs::remove_file(root.join("fail")).unwrap();

    let resumed = json(lazygtd(&["question-deliver", &worker, config_arg]));
    assert_eq!(resumed["state"], "running");
    let args = fs::read_to_string(root.join("args")).unwrap();
    let args = args.lines().collect::<Vec<_>>();
    assert!(args.contains(&"--bg"));
    assert!(
        args.windows(2)
            .any(|w| w == ["--resume", "00000000-8270-7ced-86c1-929b50dadcb5"])
    );
    let dash = args.iter().position(|a| *a == "--").unwrap();
    let sent = args[dash + 1..].join("\n");
    assert!(
        sent.starts_with("lazygtd からの答えです（承認ではありません）"),
        "{sent}"
    );
    assert!(sent.contains("1. First fixture"), "{sent}");
    assert!(!sent.contains("synthetic directions"), "{sent}");
    let status = json(lazygtd(&["question-status", &worker]));
    assert_eq!(status["state"], "sent");
    assert_eq!(status["delivery_run"], resumed["id"]);
    fails(
        lazygtd(&["question-deliver", &worker, config_arg]),
        "already delivered",
    );
    let conversation = json(lazygtd(&["conversation", &item]));
    assert!(conversation.as_array().unwrap().iter().any(|m| {
        m["role"] == "user"
            && m["run_id"] == resumed["id"]
            && m["body"]
                .as_str()
                .unwrap()
                .starts_with("lazygtd からの答え")
    }));
    fails(
        lazygtd(&["question-deliver", &approval, config_arg]),
        "no answer to deliver",
    );
}

#[test]
fn question_wait_returns_the_answer_or_deny_when_it_expires() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let question = t.0.join("permission.json");
    fs::write(
        &question,
        json!({"kind": "permission", "title": "Run the synthetic tool?", "body": "Synthetic"})
            .to_string(),
    )
    .unwrap();
    let q = question.to_str().unwrap();
    let db = |args: &[&str]| t.run(&[&["--db", "agent.db"], args].concat());

    let expired = json(db(&["question-wait", q, "--timeout", "1"]));
    assert_eq!(
        (expired["decision"].as_str(), expired["expired"].as_bool()),
        (Some("deny"), Some(true))
    );
    let closed = expired["id"].to_string();
    fails(db(&["questions", &closed, "1"]), "期限");

    let answered = |answer: &[&str]| {
        let waiting = Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &t.0)
            .current_dir(&t.0)
            .args(["--db", "agent.db", "question-wait", q, "--timeout", "30"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let id = loop {
            let listed = json(db(&["questions"]));
            if let Some(id) = listed
                .as_array()
                .unwrap()
                .iter()
                .find(|q| q["kind"] == "permission")
                .map(|q| q["id"].to_string())
            {
                break id;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let args = answer
            .iter()
            .map(|a| if *a == "ID" { id.as_str() } else { a })
            .collect::<Vec<_>>();
        assert!(db(&args).status.success());
        let out = waiting.wait_with_output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let allow = answered(&["questions", "ID", "1"]);
    assert_eq!(
        (allow["decision"].as_str(), allow["expired"].as_bool()),
        (Some("allow"), Some(false))
    );
    let deny = answered(&["question-reason", "ID", "not on this branch"]);
    assert_eq!(deny["decision"], "deny");
    assert_eq!(deny["reason"], "not on this branch");
    assert_eq!(answered(&["questions", "ID", "4"])["decision"], "ask");

    fs::write(
        &question,
        json!({"kind": "desk", "title": "Synthetic", "body": "Synthetic"}).to_string(),
    )
    .unwrap();
    fails(
        db(&["question-wait", q, "--timeout", "5"]),
        "kind permission",
    );
    fails(db(&["question-wait", q, "--timeout", "181"]), "1 to 180");
}

#[test]
fn send_and_approval_questions_carry_a_checked_draft_and_command() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let draft = root.join("draft.md");
    fs::write(&draft, "Synthetic draft\n").unwrap();
    // sha256 of "Synthetic draft\n"
    let digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(b"Synthetic draft\n")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let import = |value: Value| {
        let path = root.join("q.json");
        fs::write(&path, value.to_string()).unwrap();
        t.run(&[
            "--db",
            "agent.db",
            "question-import",
            path.to_str().unwrap(),
        ])
    };
    let send = json!({"kind": "send", "title": "Post the synthetic comment?", "body": "Synthetic",
        "destination": "example.invalid/pr/1", "draft_path": draft, "draft_sha256": digest,
        "command": "synthetic-post --body-file draft.md"});
    assert!(import(send.clone()).status.success());
    let listed = json(t.run(&["--db", "agent.db", "questions"]));
    assert_eq!(listed[0]["kind"], "send");
    assert_eq!(listed[0]["draft_sha256"], digest.as_str());
    assert_eq!(listed[0]["destination"], "example.invalid/pr/1");
    assert_eq!(listed[0]["choices"][0]["label"], "送る（承認）");

    let mut wrong = send.clone();
    wrong["draft_sha256"] = json!("0".repeat(64));
    fails(import(wrong), "draft_sha256");
    let mut no_digest = send.clone();
    no_digest.as_object_mut().unwrap().remove("draft_sha256");
    fails(import(no_digest), "draft_sha256");
    let mut relative = send.clone();
    relative["draft_path"] = json!("draft.md");
    fails(import(relative), "絶対パス");
    fails(
        import(json!({"kind": "desk", "title": "x", "body": "x", "command": "synthetic"})),
        "承認と送信の確認の問いだけ",
    );
    fails(
        import(json!({"kind": "approval", "title": "Run?", "body": "x",
            "command": "synthetic-tool --apply", "draft_path": draft})),
        "draft_sha256",
    );
    let action = json!({"type": "mcp", "tool": "mcp__synthetic__post", "params": {"channel": "C0"},
        "body_key": "text", "worker": null});
    assert!(
        import(json!({"kind": "approval", "title": "Run?", "body": "x",
            "draft_path": draft, "draft_sha256": digest, "action": action}))
        .status
        .success()
    );
    let listed = json(t.run(&["--db", "agent.db", "questions"]));
    assert_eq!(listed.as_array().unwrap().last().unwrap()["action"], action);
    fails(
        import(json!({"kind": "worker", "title": "x", "body": "x", "action": {"type": "bash"}})),
        "承認と送信の確認の問いだけ",
    );
}

#[cfg(unix)]
#[test]
fn the_dispatcher_item_alone_hears_about_new_inbox_items_and_keeps_its_session() {
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let session = "01892af6-8270-7ced-86c1-929b50dadcb5";
    let exe = root.join("claude");
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\ncat > '{dir}/prompt'\n: > '{dir}/args'\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{dir}/args'; done\nprintf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session}\"}}' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"sorted\",\"session_id\":\"{session}\"}}'\n",
            dir = root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let config_arg = config.to_str().unwrap();
    let add = |title: &str, extra: &[&str]| {
        json(lazygtd(&[&["add", title], extra].concat()))["id"]
            .as_i64()
            .unwrap()
    };
    let dispatcher = add("Synthetic dispatcher", &["--box", "reference"]);
    let base = json!({"provider":"claude","executable":exe,"workspace":workspace,
        "mode":"trusted","session_mode":"persist","dispatcher_item":dispatcher});
    fs::write(&config, base.to_string()).unwrap();
    let first = add("Synthetic inbox one", &[]);
    let second = add("Synthetic inbox two", &[]);
    let elsewhere = add("Synthetic next", &["--box", "next"]);

    let queued = json(lazygtd(&["dispatch-queue", config_arg]));
    assert_eq!(queued["items"], json!([first, second]));
    let prompt = queued["prompt"].as_str().unwrap();
    assert!(prompt.contains("新しい inbox の項目:"), "{prompt}");
    assert!(prompt.contains(&format!("#{first} Synthetic inbox one")));
    assert!(!prompt.contains("Synthetic next"));
    assert_eq!(
        json(lazygtd(&["dispatch-queue", config_arg]))["items"],
        json!([])
    );
    for id in [first, second, elsewhere] {
        assert_eq!(json(lazygtd(&["conversation", &id.to_string()])), json!([]));
    }
    assert_eq!(
        t.events(dispatcher).last().unwrap(),
        &(2, "message".into(), "system:dispatch".into())
    );

    let rev = queued["revision"].to_string();
    let d = dispatcher.to_string();
    json(lazygtd(&["agent-run", &d, &rev, config_arg, "--send"]));
    assert!(
        !fs::read_to_string(root.join("args"))
            .unwrap()
            .contains("--resume")
    );
    assert!(
        fs::read_to_string(root.join("prompt"))
            .unwrap()
            .contains("Synthetic inbox two")
    );

    // The next announcement resumes the dispatcher's own session.
    let third = add("Synthetic inbox three", &[]);
    let queued = json(lazygtd(&["dispatch-queue", config_arg]));
    assert_eq!(queued["items"], json!([third]));
    let preview = json(lazygtd(&["agent-preview", &d, config_arg]));
    assert_eq!(preview["resume_session"], session);
    json(lazygtd(&[
        "agent-run",
        &d,
        &queued["revision"].to_string(),
        config_arg,
        "--send",
    ]));
    let args = fs::read_to_string(root.join("args")).unwrap();
    assert!(args.contains(&format!("--resume\n{session}\n")), "{args}");

    let rejected = |value: Value, message: &str| {
        fs::write(&config, value.to_string()).unwrap();
        fails(lazygtd(&["dispatch-queue", config_arg]), message);
    };
    let mut readonly = base.clone();
    readonly["mode"] = json!("readonly");
    rejected(
        readonly,
        "dispatcher_item requires mode: trusted and session_mode: persist",
    );
    let mut auto = base.clone();
    auto.as_object_mut().unwrap().remove("dispatcher_item");
    auto["dispatcher_auto"] = json!(true);
    rejected(auto, "dispatcher_auto requires dispatcher_item");
    let item = json(lazygtd(&["show", &d]));
    json(lazygtd(&["archive", &d, &item["revision"].to_string()]));
    rejected(base, "dispatcher item is closed");
}

#[cfg(unix)]
#[test]
fn handback_and_artifacts_are_listed_for_an_item() {
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let exe = fake_background_claude(&root);
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(
        &config,
        json!({"provider":"claude","executable":exe,"workspace":workspace,
            "mode":"trusted","session_mode":"persist","background":true,"name":"synthetic-agent"})
        .to_string(),
    )
    .unwrap();
    let item = json(lazygtd(&[
        "add",
        "Synthetic task",
        "--assignee",
        "agent",
        "--meta",
        "source=https://example.invalid/issue/1",
    ]));
    let id = item["id"].to_string();
    assert_eq!(
        item["planning"]["source"],
        "https://example.invalid/issue/1"
    );
    json(lazygtd(&["instruct", &id, "1", "synthetic directions"]));
    json(lazygtd(&[
        "agent-run",
        &id,
        "2",
        config.to_str().unwrap(),
        "--send",
    ]));

    // A running agent may hand an action back, but not change other fields.
    let rev = json(lazygtd(&["show", &id]))["revision"].to_string();
    fails(
        lazygtd(&["meta", &id, &rev, "due", "2026-12-01"]),
        "running",
    );
    let handed = json(lazygtd(&[
        "handback",
        &id,
        &rev,
        "Review the synthetic draft",
        "--by",
        "worker-1",
    ]));
    assert_eq!(
        handed["planning"]["your_turn"],
        "Review the synthetic draft"
    );
    assert_eq!(
        t.events(id.parse().unwrap()).last().unwrap().2,
        "agent:worker-1"
    );
    fails(
        lazygtd(&["handback", &id, &handed["revision"].to_string(), " "]),
        "handback-done",
    );
    let cleared = json(lazygtd(&[
        "handback-done",
        &id,
        &handed["revision"].to_string(),
    ]));
    assert!(cleared["planning"]["your_turn"].is_null());
    assert_eq!(t.events(id.parse().unwrap()).last().unwrap().2, "user");

    fails(lazygtd(&["assets", &id]), "");
    let created = json(lazygtd(&["assets-init", &id]));
    let dir = PathBuf::from(created["path"].as_str().unwrap());
    assert_eq!(dir, root.join("agent.db.assets").join(&id));
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(created["files"], json!([]));
    for name in ["notes.txt", "report.md", "a.txt", ".hidden"] {
        fs::write(dir.join(name), "synthetic").unwrap();
    }
    fs::create_dir(dir.join("images")).unwrap();
    std::os::unix::fs::symlink(root.join("agent.json"), dir.join("link.json")).unwrap();
    let listed = json(lazygtd(&["assets", &id]));
    assert_eq!(
        listed["files"],
        json!(["report.md", "a.txt", "images/", "notes.txt"])
    );
    assert_eq!(
        json(lazygtd(&["assets-init", &id]))["files"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    fails(t.run(&["--demo", "assets-init", "1"]), "");
}

#[cfg(unix)]
#[test]
fn backup_copies_an_open_database_privately_with_optional_assets() {
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let db = root.join("agent.db");
    let lazygtd = |db: &std::path::Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(db)
            .args(args)
            .output()
            .unwrap()
    };
    let id = json(lazygtd(&db, &["add", "Synthetic kept"]))["id"].to_string();
    let assets = PathBuf::from(
        json(lazygtd(&db, &["assets-init", &id]))["path"]
            .as_str()
            .unwrap(),
    );
    fs::write(assets.join("report.md"), "synthetic report").unwrap();
    std::os::unix::fs::symlink(root.join("agent.db"), assets.join("link")).unwrap();
    // Another connection stays open, as when the TUI is running.
    let open = rusqlite::Connection::open(&db).unwrap();
    let _: i64 = open
        .query_row("SELECT count(*) FROM item", [], |r| r.get(0))
        .unwrap();

    let copy = root.join("copy.db");
    let out = json(lazygtd(
        &db,
        &["backup", copy.to_str().unwrap(), "--assets"],
    ));
    assert_eq!(out["assets"], 1);
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!root.join("copy.db-wal").exists());
    let listed = json(lazygtd(&copy, &["list", "--json"]));
    assert_eq!(listed[0]["title"], "Synthetic kept");
    let copied = root.join("copy.db.assets").join(&id);
    assert_eq!(
        fs::read_to_string(copied.join("report.md")).unwrap(),
        "synthetic report"
    );
    assert_eq!(
        fs::metadata(&copied).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(copied.join("report.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(fs::symlink_metadata(copied.join("link")).is_err());

    let plain = root.join("plain.db");
    assert_eq!(
        json(lazygtd(&db, &["backup", plain.to_str().unwrap()])),
        json!({"path": plain, "assets": null})
    );
    assert!(!root.join("plain.db.assets").exists());
    fails(
        lazygtd(&db, &["backup", copy.to_str().unwrap()]),
        "already exists",
    );
    fails(lazygtd(&db, &["backup", "relative.db"]), "absolute path");
    drop(open);
}

#[cfg(unix)]
#[test]
fn progress_reads_the_background_session_task_list() {
    use serde_json::json;
    use std::fs;
    let t = Temp::new();
    let root = t.0.canonicalize().unwrap();
    let workspace = root.join("ws");
    fs::create_dir(&workspace).unwrap();
    let exe = fake_background_claude(&root);
    let db = root.join("agent.db");
    let config = root.join("agent.json");
    let lazygtd = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_lazygtd"))
            .env_clear()
            .env("HOME", &root)
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let config_arg = config.to_str().unwrap();
    fs::write(
        &config,
        json!({"provider":"claude","executable":exe,"workspace":workspace,
            "mode":"trusted","session_mode":"persist","background":true})
        .to_string(),
    )
    .unwrap();
    let id = json(lazygtd(&["add", "Synthetic task", "--assignee", "agent"]))["id"].to_string();
    json(lazygtd(&["instruct", &id, "1", "synthetic directions"]));
    let run = json(lazygtd(&["agent-run", &id, "2", config_arg, "--send"]));
    assert_eq!(
        run["background_session"],
        "00000000-8270-7ced-86c1-929b50dadcb5"
    );

    let none = json(lazygtd(&["agent-progress", &id, config_arg]));
    assert!(none["progress"].is_null());
    assert_eq!(none["activity"], "background");

    let tasks = root.join(".claude/tasks/00000000-8270-7ced-86c1-929b50dadcb5");
    fs::create_dir_all(&tasks).unwrap();
    for (n, status) in [(1, "completed"), (2, "in_progress"), (3, "pending")] {
        fs::write(
            tasks.join(format!("{n}.json")),
            json!({"id": n.to_string(), "subject": format!("Synthetic step {n}"), "status": status,
                "metadata": {"goal": "Synthetic goal"}})
            .to_string(),
        )
        .unwrap();
    }
    let read = json(lazygtd(&["agent-progress", &id, config_arg]));
    assert_eq!(read["progress"]["goal"], "Synthetic goal");
    assert_eq!(read["progress"]["steps"][1]["status"], "in_progress");
    assert_eq!(read["progress"]["steps"].as_array().unwrap().len(), 3);
}

#[test]
fn messages_pass_the_turn_and_are_marked_delivered_outside_a_run() {
    let t = Temp::new();
    let item = json(t.run(&db(&["add", "bound to a worker", "--box", "next"])));
    let id = item["id"].as_i64().unwrap().to_string();
    json(t.run(&db(&[
        "instruct",
        &id,
        "1",
        "worker: impl-x",
        "--by",
        "orchestrator",
    ])));
    let sent = json(t.run(&db(&["message", &id, "2", "please also check the docs"])));
    assert_eq!(sent["pending_message"], true);
    assert_eq!(sent["agent_turn"], true);

    let shown = json(t.run(&db(&["show", &id, "--with", "conversation"])));
    let through = shown["conversation"][0]["id"].as_i64().unwrap().to_string();
    assert_eq!(shown["conversation"][0]["delivered_to"], Value::Null);
    let delivered = json(t.run(&db(&[
        "message-delivered",
        &id,
        &through,
        "impl-x",
        "--by",
        "orchestrator",
    ])));
    assert_eq!(delivered["pending_message"], false);
    // Delivery does not hand the turn back; the agent still owes a reply.
    assert_eq!(delivered["agent_turn"], true);
    assert_eq!(delivered["revision"], 3);
    let shown = json(t.run(&db(&["show", &id, "--with", "conversation"])));
    assert_eq!(shown["conversation"][0]["delivered_to"], "impl-x");
    fails(
        t.run(&db(&["message-delivered", &id, &through, ""])),
        "recipient",
    );
    fails(
        t.run(&db(&["message-delivered", "99", "1", "impl-x"])),
        "99",
    );

    // A handback gives the turn back; so does an agent's reply.
    let back = json(t.run(&db(&[
        "handback",
        &id,
        "3",
        "choose a name",
        "--by",
        "impl-x",
    ])));
    assert_eq!(back["agent_turn"], false);
    let again = json(t.run(&db(&["message", &id, "4", "call it turn-flow"])));
    assert_eq!(again["agent_turn"], true);
    let replied = json(t.run(&db(&[
        "reply", &id, "5", "--as", "agent", "done", "--by", "impl-x",
    ])));
    assert_eq!(replied["agent_turn"], false);
    assert_eq!(replied["pending_message"], true);
}

#[cfg(unix)]
#[test]
fn implementation_worker_isolates_git_routes_permissions_and_steers_only_confirmed_messages() {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let temp = Temp::new();
    let root = temp.0.canonicalize().unwrap();
    let repo = root.join("sample repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .env_clear()
            .env("HOME", &root)
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    };
    git(&["init", "-q"]);
    fs::write(repo.join("file"), "base").unwrap();
    git(&["add", "file"]);
    git(&["commit", "-qm", "fixture"]);
    fs::write(repo.join("file"), "private changes").unwrap();
    let exe = root.join("fake-codex");
    fs::write(&exe,r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
def send(**v):
    print(json.dumps(v),flush=True)
def receive():
    return json.loads(input())
assert sys.argv[1]=="app-server"
assert receive()["method"]=="initialize"
send(id=1,result={})
assert receive()["method"]=="initialized"
msg=receive()
p=msg["params"]
thread="01892af6-8270-7ced-86c1-929b50dadcb5"
assert p["cwd"]==os.getcwd() and p["sandbox"]=="workspace-write" and p["approvalPolicy"]=="on-request"
send(id=2,result=dict(thread=dict(id=thread),cwd=os.getcwd(),approvalPolicy="on-request",approvalsReviewer="user",sandbox=dict(type="workspaceWrite",networkAccess=False,writableRoots=[])))
msg2=receive()
assert msg2["method"]=="turn/start" and msg2["params"]["sandboxPolicy"]["networkAccess"]==False
send(id=3,result={"turn":{"id":"turn"}})
ctx=dict(threadId=thread,turnId="turn")
if msg["method"]=="thread/start":
    assert Path("file").read_text()=="base"
    params=dict(**ctx,itemId="item",command="echo **literal**",cwd=os.getcwd())
    method="item/commandExecution/requestApproval"
    send(method=method,id=9,params=dict(params,turnId="wrong"))
    assert receive()=={"id":9,"result":{"decision":"decline"}}
    send(method=method,id=10,params=params)
    assert receive()=={"id":10,"result":{"decision":"accept"}}
    send(method=method,id=11,params=dict(params,itemId="another"))
    assert receive()=={"id":11,"result":{"decision":"decline"}}
    request={"network":{"enabled":True},"fileSystem":None}
    send(method="item/permissions/requestApproval",id=12,params=dict(**ctx,itemId="network",permissions=request))
    replies=[receive(),receive()]
    assert {"id":12,"result":{"permissions":request,"scope":"turn"}} in replies
    msg=next(v for v in replies if "method" in v)
    assert msg["method"]=="turn/steer"
    params=msg["params"]
    assert params["expectedTurnId"]=="turn" and params["threadId"]==thread
    assert params["input"][0]["text"]=="extra"
    Path("file").write_text("implemented")
    send(id=msg["id"],result={"turnId":"turn"})
else:
    assert msg["method"]=="thread/resume" and p["threadId"]==thread
    assert Path("file").read_text()=="implemented"
    Path("file").write_text("resumed")
send(method="item/completed",params=dict(**ctx,item={"type":"agentMessage","text":"done"}))
send(method="turn/completed",params={"threadId":thread,"turn":{"id":"turn","status":"completed"}})
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let cfg = serde_json::json!({"provider":"codex","executable":exe,"workspace":repo,"background":true,
        "workspaces":[{"name":"example","path":repo,"worktree":true,"worker":true}]});
    fs::write(root.join("settings"), cfg.to_string()).unwrap();
    let call = |args: &[&str]| temp.run(&db(args));
    json(call(&["add", "example", "--meta", "workspace=example"]));
    json(call(&["message", "1", "1", "implementation test"]));
    let preview = json(call(&["agent-preview", "1", "settings"]));
    assert_eq!(preview["permission_mode"], "workspace-write");
    let checkout = PathBuf::from(preview["workspace"].as_str().unwrap());
    assert!(!checkout.exists());
    let start = |rev: &str| json(call(&["agent-run", "1", rev, "settings", "--send"]));
    assert_eq!(start("2")["state"], "running");
    let wait = |question: Option<i64>| {
        let begin = Instant::now();
        loop {
            let run = json(call(&["agent-status", "1"]));
            if let Some(id) = question {
                let qs = json(call(&["questions"]));
                if qs[0]["id"] == id {
                    return qs[0].clone();
                }
            } else if run["state"] == "review" {
                return run;
            }
            assert!(
                begin.elapsed() < Duration::from_secs(15) && run["state"] == "running",
                "{run}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let q = wait(Some(1));
    assert_eq!(q["run_id"], 1);
    assert!(q["body"].as_str().unwrap().contains("echo **literal**"));
    fails(call(&["questions", "1", "1"]), "TUI");
    // Simulate the TUI's recorded decision inside this synthetic database.
    let conn = rusqlite::Connection::open(root.join("agent.db")).unwrap();
    conn.execute(
        "UPDATE local_question SET answer_option=1,answered_at=created_at WHERE id=1",
        [],
    )
    .unwrap();
    wait(Some(2));
    assert!(call(&["questions", "2", "2"]).status.success());
    assert!(
        wait(Some(3))["title"]
            .as_str()
            .unwrap()
            .contains("ターン終了まで")
    );
    conn.execute(
        "UPDATE local_question SET answer_option=1,answered_at=created_at WHERE id=3",
        [],
    )
    .unwrap();
    json(call(&["message", "1", "2", "extra"]));
    let steer = json(call(&["agent-preview", "1", "settings"]));
    assert_eq!(steer["prompt"], "extra");
    assert_eq!(steer["steer"], true);
    assert_eq!(start("3")["id"], 1);
    let finished = wait(None);
    assert_eq!(
        fs::read_to_string(repo.join("file")).unwrap(),
        "private changes"
    );
    assert_eq!(
        fs::read_to_string(checkout.join("file")).unwrap(),
        "implemented"
    );
    assert_eq!(json(call(&["conversation", "1"]))[1]["run_id"], 1);
    json(call(&["message", "1", "4", "continue"]));
    assert_eq!(
        json(call(&["agent-preview", "1", "settings"]))["resume_session"],
        finished["session_id"]
    );
    start("5");
    wait(None);
    assert_eq!(
        fs::read_to_string(checkout.join("file")).unwrap(),
        "resumed"
    );
    assert_eq!(
        fs::read_to_string(repo.join("file")).unwrap(),
        "private changes"
    );

    // Do not switch back or start the agent after the user changes branches.
    git(&["-C", checkout.to_str().unwrap(), "switch", "-c", "personal"]);
    json(call(&["message", "1", "6", "continue again"]));
    start("7");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let run = json(call(&["agent-status", "1"]));
        if run["state"] != "running" {
            assert_eq!(run["state"], "failed");
            assert!(
                run["result"]
                    .as_str()
                    .unwrap()
                    .contains("refusing to overwrite")
            );
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(checkout.join("file")).unwrap(),
        "resumed"
    );
}

#[cfg(unix)]
#[test]
fn claude_hooks_relay_only_this_runs_permission_and_progress() {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let temp = Temp::new();
    let root = temp.0.canonicalize().unwrap();
    let exe = root.join("claude");
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(
        &exe,
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys, shlex
sys.stdin.read()
assert os.environ["LAZYGTD_WORKER_HOOKS"]=="1"
hooks=json.loads(sys.argv[sys.argv.index("--settings")+1])["hooks"]
def call(event):
    cmd=shlex.split(hooks[event][0]["hooks"][0]["command"])
    payload={"hook_event_name":event,"tool_name":"Bash","tool_input":{"command":"test fixture"}}
    return json.loads(subprocess.check_output(cmd,input=json.dumps(payload),text=True))
assert call("PostToolUse")=={}
assert call("PermissionRequest")["hookSpecificOutput"]["decision"]["behavior"]=="deny"
print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":"refused"}))
"#,
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        root.join("cfg"),
        serde_json::json!({"provider":"claude","mode":"trusted","worker_hooks":true,
        "workspace":project,"executable":exe})
        .to_string(),
    )
    .unwrap();
    let call = |args: &[&str]| temp.run(&db(args));
    json(call(&["add", "task"]));
    json(call(&["message", "1", "1", "test"]));
    let cmd = Command::new(env!("CARGO_BIN_EXE_lazygtd"))
        .current_dir(&root)
        .env_clear()
        .env("HOME", &root)
        .args(db(&["agent-run", "1", "2", "cfg", "--send"]))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let begin = Instant::now();
    loop {
        let q = json(call(&["questions"]));
        if q[0]["run_id"] == 1 {
            assert!(q[0]["body"].as_str().unwrap().contains("test fixture"));
            break;
        }
        assert!(begin.elapsed() < Duration::from_secs(12));
        std::thread::sleep(Duration::from_millis(50));
    }
    fails(call(&["questions", "1", "1"]), "TUI");
    assert!(call(&["questions", "1", "2"]).status.success());
    assert_eq!(json(cmd.wait_with_output().unwrap())["result"], "refused");
}
