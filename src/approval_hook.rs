//! Hand an approval given in the TUI to the user's own `on_approval`
//! command. lazygtd does not interpret the approval; the user's hooks own
//! what an approval allows. Only the TUI calls this, never the CLI.
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::questions::{Choice, Question};

const TIMEOUT: Duration = Duration::from_secs(30);

/// What the hook returned: its exit code (None if it did not exit normally)
/// and a line for the question's details.
pub struct Outcome {
    pub status: Option<i64>,
    pub note: String,
}

/// The JSON given to the hook on standard input.
pub fn payload(question: &Question, choice: &Choice, token: &str) -> Value {
    json!({
        "question": question.id,
        "kind": question.kind,
        "item_id": question.item_id,
        "run_id": question.run_id,
        "title": question.title,
        "body": question.body,
        "choice": {"id": choice.id, "label": choice.label},
        "command": question.command,
        "draft_path": question.draft_path,
        "draft_sha256": question.draft_sha256,
        "destination": question.destination,
        "action": question.action,
        "token": token,
    })
}

/// A fresh one-time token. It is also written to a file only the owner can
/// read, whose path the hook gets in `LAZYGTD_APPROVAL_TOKEN_FILE`; a hook
/// that finds the same token in both knows the TUI made this call.
fn token() -> io::Result<String> {
    let mut bytes = [0_u8; 32];
    #[cfg(unix)]
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    #[cfg(not(unix))]
    {
        use sha2::{Digest, Sha256};
        let seed = format!(
            "{:?}{}{:p}",
            std::time::SystemTime::now(),
            std::process::id(),
            &bytes
        );
        bytes.copy_from_slice(&Sha256::digest(seed.as_bytes()));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The first line the hook wrote to standard error, shortened and with
/// control and format characters shown as code points.
fn reason(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut out = crate::render::reveal(line);
    if out.chars().count() > 200 {
        out = out.chars().take(200).collect::<String>() + "…";
    }
    Some(out)
}

pub fn call(hook: &Path, question: &Question, choice: &Choice) -> Outcome {
    match run(hook, question, choice) {
        Ok((Some(0), _)) => Outcome {
            status: Some(0),
            note: "on_approval に渡しました（終了コード 0）".into(),
        },
        Ok((code, stderr)) => Outcome {
            status: code.map(i64::from),
            note: format!(
                "on_approval が失敗しました（終了コード {}{}）。承認は書けていません",
                code.map_or_else(|| "なし".into(), |c| c.to_string()),
                reason(&stderr)
                    .map(|r| format!("、{r}"))
                    .unwrap_or_default()
            ),
        },
        Err(e) => Outcome {
            status: None,
            note: format!("on_approval を呼べませんでした（{e}）。承認は書けていません"),
        },
    }
}

/// The most of the hook's standard error kept for the reason line.
const STDERR_MAX: u64 = 4096;

fn run(hook: &Path, question: &Question, choice: &Choice) -> io::Result<(Option<i32>, Vec<u8>)> {
    crate::agent::executable_metadata(hook).map_err(|e| io::Error::other(e.to_string()))?;
    let dir = tempfile::Builder::new()
        .prefix("lazygtd-approval-")
        .tempdir()?;
    let token = token()?;
    let token_file = dir.path().join("token");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&token_file)?.write_all(token.as_bytes())?;
    let input = serde_json::to_vec(&payload(question, choice, &token))?;
    let mut child = Command::new(hook)
        .env("LAZYGTD_APPROVAL_TOKEN_FILE", &token_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = thread::spawn(move || stdin.write_all(&input));
    let mut stderr = child.stderr.take().expect("piped stderr");
    // Keep the head and drain the rest, so a chatty hook never blocks on a full pipe.
    let reader = thread::spawn(move || {
        let mut head = Vec::new();
        let _ = (&mut stderr).take(STDERR_MAX).read_to_end(&mut head);
        let _ = io::copy(&mut stderr, &mut io::sink());
        head
    });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "30 秒で終わりませんでした",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let _ = writer.join();
    let stderr = reader.join().unwrap_or_default();
    // The token directory is removed here, after the hook has exited.
    drop(dir);
    Ok((status.code(), stderr))
}
