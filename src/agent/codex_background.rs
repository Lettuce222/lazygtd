//! Keep the normal Codex stdin/JSON protocol in a separate lazygtd process.
//! The parent reserves the run before returning. Only the worker it starts
//! can take that reservation, and no command or prompt is read from argv.
use super::*;
use crate::{
    reexec,
    store::{AgentRun, Sqlite},
};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
struct Job {
    item: i64,
    run: i64,
    input_digest: [u8; 32],
    executable: reexec::Stamp,
    config: Value,
    plan: Option<worktree::Plan>,
}

fn handle(pid: u32, worker: bool) -> String {
    let prefix = if worker { "worker" } else { "codex" };
    format!("{prefix}-{pid}")
}

pub(super) fn start(
    store: &mut dyn Store,
    item: i64,
    run: i64,
    config: &Config,
    expected: Option<&str>,
) -> Result<Option<AgentRun>> {
    let db = store
        .db_path()
        .ok_or("background runs need a database file")?
        .canonicalize()?;
    let input = store.run_input(run)?;
    if expected.is_some_and(|approved| approved != input) {
        return Err("frozen outbound prompt differs from preview; not sent".into());
    }
    // Send the resolved launch over a private pipe. Never reopen a user
    // configuration file which could have changed since confirmation.
    let job = Job {
        item,
        run,
        input_digest: Sha256::digest(input).into(),
        executable: reexec::stamp(&config.executable).ok_or("missing Codex executable")?,
        plan: config.plan.clone(),
        config: serde_json::json!({
            "provider": "codex", "executable": config.executable,
            "workspace": config.workspace, "model": config.model, "mode": config.mode,
            "session_mode": config.session_mode, "resume_session": config.resume_session,
            "permission_mode": config.permission_mode, "inherit_env": config.inherit_env,
            "allow_file_reads": config.allow_file_reads, "background": true,
        }),
    };
    let mut launcher = config.clone();
    if let Some(plan) = &config.plan {
        launcher.workspace = plan.repo.clone();
    }
    launcher.verify_launch_paths()?;
    let bytes = serde_json::to_vec(&job)?;
    let mut cmd = launcher.environment(Command::new(env::current_exe()?));
    cmd.arg("--internal-codex-worker")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe. Leave the launching terminal's
        // session before exec so closing it does not hang up the worker.
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()?;
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000008 | 0x00000200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    }
    let mut child = cmd.spawn()?;
    let mut pipe = child.stdin.take().expect("piped worker input");
    let started = (|| -> Result<_> {
        store.bind_background(run, &handle(child.id(), job.plan.is_some()))?;
        store.progress(run, "background")?;
        let snapshot = store.latest_run(item)?;
        pipe.write_all(&bytes)?;
        Ok(snapshot)
    })();
    drop(pipe);
    // Reap the worker while the desk stays open. Closing the desk or
    // finishing agent-run does not wait for it.
    thread::spawn(move || {
        let _ = child.wait();
    });
    started
}

pub(crate) fn worker(db: &Path) -> Result<()> {
    let job: Job = serde_json::from_reader(io::stdin().lock().take(128 * 1024))?;
    let mut store = Sqlite::open(db)?;
    let reservation = store
        .background_run(job.item, job.run)?
        .ok_or("missing Codex background reservation")?;
    if !reservation.running
        || reservation.provider != "codex"
        || reservation.handle.as_deref() != Some(&handle(std::process::id(), job.plan.is_some()))
    {
        return Err("Codex background reservation does not belong to this process".into());
    }
    let prepare = || -> Result<_> {
        if let Some(plan) = &job.plan {
            if job.config["workspace"].as_str() != plan.path.to_str() {
                return Err("worker directory mismatch".into());
            }
            plan.prepare(db, job.item, !job.config["resume_session"].is_null())?;
        }
        let config = Config::from_file(serde_json::from_value(job.config)?)?;
        if !matches!(config.provider, Provider::Codex)
            || !config.background
            || reexec::stamp(&config.executable) != Some(job.executable)
        {
            return Err("Codex executable changed after confirmation".into());
        }
        let input = store.run_input(job.run)?;
        if <[u8; 32]>::from(Sha256::digest(&input)) != job.input_digest {
            return Err("background prompt changed; not sent".into());
        }
        let cmd = config.command()?;
        Ok((config, cmd, input))
    };
    let (config, cmd, input) = match prepare() {
        Ok(prepared) => prepared,
        Err(error) => {
            store.finish_run(job.run, "failed", &error.to_string())?;
            return Err(error);
        }
    };
    if let Some(plan) = job.plan {
        let outcome = implementation::run(&mut store, job.item, job.run, &config, &plan, &input);
        match outcome {
            Ok((reply, session)) => {
                let report = format!("{reply}\n\n{}", plan.report());
                if let Err(e) = store.finish_run_scoped(job.run, "review", &report, Some(&session))
                {
                    store.finish_run(job.run, "failed", &e.to_string())?;
                    return Err(e.into());
                }
            }
            Err(e) => store.finish_run(job.run, "failed", &format!("{e}\n\n{}", plan.report()))?,
        }
        return Ok(());
    }
    foreground(
        &mut store,
        job.item,
        job.run,
        cmd,
        &config,
        config.session_request()?,
        Some(&input),
    )?;
    Ok(())
}
