use crate::{
    sessions,
    store::{Item, Store},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
mod codex_background;
mod implementation;
pub(crate) mod worker_hook;
mod worktree;
pub(crate) use codex_background::worker as codex_worker;
use std::{
    env,
    ffi::OsString,
    fs::{self, File, Metadata},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Provider {
    Codex,
    Claude,
    /// An explicitly trusted executable. stdin is the prompt, stdout the report.
    Command,
}

impl Provider {
    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Command => "command",
        }
    }

    fn command(self, executable: &Path, launch: &Launch<'_>) -> Command {
        let mut cmd = Command::new(executable);
        let trusted = launch.mode == LaunchMode::Trusted;
        match (self, trusted) {
            (Self::Command, _) => {
                cmd.args(launch.args);
                return cmd;
            }
            (Self::Codex, false) => cmd.args([
                "-a",
                "never",
                "exec",
                "--json",
                "--ignore-user-config",
                "--disable",
                "hooks",
                "--disable",
                "plugins",
                "--disable",
                "apps",
                "-c",
                "mcp_servers={}",
                "-c",
                "web_search=\"disabled\"",
                "-c",
                "model_provider=\"openai\"",
                "-c",
                "shell_environment_policy.inherit=\"none\"",
                "-c",
                "shell_environment_policy.ignore_default_excludes=false",
                "-c",
                "project_doc_max_bytes=0",
                "-c",
                "skills.bundled.enabled=false",
                "-c",
                "skills.include_instructions=false",
                "-c",
                "features.skill_mcp_dependency_install=false",
                "-c",
                "features.shell_snapshot=false",
                "--sandbox",
                "read-only",
                "--skip-git-repo-check",
                "--color",
                "never",
            ]),
            // Trusted launches read the user's normal configuration. Only the
            // protocol flags lazygtd needs to read the result are fixed.
            (Self::Codex, true) => cmd.args([
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--color",
                "never",
            ]),
            (Self::Claude, false) => cmd.args([
                "-p",
                "--verbose",
                "--safe-mode",
                "--output-format",
                "stream-json",
                "--permission-mode",
                "default",
                "--setting-sources",
                "",
                "--tools",
                if launch.allow_file_reads {
                    "Read,Glob,Grep"
                } else {
                    ""
                },
                "--strict-mcp-config",
                "--mcp-config",
                "{\"mcpServers\":{}}",
                "--disallowedTools",
                "mcp__*",
            ]),
            (Self::Claude, true) => match launch.background {
                // The session keeps running after the command returns; the
                // result is read from the CLI's session list and transcript.
                Some(name) => cmd.args([
                    "--bg",
                    "--name",
                    name,
                    "--permission-mode",
                    launch.permission_mode.unwrap_or("default"),
                ]),
                None => cmd.args([
                    "-p",
                    "--verbose",
                    "--output-format",
                    "stream-json",
                    "--permission-mode",
                    launch.permission_mode.unwrap_or("default"),
                ]),
            },
        };
        if matches!(self, Self::Codex) && !trusted && !launch.allow_file_reads {
            cmd.args([
                "-c",
                "features.shell_tool=false",
                "-c",
                "features.view_image=false",
            ]);
        }
        if trusted {
            if let (Self::Codex, Some(sandbox)) = (self, launch.permission_mode) {
                cmd.args(["--sandbox", sandbox]);
            }
            if let (Self::Claude, Some(rules)) = (self, launch.rules_file) {
                cmd.arg("--append-system-prompt-file").arg(rules);
            }
        }
        if let Some(model) = launch.model {
            cmd.args(["--model", model]);
        }
        if let (Self::Claude, Some(name)) = (self, launch.worktree) {
            cmd.args(["--worktree", name]);
        }
        if matches!(self, Self::Codex) {
            // The resume command otherwise inherits the previous workspace.
            cmd.arg("-C").arg(launch.workspace);
            if launch.session_mode == SessionMode::Ephemeral {
                cmd.arg("--ephemeral");
            }
            if let Some(id) = launch.resume {
                cmd.args(["resume", id]);
            }
            cmd.arg("-");
        } else {
            if launch.session_mode == SessionMode::Ephemeral {
                cmd.arg("--no-session-persistence");
            }
            if let Some(id) = launch.resume {
                cmd.args(["--resume", id]);
            }
        }
        cmd
    }

    /// Permission modes a trusted launch may request. Modes that skip the
    /// CLI's own permission checks entirely are not offered.
    fn permission_modes(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["read-only", "workspace-write"],
            Self::Claude => &["default", "acceptEdits", "plan", "auto", "dontAsk"],
            Self::Command => &[],
        }
    }

    fn settings_read(self) -> &'static str {
        match self {
            Self::Command => "指定したコマンドの設定に従います",
            Self::Codex => {
                "CLIの既定（ユーザーとプロジェクトのconfig.toml、hooks、MCP、スキル、AGENTS.md）"
            }
            Self::Claude => {
                "CLIの既定（ユーザー・プロジェクト・ローカルのsettings、hooks、MCP、スキル、CLAUDE.md）"
            }
        }
    }

    fn credential_name(self) -> Option<&'static str> {
        match self {
            Self::Codex => Some("OPENAI_API_KEY"),
            Self::Claude => Some("ANTHROPIC_API_KEY"),
            Self::Command => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum SessionMode {
    #[default]
    Ephemeral,
    Persist,
}

/// How much of the user's own CLI setup a launch uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum LaunchMode {
    /// Read-only tools, no user hooks/MCP/skills, narrowed environment.
    #[default]
    Readonly,
    /// The official CLI with the user's normal settings. What it may write,
    /// push or post is decided by those settings, not by lazygtd.
    Trusted,
}

struct Launch<'a> {
    args: &'a [String],
    mode: LaunchMode,
    model: Option<&'a str>,
    allow_file_reads: bool,
    permission_mode: Option<&'a str>,
    rules_file: Option<&'a Path>,
    workspace: &'a Path,
    session_mode: SessionMode,
    resume: Option<&'a str>,
    /// Session name for a background launch (Claude Code `--bg`).
    background: Option<&'a str>,
    /// Git worktree name for Claude Code `--worktree`.
    worktree: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    provider: Provider,
    args: Option<Vec<String>>,
    executable: PathBuf,
    workspace: PathBuf,
    model: Option<String>,
    #[serde(default)]
    mode: LaunchMode,
    #[serde(default)]
    allow_file_reads: bool,
    permission_mode: Option<String>,
    rules_file: Option<PathBuf>,
    #[serde(default)]
    inherit_env: bool,
    #[serde(default)]
    session_mode: SessionMode,
    resume_session: Option<String>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    worker_hooks: bool,
    max_parallel: Option<usize>,
    #[serde(default)]
    workspaces: Vec<WorkspaceFile>,
    on_approval: Option<PathBuf>,
    dispatcher_item: Option<i64>,
    #[serde(default)]
    dispatcher_auto: bool,
    #[serde(default)]
    inbox_review: bool,
    #[serde(default = "enabled")]
    confirm_send: bool,
    /// A display name for the agent in item details.
    name: Option<String>,
}

fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceFile {
    name: String,
    path: PathBuf,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    worker: bool,
}

/// A workspace an item may choose by name (`meta ID REV workspace NAME`).
#[derive(Clone, Debug)]
struct Candidate {
    name: String,
    path: PathBuf,
    worktree: bool,
}

/// Upper bound for workspace candidates in one configuration.
const MAX_WORKSPACES: usize = 32;

#[derive(Clone)]
pub struct Config {
    provider: Provider,
    args: Vec<String>,
    executable: PathBuf,
    executable_metadata: Metadata,
    workspace: PathBuf,
    model: Option<String>,
    mode: LaunchMode,
    allow_file_reads: bool,
    permission_mode: Option<String>,
    rules_file: Option<PathBuf>,
    inherit_env: bool,
    session_mode: SessionMode,
    resume_session: Option<String>,
    background: bool,
    worker_hooks: bool,
    max_parallel: usize,
    /// Where Claude Code keeps transcripts (`projects/*/<session>.jsonl`).
    claude_home: Option<PathBuf>,
    default_workspace: PathBuf,
    /// Called when an approval or send question is approved in the TUI.
    on_approval: Option<PathBuf>,
    /// The item that is told about new inbox items, and whether the TUI
    /// sends without the confirmation screen.
    dispatcher_item: Option<i64>,
    dispatcher_auto: bool,
    pub inbox_review: bool,
    /// Whether words just written in the TUI wait on the confirmation screen.
    pub confirm_send: bool,
    name: Option<String>,
    workspaces: Vec<Candidate>,
    /// Set once the configuration is resolved for an item.
    workspace_name: Option<String>,
    worktree: Option<String>,
    plan: Option<worktree::Plan>,
}

/// Upper bound for `max_parallel`.
const MAX_PARALLEL: usize = 16;

const SESSION_WARNING: &str = "保存型: CLIの既定プロフィールに履歴を保存します。再開時は、今回の入力以外に以前の会話やツール出力も送信対象になり得ます。";
pub const TRUST_WARNING: &str = "実験機能: 公式CLIと信頼できる環境のみ。CLIや管理設定はプレビューにない情報を読み取り、送信できる場合があります。";
pub const TRUSTED_WARNING: &str = "信頼する起動: あなたの普通の設定で公式CLIを起動します。書く・pushする・外に出す操作ができるかは、CLIの権限の設定とあなたのhooksで決まります。lazygtdは隔離しません。";
const COMMAND_WARNING: &str = "信頼する起動: 指定したコマンドはあなたの権限で動き、ファイルの変更や外部送信ができます。lazygtdは隔離しません。";

/// Accept a rules file only if it is a regular local file that nobody but
/// its owner (the current user) can change.
fn rules_file(path: &Path) -> Result<PathBuf> {
    if !local_launch_path(path) {
        return Err(
            "rules_file must be an absolute local path without display control characters".into(),
        );
    }
    let path = path.canonicalize()?;
    if !local_launch_path(&path) {
        return Err("rules_file resolves to an unsafe or non-local path".into());
    }
    let metadata = fs::metadata(&path)?;
    if !metadata.is_file() {
        return Err("rules_file must be a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { geteuid() };
        if metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
            return Err("rules_file must be owned by you and not writable by group or other users (chmod go-w)".into());
        }
    }
    Ok(path)
}

fn workspace_dir(path: &Path) -> Result<PathBuf> {
    if !local_launch_path(path) || !path.is_dir() {
        return Err("agent workspace must be an existing absolute local directory".into());
    }
    let workspace = path.canonicalize()?;
    if !local_launch_path(&workspace) {
        return Err("agent workspace resolves to an unsafe or non-local path".into());
    }
    Ok(workspace)
}

fn display_safe(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    })
}

fn local_launch_path(path: &Path) -> bool {
    if !path.is_absolute() || !display_safe(&path.to_string_lossy()) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    true
}

/// Check an `on_approval` hook (from the agent config or `--on-approval`)
/// the same way as an agent executable, and return its canonical path.
pub(crate) fn approval_hook_path(path: &Path) -> Result<PathBuf> {
    if !local_launch_path(path) {
        return Err("on_approval must be an absolute local path to an executable".into());
    }
    let path = path.canonicalize()?;
    executable_metadata(&path)?;
    Ok(path)
}

pub(crate) fn executable_metadata(path: &Path) -> Result<Metadata> {
    if !local_launch_path(path) {
        return Err(
            "agent executable must be an absolute local path without display control characters"
                .into(),
        );
    }
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err("agent executable must be an installed regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o111 == 0 || mode & 0o6022 != 0 {
            return Err("agent executable must be executable, non-set-id, and not writable by group or other users".into());
        }
    }
    #[cfg(windows)]
    if !path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("exe"))
    {
        return Err("agent executable must be a native .exe, not a shell script or shim".into());
    }
    Ok(metadata)
}

const COMMON_ENV: &[&str] = &[
    "HOME",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "PROGRAMDATA",
    "SYSTEMROOT",
    "WINDIR",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_RUNTIME_DIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
];

fn controlled_env(
    provider: Provider,
    get: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, OsString)> {
    let mut kept = COMMON_ENV
        .iter()
        .copied()
        .chain(provider.credential_name())
        .filter_map(|name| get(name).map(|value| (name, value)))
        .collect::<Vec<_>>();
    // Never give providers an inherited PATH, proxies, endpoint overrides,
    // shell-startup hooks, dynamic-loader injection, or another service's key.
    #[cfg(unix)]
    {
        kept.push((
            "PATH",
            "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/opt/homebrew/bin".into(),
        ));
        kept.push(("SHELL", "/bin/sh".into()));
    }
    #[cfg(windows)]
    if let Some(root) = get("SYSTEMROOT")
        .map(PathBuf::from)
        .filter(|p| local_launch_path(p))
        && let Ok(path) = env::join_paths([root.join("System32"), root.clone()])
    {
        kept.push(("PATH", path));
    }
    kept
}

impl Config {
    pub fn worker_names(&self) -> impl Iterator<Item = &str> {
        self.workspaces
            .iter()
            .filter(|w| w.worktree && matches!(self.provider, Provider::Codex))
            .map(|w| w.name.as_str())
    }

    pub fn destination(&self) -> String {
        format!(
            "{}{} / {} / {}{}{} / {}{}",
            self.provider.name(),
            if self.trusted() { " (trusted)" } else { "" },
            match self.provider {
                Provider::Command => self.name.as_deref().unwrap_or("stdin → stdout"),
                _ => self.model.as_deref().unwrap_or("default model"),
            },
            self.workspace_name
                .as_ref()
                .map(|name| format!("{name}: "))
                .unwrap_or_default(),
            self.workspace.display(),
            self.worktree
                .as_ref()
                .map(|name| format!(" (worktree {name})"))
                .unwrap_or_default(),
            self.executable.display(),
            self.resume_session
                .as_ref()
                .map(|id| format!(" / resume {id}"))
                .unwrap_or_else(|| if self.session_mode == SessionMode::Persist {
                    " / new persistent session".into()
                } else {
                    String::new()
                }),
        )
    }

    pub fn allow_file_reads(&self) -> bool {
        self.allow_file_reads
    }

    pub fn trusted(&self) -> bool {
        self.mode == LaunchMode::Trusted
    }

    fn mode_name(&self) -> &'static str {
        if self.trusted() {
            "trusted"
        } else {
            "read-only"
        }
    }

    /// Lines shown before every launch: the preview, the TUI confirmation and
    /// `agent-preview` all use this, so a trusted launch is never silent.
    pub fn launch_summary(&self) -> String {
        let background = if self.background {
            let method = match self.provider {
                Provider::Codex if self.plan.is_some() => "Codex 実装 worker・許可はこの画面で確認",
                Provider::Codex => "lazygtd が codex exec の結果を記録",
                _ => "claude agents の一覧で完了を確認",
            };
            format!(
                "\nバックグラウンド: 有効（同時に {} 件まで。{method}）",
                self.max_parallel
            )
        } else {
            String::new()
        };
        if !self.trusted() {
            let reads = if self.allow_file_reads {
                "有効"
            } else {
                "無効を要求"
            };
            return format!("CLIのファイル読み取り: {reads}{background}");
        }
        let environment = if self.inherit_env {
            "起動した端末のものをすべて引き継ぐ"
        } else {
            "絞って渡す"
        };
        let hooks = if self.worker_hooks {
            "\nworker hooks: 許可の確認と進捗を lazygtd に渡す"
        } else {
            ""
        };
        let permission = match (self.provider, self.permission_mode.as_deref()) {
            (Provider::Command, _) => {
                return format!(
                    "引数: {}\n環境変数: {environment}",
                    serde_json::json!(self.args)
                );
            }
            (Provider::Claude, mode) => format!("--permission-mode {}", mode.unwrap_or("default")),
            (Provider::Codex, Some(mode)) => format!("--sandbox {mode}"),
            (Provider::Codex, None) => "CLIの設定のまま".into(),
        };
        format!(
            "{TRUSTED_WARNING}\n読む設定: {}\n権限: {permission}\n決まりのファイル: {}\n環境変数: {environment}{background}{hooks}",
            self.provider.settings_read(),
            self.rules_file
                .as_ref()
                .map_or_else(|| "無し".into(), |path| path.display().to_string()),
        )
    }

    pub fn history_warning(&self) -> Option<&'static str> {
        (self.session_mode == SessionMode::Persist).then_some(SESSION_WARNING)
    }

    fn session_request(&self) -> Result<Option<sessions::Request<'_>>> {
        if self.session_mode == SessionMode::Ephemeral {
            return Ok(None);
        }
        Ok(Some(sessions::Request {
            workspace: self
                .workspace
                .to_str()
                .ok_or("native session workspace must be valid Unicode")?,
            expected: self.resume_session.as_deref(),
        }))
    }

    /// Only the private work profile can opt into a default. Never search
    /// the current directory, project or the parent of an arbitrary --db.
    pub fn work_default(path: &Path) -> Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
            Ok(meta) if !meta.is_file() => {
                return Err(
                    "default agent.json must be a regular file; use --no-agent to skip it".into(),
                );
            }
            _ => {}
        }
        rules_file(path)
            .and_then(|p| Self::load(&p))
            .map(Some)
            .map_err(|e| {
                format!(
                    "{}: {e}; use --no-agent to skip this configuration",
                    path.display()
                )
                .into()
            })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?.take(16385).read_to_end(&mut bytes)?;
        if bytes.len() > 16384 {
            return Err("agent config exceeds 16 KiB".into());
        }
        Self::from_file(serde_json::from_slice(&bytes)?)
    }

    fn from_file(config: ConfigFile) -> Result<Self> {
        if matches!(config.provider, Provider::Command) {
            if config.mode != LaunchMode::Trusted {
                return Err("provider: command requires mode: trusted".into());
            }
            if config.session_mode != SessionMode::Ephemeral
                || config.model.is_some()
                || config.permission_mode.is_some()
                || config.rules_file.is_some()
            {
                return Err("command supports only ephemeral runs without model, permission_mode or rules_file; use args for CLI options".into());
            }
            if config.args.iter().flatten().any(|arg| !display_safe(arg)) {
                return Err("command args cannot contain display control characters".into());
            }
        } else if config.args.is_some() {
            return Err("args requires provider: command".into());
        }
        if let Some(id) = &config.resume_session {
            if config.session_mode != SessionMode::Persist {
                return Err("resume_session requires session_mode: persist".into());
            }
            if !sessions::valid_id(id) {
                return Err("resume_session must be a canonical lowercase UUID".into());
            }
        }
        if config.worker_hooks
            && (cfg!(windows)
                || !matches!(config.provider, Provider::Claude)
                || config.mode != LaunchMode::Trusted)
        {
            return Err("worker_hooks requires trusted Claude Code on Unix".into());
        }
        let workspace = workspace_dir(&config.workspace)?;
        if config.workspaces.len() > MAX_WORKSPACES {
            return Err(format!("workspaces allows up to {MAX_WORKSPACES} candidates").into());
        }
        let mut workspaces: Vec<Candidate> = Vec::new();
        for candidate in &config.workspaces {
            if !crate::planning::valid_workspace_name(&candidate.name) {
                return Err(
                    "workspace names use 1-64 ASCII letters, digits, '.', '_' or '-'".into(),
                );
            }
            if workspaces.iter().any(|c| c.name == candidate.name) {
                return Err(format!("workspace {} is listed twice", candidate.name).into());
            }
            if candidate.worker
                && (!candidate.worktree || !matches!(config.provider, Provider::Codex))
            {
                return Err("worker requires a Codex worktree".into());
            }
            if candidate.worktree && matches!(config.provider, Provider::Codex) {
                if !config.background
                    || config.resume_session.is_some()
                    || config.dispatcher_auto
                    || config.permission_mode.as_deref() == Some("read-only")
                    || (!candidate.worker && config.mode != LaunchMode::Trusted)
                {
                    return Err("Codex worktrees need background: true and worker: true or trusted mode; no read-only permission, automatic dispatcher or explicit resume".into());
                }
            } else if candidate.worktree
                && (!matches!(config.provider, Provider::Claude)
                    || config.mode != LaunchMode::Trusted)
            {
                return Err("worktree requires provider: claude and mode: trusted".into());
            }
            // A checkout may be absent on another machine. Never fall back
            // to a different directory for an item that explicitly names it.
            if candidate.worker
                && local_launch_path(&candidate.path)
                && !candidate.path.try_exists()?
            {
                continue;
            }
            workspaces.push(Candidate {
                name: candidate.name.clone(),
                path: workspace_dir(&candidate.path)?,
                worktree: candidate.worktree,
            });
        }
        if let Some(model) = &config.model
            && (model.is_empty()
                || model.len() > 120
                || model.starts_with('-')
                || !model
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@".contains(&b)))
        {
            return Err("invalid model name".into());
        }
        if !local_launch_path(&config.executable) {
            return Err("agent executable must be an absolute path".into());
        }
        let executable = config.executable.canonicalize()?;
        let executable_metadata = executable_metadata(&executable)?;
        match config.mode {
            LaunchMode::Readonly => {
                if config.permission_mode.is_some()
                    || config.rules_file.is_some()
                    || config.inherit_env
                {
                    return Err(
                        "permission_mode, rules_file and inherit_env require mode: trusted".into(),
                    );
                }
            }
            LaunchMode::Trusted => {
                if config.allow_file_reads {
                    return Err("allow_file_reads applies to read-only mode; trusted tools follow your CLI settings".into());
                }
                if let Some(mode) = &config.permission_mode
                    && !config.provider.permission_modes().contains(&mode.as_str())
                {
                    return Err(format!(
                        "permission_mode for {} must be one of: {}",
                        config.provider.name(),
                        config.provider.permission_modes().join(", ")
                    )
                    .into());
                }
                if config.rules_file.is_some() && matches!(config.provider, Provider::Codex) {
                    return Err("rules_file is supported for claude only; put Codex rules in AGENTS.md or your Codex config".into());
                }
            }
        }
        if config.background && !matches!(config.provider, Provider::Codex) {
            if !matches!(config.provider, Provider::Claude) || config.mode != LaunchMode::Trusted {
                return Err(
                    "background requires provider: claude and mode: trusted, or provider: codex"
                        .into(),
                );
            }
            if config.session_mode != SessionMode::Persist {
                return Err(
                    "background sessions are saved by the CLI; set session_mode: persist".into(),
                );
            }
        }
        let max_parallel = match config.max_parallel {
            None => 1,
            Some(_) if !config.background => {
                return Err("max_parallel requires background: true".into());
            }
            Some(n) if (1..=MAX_PARALLEL).contains(&n) => n,
            Some(_) => return Err(format!("max_parallel must be 1 to {MAX_PARALLEL}").into()),
        };
        let claude_home = match config.provider {
            Provider::Claude => crate::progress::claude_home(config.inherit_env),
            _ => None,
        };
        let on_approval = config
            .on_approval
            .as_deref()
            .map(approval_hook_path)
            .transpose()?;
        if let Some(id) = config.dispatcher_item {
            if config.inbox_review {
                return Err("choose either inbox_review or dispatcher_item".into());
            }
            if id < 1 {
                return Err("dispatcher_item must be an item ID".into());
            }
            if config.mode != LaunchMode::Trusted || config.session_mode != SessionMode::Persist {
                return Err(
                    "dispatcher_item requires mode: trusted and session_mode: persist".into(),
                );
            }
        } else if config.dispatcher_auto {
            return Err("dispatcher_auto requires dispatcher_item".into());
        }
        if config
            .name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty() || name.len() > 80 || !display_safe(name))
        {
            return Err("name must be 1-80 characters without control characters".into());
        }
        let rules_file = config.rules_file.as_deref().map(rules_file).transpose()?;
        let config = Self {
            provider: config.provider,
            args: config.args.unwrap_or_default(),
            executable,
            executable_metadata,
            workspace: workspace.clone(),
            model: config.model,
            mode: config.mode,
            allow_file_reads: config.allow_file_reads,
            permission_mode: config.permission_mode,
            rules_file,
            inherit_env: config.inherit_env,
            session_mode: config.session_mode,
            resume_session: config.resume_session,
            background: config.background,
            worker_hooks: config.worker_hooks,
            max_parallel,
            claude_home,
            default_workspace: workspace.clone(),
            on_approval,
            dispatcher_item: config.dispatcher_item,
            dispatcher_auto: config.dispatcher_auto,
            inbox_review: config.inbox_review,
            confirm_send: config.confirm_send,
            name: config.name,
            workspaces,
            workspace_name: None,
            worktree: None,
            plan: None,
        };
        config.session_request()?;
        config.verify_launch_paths()?;
        for candidate in &config.workspaces {
            config.choose(candidate).verify_launch_paths()?;
        }
        Ok(config)
    }

    /// The same configuration, resuming one exact saved session.
    fn resuming(&self, native: &str) -> Result<Self> {
        if !sessions::valid_id(native) {
            return Err("invalid native session".into());
        }
        Ok(Self {
            session_mode: SessionMode::Persist,
            resume_session: Some(native.to_owned()),
            ..self.clone()
        })
    }

    fn choose(&self, candidate: &Candidate) -> Self {
        let mut config = Self {
            workspace: candidate.path.clone(),
            workspace_name: Some(candidate.name.clone()),
            plan: None,
            ..self.clone()
        };
        if candidate.worktree && matches!(self.provider, Provider::Codex) {
            config.mode = LaunchMode::Trusted;
            config.permission_mode = Some("workspace-write".into());
            config.session_mode = SessionMode::Persist;
            config.allow_file_reads = false;
            config.inherit_env = false;
        }
        config
    }

    /// The configuration for one item: its chosen workspace candidate, or the
    /// default `workspace` when it chose none. A name that is not a candidate
    /// is refused rather than guessed.
    fn for_item(&self, item: &Item, store: &dyn Store) -> Result<Self> {
        let Some(name) = item.planning.workspace.as_deref() else {
            return Ok(Self {
                workspace: self.default_workspace.clone(),
                workspace_name: None,
                worktree: None,
                ..self.clone()
            });
        };
        let candidate = self
            .workspaces
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| format!("workspace {name} is not in the agent configuration"))?;
        let mut config = self.choose(candidate);
        config.worktree = candidate.worktree.then(|| format!("lazygtd-{}", item.id));
        config.verify_launch_paths()?;
        if candidate.worktree && matches!(self.provider, Provider::Codex) {
            let db = store.db_path().ok_or("worktree requires a database file")?;
            let plan = worktree::Plan::new(&candidate.path, &db, item.id)?;
            config.workspace = plan.path.clone();
            config.worktree = Some(plan.branch.clone());
            config.plan = Some(plan);
        }
        Ok(config)
    }

    fn verify_launch_paths(&self) -> Result<()> {
        if self.executable.canonicalize()? != self.executable
            || self.workspace.canonicalize()? != self.workspace
            || !self.workspace.is_dir()
        {
            return Err(
                "agent executable/workspace changed; review the configuration again".into(),
            );
        }
        let metadata = executable_metadata(&self.executable)?;
        let old = &self.executable_metadata;
        let changed = old.len() != metadata.len() || old.modified()? != metadata.modified()?;
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            changed
                || old.ino() != metadata.ino()
                || old.dev() != metadata.dev()
                || old.uid() != metadata.uid()
                || old.mode() != metadata.mode()
                || old.ctime() != metadata.ctime()
                || old.ctime_nsec() != metadata.ctime_nsec()
        };
        if changed {
            return Err("agent executable changed; review the configuration again".into());
        }
        if let Some(path) = &self.rules_file
            && rules_file(path)? != *path
        {
            return Err("rules_file changed; review the configuration again".into());
        }
        // Codex's ignore-user-config does not disable project settings. Reject
        // project config discovery rather than attempt to filter config keys.
        let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let home = env::var_os(home_var).and_then(|path| PathBuf::from(path).canonicalize().ok());
        if self.workspace.parent().is_none()
            || home
                .as_ref()
                .is_some_and(|home| home.starts_with(&self.workspace))
        {
            return Err(
                "choose a specific project directory, not the home directory or filesystem root"
                    .into(),
            );
        }
        // A trusted launch reads project config on purpose.
        if matches!(self.provider, Provider::Codex) && !self.trusted() {
            for dir in self.workspace.ancestors() {
                // This exact home file is the user config already excluded
                // by --ignore-user-config. No custom CODEX_HOME is inherited.
                if home.as_deref() != Some(dir) {
                    match fs::symlink_metadata(dir.join(".codex").join("config.toml")) {
                        Ok(_) => {
                            return Err("Codex project config is not supported for external dispatch; use a trusted workspace without .codex/config.toml".into());
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub(crate) fn review_command(&self, selected: &str) -> Result<Command> {
        if self.provider.name() != selected {
            return Err("review option must match the configured provider".into());
        }
        if self.background {
            return Err("live review requires a foreground run".into());
        }
        if self.session_mode != SessionMode::Ephemeral || self.allow_file_reads || self.trusted() {
            return Err(
                "live review requires a read-only, ephemeral configuration with file tools disabled".into(),
            );
        }
        self.verify_launch_paths()?;
        let mut cmd = Command::new(&self.executable);
        cmd.env_clear()
            .envs(controlled_env(self.provider, |name| env::var_os(name)))
            .current_dir(&self.workspace);
        let key = self
            .provider
            .credential_name()
            .ok_or("live review requires a built-in provider")?;
        if !cmd
            .get_envs()
            .any(|(name, value)| name == key && value.is_some_and(|value| !value.is_empty()))
        {
            return Err(format!("live review requires {key} in the launch environment").into());
        }
        Ok(cmd)
    }

    fn command(&self) -> Result<Command> {
        self.verify_launch_paths()?;
        let mut cmd = self.provider.command(&self.executable, &self.launch(None));
        if self.worker_hooks {
            worker_hook::install(&mut cmd)?;
        }
        Ok(self.environment(cmd))
    }

    /// The official CLI with the same environment and directory as a launch,
    /// for its own management commands (`agents`, `rm`).
    fn cli(&self, args: &[&str]) -> Result<Command> {
        self.verify_launch_paths()?;
        let mut cmd = Command::new(&self.executable);
        cmd.args(args);
        Ok(self.environment(cmd))
    }

    fn background_command(&self, name: &str, prompt: &str) -> Result<Command> {
        self.verify_launch_paths()?;
        let mut cmd = self
            .provider
            .command(&self.executable, &self.launch(Some(name)));
        if self.worker_hooks {
            worker_hook::install(&mut cmd)?;
        }
        cmd.arg("--").arg(prompt);
        Ok(self.environment(cmd))
    }

    fn environment(&self, mut cmd: Command) -> Command {
        // A persisted conversation uses the native CLI’s existing profile,
        // not a possibly unrelated API key inherited from the calling shell.
        // No custom profile directory is inherited unless the user asked a
        // trusted launch to keep the whole environment.
        let persisted = self.session_mode != SessionMode::Ephemeral;
        if self.inherit_env {
            if persisted && let Some(key) = self.provider.credential_name() {
                cmd.env_remove(key);
            }
        } else {
            cmd.env_clear().envs(controlled_env(self.provider, |name| {
                (!persisted || Some(name) != self.provider.credential_name())
                    .then(|| env::var_os(name))
                    .flatten()
            }));
        }
        // Only the run with the injected permission hook owns its replies.
        // Do not leak a parent's opt-in into other agent launches.
        if self.worker_hooks {
            cmd.env("LAZYGTD_WORKER_HOOKS", "1");
        } else {
            cmd.env_remove("LAZYGTD_WORKER_HOOKS");
        }
        cmd.current_dir(&self.workspace);
        cmd
    }

    /// The task list of a run's Claude Code session, if it can be read.
    pub fn progress(&self, run: &crate::store::AgentRun) -> Option<crate::progress::Progress> {
        if !matches!(self.provider, Provider::Claude) || run.provider != "claude" {
            return None;
        }
        let session = run
            .background_session
            .as_deref()
            .or(run.session_id.as_deref())?;
        crate::progress::read(self.claude_home.as_deref()?, session)
    }

    /// The agent's display name: the configured `name`, else the provider.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(self.provider.name())
    }

    pub fn run_name<'a>(&'a self, run: &'a crate::store::AgentRun) -> &'a str {
        if run.provider == self.provider.name() {
            self.display_name()
        } else {
            &run.provider
        }
    }

    pub fn warning(&self) -> &'static str {
        if matches!(self.provider, Provider::Command) {
            COMMAND_WARNING
        } else {
            TRUST_WARNING
        }
    }

    pub fn dispatcher_item(&self) -> Option<i64> {
        self.dispatcher_item
    }

    pub fn dispatcher_auto(&self) -> bool {
        self.dispatcher_auto
    }

    pub fn on_approval(&self) -> Option<&Path> {
        self.on_approval.as_deref()
    }

    pub fn polls_background(&self) -> bool {
        self.background && matches!(self.provider, Provider::Claude)
    }

    fn launch<'a>(&'a self, background: Option<&'a str>) -> Launch<'a> {
        Launch {
            args: &self.args,
            mode: self.mode,
            model: self.model.as_deref(),
            allow_file_reads: self.allow_file_reads,
            permission_mode: self.permission_mode.as_deref(),
            rules_file: self.rules_file.as_deref(),
            workspace: &self.workspace,
            session_mode: self.session_mode,
            resume: self.resume_session.as_deref(),
            background,
            worktree: self.worktree.as_deref(),
        }
    }
}

/// The configuration a launch for this item uses: its workspace, and for
/// the dispatcher item the session it used last, so it keeps one
/// conversation unless `resume_session` names one.
pub fn resolve(store: &dyn Store, item: &Item, config: &Config) -> Result<Config> {
    let resolved = config.for_item(item, store)?;
    if (resolved.plan.is_some() || resolved.dispatcher_item == Some(item.id))
        && resolved.resume_session.is_none()
    {
        let workspace = resolved
            .workspace
            .to_str()
            .ok_or("native session workspace must be valid Unicode")?;
        if let Some(native) = store.item_session(item.id, resolved.provider.name(), workspace)? {
            return resolved.resuming(&native);
        }
    }
    Ok(resolved)
}

pub fn preview(store: &dyn Store, id: i64, config: &Config) -> Result<()> {
    let item = store.show(id)?;
    let config = &resolve(store, &item, config)?;
    if let Some(scope) = config.session_request()? {
        store.check_session(id, config.provider.name(), scope)?;
    }
    let trusted_warning = match config.provider {
        Provider::Command => COMMAND_WARNING,
        _ => TRUSTED_WARNING,
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "provider": config.provider, "workspace": config.workspace, "model": config.model,
            "id": id, "revision": item.revision, "assignee": item.assignee, "prompt": store.agent_prompt(id)?,
            "workspace_name": config.workspace_name, "worktree": config.worktree, "worker":config.plan.is_some(), "steer":item.agent_active && config.plan.is_some(),
            "executable": config.executable, "allow_file_reads": config.allow_file_reads(),
            "args": config.args,"worker_hooks":config.worker_hooks,
            "mode": config.mode_name(), "warning": config.warning(),
            "trusted_warning": config.trusted().then_some(trusted_warning),
            "settings": if config.trusted() { config.provider.settings_read() } else { "none (safe mode)" },
            "permission_mode": config.trusted().then(|| config.permission_mode.as_deref().unwrap_or(match config.provider {
                Provider::Claude => "default",
                Provider::Codex | Provider::Command => "cli config",
            })),
            "rules_file": config.rules_file, "inherit_env": config.inherit_env,
            "session_mode": config.session_mode, "resume_session": config.resume_session,
            "dispatcher_item": config.dispatcher_item,
            "background": config.background, "max_parallel": config.background.then_some(config.max_parallel),
            "history_warning": config.history_warning()
        }))?
    );
    Ok(())
}

pub fn simulate(store: &mut dyn Store, item: &Item) -> Result<()> {
    let run = store.start_run(item.id, item.revision, "demo")?;
    store.progress(run, "reading")?;
    store.finish_run(
        run,
        "review",
        "デモ結果：再現手順を整理しました。内容を確認してから完了にしてください。",
    )?;
    Ok(())
}

pub fn run(store: &mut dyn Store, id: i64, rev: i64, config: &Config) -> Result<()> {
    let result = run_verified(store, id, rev, config, None)?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

pub fn run_verified(
    store: &mut dyn Store,
    id: i64,
    rev: i64,
    config: &Config,
    expected: Option<&str>,
) -> Result<Option<crate::store::AgentRun>> {
    let resolved = resolve(store, &store.show(id)?, config)?;
    if config.plan.is_some()
        && (resolved.workspace != config.workspace
            || resolved.resume_session != config.resume_session)
    {
        return Err("worker target changed; preview again".into());
    }
    let config = &resolved;
    if let Some(expected) = expected
        && store.agent_prompt(id)? != expected
    {
        return Err("outbound prompt changed; preview again".into());
    }
    let scope = config.session_request()?;
    if let Some(scope) = scope {
        store.check_session(id, config.provider.name(), scope)?;
    }
    if config.plan.is_some() && store.show(id)?.agent_active {
        let prompt = store.agent_prompt(id)?;
        store.steer(id, rev, &config.workspace, expected.unwrap_or(&prompt))?;
        return Ok(store.latest_run(id)?);
    }
    if config.background {
        let (run, name) = store.start_background_run(
            id,
            rev,
            config.provider.name(),
            scope,
            config.max_parallel,
        )?;
        return launch_background(store, id, run, &name, config, expected);
    }
    let cmd = config.command()?;
    let run = store.start_run_scoped(id, rev, config.provider.name(), scope)?;
    foreground(store, id, run, cmd, config, scope, expected)
}

/// Run a started foreground run to its end and record the result.
fn foreground(
    store: &mut dyn Store,
    id: i64,
    run: i64,
    mut cmd: Command,
    config: &Config,
    scope: Option<sessions::Request<'_>>,
    expected: Option<&str>,
) -> Result<Option<crate::store::AgentRun>> {
    cmd.envs(run_env(store, id, run));
    let result = (|| {
        let input = store.run_input(run).map_err(io::Error::other)?;
        if expected.is_some_and(|approved| approved != input) {
            return Err(io::Error::other(
                "frozen outbound prompt differs from preview; not sent",
            ));
        }
        execute(&mut cmd, &input, config.provider, scope, |activity| {
            store.progress(run, activity).map_err(io::Error::other)
        })
    })();
    match result {
        Ok(output) => {
            if let Err(e) =
                store.finish_run_scoped(run, "review", &output.report, output.session_id.as_deref())
            {
                // A failed binding must not leave the task locked in running.
                store.finish_run(
                    run,
                    "failed",
                    "provider native session could not be associated; no automatic retry",
                )?;
                return Err(e.into());
            }
        }
        Err(error) => {
            store.finish_run(run, "failed", &error.to_string())?;
            return Err(error.into());
        }
    }
    Ok(store.latest_run(id)?)
}

/// Queue the dispatcher's message about new inbox items, without sending.
pub fn dispatch_queue(store: &mut dyn Store, config: &Config) -> Result<serde_json::Value> {
    let dispatcher = config
        .dispatcher_item
        .ok_or("the configuration has no dispatcher_item")?;
    Ok(match store.queue_dispatch(dispatcher)? {
        Some((item, items)) => serde_json::json!({
            "dispatcher": dispatcher, "revision": item.revision, "items": items,
            "prompt": store.agent_prompt(dispatcher)?,
        }),
        None => serde_json::json!({"dispatcher": dispatcher, "items": []}),
    })
}

/// Deliver the answer to a run's desk or worker question by resuming the
/// run's saved session. The whole input is the marked answer. While the
/// asking run (or any run on the item) is running, the answer stays pending.
pub fn deliver(
    store: &mut dyn Store,
    question: i64,
    config: &Config,
) -> Result<Option<crate::store::AgentRun>> {
    let delivery = store
        .delivery(question)?
        .ok_or("this question has no answer to deliver")?;
    if delivery.state == "sent" {
        return Err("this answer was already delivered".into());
    }
    let id = delivery.item_id;
    if store
        .latest_run(id)?
        .is_some_and(|run| run.state == "running")
    {
        return Err(
            "a run is still running on this item; the answer is sent after it stops".into(),
        );
    }
    let prepared = (|| -> Result<(Config, String)> {
        let (provider, workspace, native) = store
            .run_session(delivery.run_id)?
            .ok_or("the asking run kept no saved session; the answer cannot be sent by resuming")?;
        let native = native.ok_or("the asking run has no confirmed session to resume")?;
        if provider != config.provider.name() {
            return Err(
                format!("the asking run used {provider}; use a {provider} configuration").into(),
            );
        }
        let config = config
            .for_item(&store.show(id)?, store)?
            .resuming(&native)?;
        if config.workspace.to_str() != Some(workspace.as_str()) {
            return Err(
                "the item's workspace differs from the asking run's; choose it again".into(),
            );
        }
        Ok((config, native))
    })();
    let (config, _) = match prepared {
        Ok(prepared) => prepared,
        Err(e) => {
            store.set_delivery(question, "failed", Some(&e.to_string()), None)?;
            return Err(e);
        }
    };
    let scope = config.session_request()?;
    let started = (|| -> Result<(i64, Option<String>)> {
        if let Some(scope) = scope {
            store.check_session(id, config.provider.name(), scope)?;
        }
        let cmd = (!config.background).then(|| config.command()).transpose()?;
        let (run, name) = store.start_answer_run(
            question,
            config.provider.name(),
            scope,
            config.background.then_some(config.max_parallel),
        )?;
        match (cmd, name) {
            (_, Some(name)) => launch_background(store, id, run, &name, &config, None),
            (Some(cmd), None) => foreground(store, id, run, cmd, &config, scope, None),
            (None, None) => Err("no launch command".into()),
        }
        .map(|_| (run, None))
        .map_err(|e| format!("{e} (run {run})").into())
    })();
    match started {
        Ok((run, _)) => {
            store.set_delivery(question, "sent", None, Some(run))?;
            Ok(store.latest_run(id)?)
        }
        Err(e) if e.to_string().starts_with("max_parallel") => Err(e),
        Err(e) => {
            store.set_delivery(question, "failed", Some(&e.to_string()), None)?;
            Err(e)
        }
    }
}

/// Deliver every pending answer whose run stopped. Returns how many were sent.
pub fn deliver_ready(store: &mut dyn Store, config: &Config) -> Result<usize> {
    let mut sent = 0;
    for question in store.ready_deliveries()? {
        if deliver(store, question, config).is_ok() {
            sent += 1;
        }
    }
    Ok(sent)
}

/// Tell the agent which item and run it is, and which DB to call back into
/// (`agent-report`, `question-import` with `run_id`).
fn run_env(store: &dyn Store, id: i64, run: i64) -> Vec<(&'static str, OsString)> {
    let mut env = vec![
        ("LAZYGTD_ITEM", id.to_string().into()),
        ("LAZYGTD_RUN", run.to_string().into()),
    ];
    if let Some(path) = store.db_path() {
        env.push(("LAZYGTD_DB", path.into_os_string()));
    }
    env
}

/// How long the CLI's own launch, list and remove commands may take.
const CLI_TIMEOUT: Duration = Duration::from_secs(60);
/// Claude Code passes the background prompt on the command line.
const BACKGROUND_PROMPT_LIMIT: usize = 100_000;

fn launch_background(
    store: &mut dyn Store,
    id: i64,
    run: i64,
    name: &str,
    config: &Config,
    expected: Option<&str>,
) -> Result<Option<crate::store::AgentRun>> {
    if matches!(config.provider, Provider::Codex) {
        let started = codex_background::start(store, id, run, config, expected);
        if let Err(error) = &started {
            store.finish_run(run, "failed", &error.to_string())?;
        }
        return started;
    }
    let result = (|| -> Result<(String, Option<String>)> {
        let input = store.run_input(run)?;
        if expected.is_some_and(|approved| approved != input) {
            return Err("frozen outbound prompt differs from preview; not sent".into());
        }
        if input.len() > BACKGROUND_PROMPT_LIMIT {
            return Err("prompt is too long for a background launch".into());
        }
        let mut cmd = config.background_command(name, &input)?;
        cmd.envs(run_env(store, id, run));
        let (status, _) = run_cli(&mut cmd)?;
        if !status.success() {
            return Err(format!(
                "{} --bg did not start a session ({status}); check CLI login and workspace trust",
                config.provider.name()
            )
            .into());
        }
        let listed = list_sessions(config)?;
        let mut matches = listed
            .iter()
            .filter(|s| s.kind.as_deref() == Some("background") && s.name.as_deref() == Some(name));
        match (matches.next(), matches.next()) {
            (Some(session), None) => session
                .id
                .clone()
                .filter(|handle| crate::background::valid_handle(handle))
                .map(|handle| {
                    let native = session
                        .session_id
                        .clone()
                        .filter(|id| sessions::valid_id(id));
                    (handle, native)
                })
                .ok_or_else(|| "background session has no usable id".into()),
            _ => Err(format!(
                "started, but no single background session named {name} is listed; check `claude agents`"
            )
            .into()),
        }
    })();
    match result.and_then(|(handle, native)| {
        store.bind_background(run, &handle)?;
        if let Some(native) = native {
            store.set_background_session(run, &native)?;
        }
        Ok(())
    }) {
        Ok(()) => {
            store.progress(run, "background")?;
            Ok(store.latest_run(id)?)
        }
        Err(error) => {
            store.finish_run(run, "failed", &error.to_string())?;
            Err(error)
        }
    }
}

/// One row of `claude agents --json --all`. Unknown fields are ignored.
#[derive(Deserialize)]
struct Listed {
    id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    name: Option<String>,
    kind: Option<String>,
    state: Option<String>,
}

fn list_sessions(config: &Config) -> Result<Vec<Listed>> {
    let (status, stdout) = run_cli(&mut config.cli(&["agents", "--json", "--all"])?)?;
    if !status.success() {
        return Err(format!("could not list background sessions ({status})").into());
    }
    Ok(serde_json::from_slice(&stdout)?)
}

/// Look up every running background run in the CLI's session list. A
/// stopped session ends its run with the last reply from its transcript.
/// So does a blocked one whose turn is over: it asked something in its reply
/// and waits for the owner, who can only read and answer it once it is here.
/// Returns how many runs ended.
pub fn poll_background(store: &mut dyn Store, config: &Config) -> Result<usize> {
    if !config.polls_background() {
        return Ok(0);
    }
    let runs = store.background_runs()?;
    if runs.is_empty() {
        return Ok(0);
    }
    let listed = list_sessions(config)?;
    let mut ended = 0;
    for run in runs {
        let Some(handle) = &run.handle else {
            continue;
        };
        let session = listed
            .iter()
            .find(|s| s.id.as_deref() == Some(handle) && s.kind.as_deref() == Some("background"));
        let Some(session) = session else {
            store.finish_run(
                run.run_id,
                "failed",
                "バックグラウンドのセッションが一覧にありません（外で削除された可能性があります）",
            )?;
            ended += 1;
            continue;
        };
        let state = session.state.as_deref();
        let native = session
            .session_id
            .as_deref()
            .filter(|id| sessions::valid_id(id));
        let reply = if matches!(state, Some("done" | "stopped" | "blocked")) {
            native.and_then(|id| last_reply(config.claude_home.as_deref()?, id))
        } else {
            None
        };
        let waiting = state == Some("blocked") && !reply.as_ref().is_some_and(|r| r.turn_over);
        match state {
            Some("blocked") if waiting => store.progress(run.run_id, "blocked")?,
            Some("done" | "stopped" | "blocked") => {
                let report = reply
                    .map(|r| r.text)
                    .unwrap_or_else(|| {
                        format!("セッションは終わりましたが、最後の返事を読めませんでした。`claude logs {handle}` で確かめてください。")
                    });
                if let Err(e) = store.finish_run_scoped(run.run_id, "review", &report, native) {
                    store.finish_run(run.run_id, "failed", &e.to_string())?;
                }
                ended += 1;
            }
            _ => store.progress(run.run_id, "background")?,
        }
        if let Some(native) = native
            && store
                .latest_run(run.item_id)?
                .is_some_and(|r| r.id == run.run_id && r.state == "running")
        {
            store.set_background_session(run.run_id, native)?;
        }
    }
    Ok(ended)
}

struct Reply {
    text: String,
    /// The transcript ends with this reply. False while a tool call waits
    /// for permission or an answer, or once someone wrote back.
    turn_over: bool,
}

/// The last top-level assistant text in a Claude Code transcript.
fn last_reply(home: &Path, session: &str) -> Option<Reply> {
    const TAIL: u64 = 8 * 1024 * 1024;
    let file = format!("{session}.jsonl");
    let path = fs::read_dir(home.join("projects"))
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(&file))
        .find(|path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file()))?;
    let mut handle = File::open(path).ok()?;
    let len = handle.metadata().ok()?.len();
    if len > TAIL {
        use std::io::{Seek, SeekFrom};
        handle.seek(SeekFrom::Start(len - TAIL)).ok()?;
    }
    let mut text = String::new();
    let mut turn_over = false;
    for line in BufReader::new(handle.take(TAIL)).split(b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(&line.ok()?) else {
            continue;
        };
        if v["isSidechain"] == true {
            continue;
        }
        if v["type"] == "user" {
            turn_over = false;
        }
        if v["type"] != "assistant" {
            continue;
        }
        let parts = v["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // One message is written as several rows, so a row without text
        // (thinking) does not end the turn even when it says `end_turn`.
        turn_over = !parts.trim().is_empty()
            && v["message"]["stop_reason"]
                .as_str()
                .is_some_and(|reason| !matches!(reason, "tool_use" | "pause_turn"));
        if !parts.trim().is_empty() {
            text = parts;
        }
    }
    let text = clean(&text);
    (!text.trim().is_empty()).then_some(Reply { text, turn_over })
}

/// Remove a finished background run's session with the CLI's own command.
/// lazygtd never deletes the workspace itself.
pub fn cleanup(store: &mut dyn Store, id: i64, run: i64, config: &Config) -> Result<()> {
    if !config.polls_background() {
        return Err("agent-cleanup needs a Claude configuration with background: true; Codex workers exit automatically".into());
    }
    let bg = store
        .background_run(id, run)?
        .filter(|bg| bg.provider == "claude")
        .ok_or("no background run with this id on this item")?;
    if bg.running {
        return Err("the run is still running; wait for it to finish".into());
    }
    if bg.cleaned {
        return Err("this run was already cleaned up".into());
    }
    let handle = bg.handle.ok_or("this run never started a session")?;
    let (status, _) = run_cli(&mut config.cli(&["rm", &handle])?)?;
    if !status.success() {
        return Err(format!("{} rm {handle} failed ({status})", config.provider.name()).into());
    }
    store.mark_cleaned(run)?;
    println!(
        "{}",
        serde_json::json!({"id": id, "run": run, "background": handle, "cleaned": true})
    );
    Ok(())
}

/// Run a short CLI command with no input and collect at most 16 MiB of output.
fn run_cli(cmd: &mut Command) -> io::Result<(std::process::ExitStatus, Vec<u8>)> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let reader = thread::spawn(move || {
        let mut out = Vec::new();
        stdout.take(LIMIT + 1).read_to_end(&mut out).map(|_| out)
    });
    let deadline = Instant::now() + CLI_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "agent CLI timed out",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let out = reader
        .join()
        .map_err(|_| io::Error::other("could not read agent CLI output"))??;
    if out.len() as u64 > LIMIT {
        return Err(io::Error::other("agent CLI output exceeded 16 MiB"));
    }
    Ok((status, out))
}

#[derive(Default)]
struct Stream {
    result: Option<String>,
    success: bool,
    error: bool,
    session_id: Option<String>,
    inconsistent_session: bool,
}
impl Stream {
    fn accept(&mut self, provider: Provider, v: &Value) -> Option<&'static str> {
        match (provider, v["type"].as_str()?) {
            (Provider::Codex, "thread.started") | (Provider::Claude, "system")
                if matches!(provider, Provider::Codex) || v["subtype"] == "init" =>
            {
                let field = if matches!(provider, Provider::Codex) {
                    "thread_id"
                } else {
                    "session_id"
                };
                self.observe_session(v[field].as_str());
                Some("connected")
            }
            (Provider::Codex, "turn.started") => Some("working"),
            (Provider::Codex, "item.started") if v["item"]["type"] == "command_execution" => {
                Some("reading")
            }
            (Provider::Codex, "item.completed") if v["item"]["type"] == "agent_message" => {
                self.result = v["item"]["text"].as_str().map(clean);
                Some("reporting")
            }
            (Provider::Codex, "turn.completed") => {
                self.success = true;
                None
            }
            (Provider::Codex, "turn.failed") => {
                self.error = true;
                None
            }
            (Provider::Claude, "assistant") => {
                let reading = v["message"]["content"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x["type"] == "tool_use"));
                Some(if reading { "reading" } else { "working" })
            }
            (Provider::Claude, "result") => {
                self.observe_session(v["session_id"].as_str());
                self.success = v["subtype"] == "success"
                    && v["is_error"] == false
                    && v["permission_denials"].as_array().is_none_or(Vec::is_empty);
                self.error = !self.success;
                self.result = v["result"].as_str().map(clean);
                None
            }
            _ => None,
        }
    }

    fn observe_session(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            if !sessions::valid_id(id)
                || self.session_id.as_deref().is_some_and(|first| first != id)
            {
                self.inconsistent_session = true;
            } else {
                self.session_id = Some(id.to_owned());
            }
        }
    }

    fn confirmed_session(
        &self,
        scope: Option<sessions::Request<'_>>,
    ) -> io::Result<Option<String>> {
        let Some(request) = scope else {
            return Ok(None);
        };
        let id = self.session_id.as_deref();
        if self.inconsistent_session
            || id.is_none()
            || request
                .expected
                .is_some_and(|expected| id != Some(expected))
        {
            return Err(io::Error::other(
                "provider did not confirm the exact native session; no automatic retry",
            ));
        }
        Ok(self.session_id.clone())
    }
}

#[derive(Debug)]
struct ExecutionOutput {
    report: String,
    session_id: Option<String>,
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .take(12000)
        .collect()
}

fn execute(
    cmd: &mut Command,
    input: &str,
    provider: Provider,
    scope: Option<sessions::Request<'_>>,
    progress: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<ExecutionOutput> {
    execute_with_timeout(
        cmd,
        input,
        provider,
        scope,
        Duration::from_secs(600),
        progress,
    )
}

fn execute_with_timeout(
    cmd: &mut Command,
    input: &str,
    provider: Provider,
    scope: Option<sessions::Request<'_>>,
    timeout: Duration,
    mut progress: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<ExecutionOutput> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let input = input.to_owned();
    let writer = thread::spawn(move || stdin.write_all(input.as_bytes()));
    let (tx, rx) = mpsc::sync_channel(8);
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            // Limit each protocol record; oversized or broken lines fail closed.
            let mut line = Vec::new();
            match (&mut reader).take(1_048_577).read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(n) if n <= 1_048_576 => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Ok(_) => {
                    let _ = tx.send(Err(io::Error::other("agent event exceeded 1 MiB")));
                    break;
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let result = (|| {
        let mut stream = Stream::default();
        let mut report = Vec::new();
        let mut last = "";
        loop {
            // recv_timeout with a constantly nonempty queue can keep returning
            // data after the timeout. Check wall time before accepting data.
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "agent run timed out",
                ));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let bytes = match rx.recv_timeout(left) {
                Ok(bytes) => bytes?,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "agent run timed out",
                    ));
                }
            };
            if matches!(provider, Provider::Command) {
                if report.len() + bytes.len() > 1_048_576 {
                    return Err(io::Error::other("command output exceeded 1 MiB"));
                }
                if report.is_empty() {
                    progress("reporting")?;
                }
                report.extend_from_slice(&bytes);
            } else if let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                && let Some(activity) = stream.accept(provider, &v)
                && activity != last
            {
                progress(activity)?;
                last = activity;
            }
        }
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "agent run timed out",
                ));
            }
            thread::sleep(Duration::from_millis(50));
        };
        if matches!(provider, Provider::Command) {
            stream.result = Some(clean(
                std::str::from_utf8(&report).map_err(io::Error::other)?,
            ));
            stream.success = true;
        }
        if !status.success() || !stream.success || stream.error {
            return Err(io::Error::other(format!(
                "{} did not return a successful report ({status}); check CLI login/version and permissions",
                provider.name()
            )));
        }
        while !writer.is_finished() {
            if Instant::now() >= deadline {
                return Err(io::Error::other("agent stdin did not close before timeout"));
            }
            thread::sleep(Duration::from_millis(10));
        }
        writer
            .join()
            .map_err(|_| io::Error::other("could not write agent instructions"))??;
        let session_id = stream.confirmed_session(scope)?;
        let report = stream
            .result
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| io::Error::other("agent returned no report"))?;
        Ok(ExecutionOutput { report, session_id })
    })();
    if result.is_err() {
        #[cfg(unix)]
        if matches!(child.try_wait(), Ok(None))
            && let Ok(group) = i32::try_from(child.id())
        {
            // The child leads its own process group. Only attempt a group kill
            // while its leader is still unreaped, avoiding stale ID reuse.
            unsafe extern "C" {
                fn killpg(pgrp: i32, sig: i32) -> i32;
            }
            // SAFETY: positive group is from our spawned child; SIGKILL is 9 on Unix.
            unsafe {
                killpg(group, 9);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn allowlist_drops_endpoint_proxy_loader_and_other_service_overrides() {
        let env = |name: &str| match name {
            "HOME" | "OPENAI_API_KEY" | "ANTHROPIC_API_KEY" | "OPENAI_BASE_URL"
            | "ANTHROPIC_BASE_URL" | "HTTP_PROXY" | "HTTPS_PROXY" | "LD_PRELOAD"
            | "NODE_OPTIONS" | "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "PATH" => {
                Some(OsString::from("fixture-only"))
            }
            _ => None,
        };
        for provider in [Provider::Codex, Provider::Claude] {
            let values = controlled_env(provider, env);
            assert!(
                values
                    .iter()
                    .any(|(name, _)| Some(*name) == provider.credential_name())
            );
            assert!(
                values
                    .iter()
                    .filter(|(_, value)| value == "fixture-only")
                    .all(|(name, _)| *name == "HOME" || Some(*name) == provider.credential_name())
            );
        }
        assert!(
            controlled_env(Provider::Command, env)
                .iter()
                .all(|(name, _)| !name.ends_with("_API_KEY"))
        );
    }

    fn launch(mode: LaunchMode, allow_file_reads: bool) -> Launch<'static> {
        Launch {
            args: &[],
            mode,
            model: None,
            allow_file_reads,
            permission_mode: None,
            rules_file: None,
            workspace: Path::new("/fixture"),
            session_mode: SessionMode::Ephemeral,
            resume: None,
            background: None,
            worktree: None,
        }
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn provider_defaults_disable_file_tools_without_opt_in() {
        let exe = Path::new("/not-executed");
        let codex = Provider::Codex.command(exe, &launch(LaunchMode::Readonly, false));
        assert!(
            args(&codex)
                .iter()
                .any(|arg| arg == "features.shell_tool=false")
        );
        let claude = args(&Provider::Claude.command(exe, &launch(LaunchMode::Readonly, false)));
        let tools = claude.iter().position(|arg| arg == "--tools").unwrap();
        assert!(claude[tools + 1].is_empty());
        assert!(
            args(&Provider::Claude.command(exe, &launch(LaunchMode::Readonly, true)))
                .iter()
                .any(|arg| arg == "Read,Glob,Grep")
        );
    }

    #[test]
    fn trusted_launch_drops_readonly_restrictions_and_passes_rules() {
        let exe = Path::new("/not-executed");
        let restrictions = [
            "--safe-mode",
            "--setting-sources",
            "--tools",
            "--strict-mcp-config",
            "--mcp-config",
            "--disallowedTools",
            "--ignore-user-config",
            "--disable",
            "--sandbox",
            "-a",
            "-c",
        ];
        let mut trusted = launch(LaunchMode::Trusted, false);
        let claude = args(&Provider::Claude.command(exe, &trusted));
        assert!(
            !claude
                .iter()
                .any(|arg| restrictions.contains(&arg.as_str()))
        );
        assert!(
            claude
                .windows(2)
                .any(|w| w == ["--permission-mode", "default"])
        );
        assert!(
            !claude
                .iter()
                .any(|arg| arg == "--append-system-prompt-file")
        );
        let codex = args(&Provider::Codex.command(exe, &trusted));
        assert!(!codex.iter().any(|arg| restrictions.contains(&arg.as_str())));
        assert_eq!(codex[..2], ["exec", "--json"]);

        trusted.permission_mode = Some("acceptEdits");
        trusted.rules_file = Some(Path::new("/fixture/rules.md"));
        let claude = args(&Provider::Claude.command(exe, &trusted));
        assert!(
            claude
                .windows(2)
                .any(|w| w == ["--permission-mode", "acceptEdits"])
        );
        assert!(
            claude
                .windows(2)
                .any(|w| w == ["--append-system-prompt-file", "/fixture/rules.md"])
        );
        trusted.permission_mode = Some("workspace-write");
        trusted.rules_file = None;
        let codex = args(&Provider::Codex.command(exe, &trusted));
        assert!(
            codex
                .windows(2)
                .any(|w| w == ["--sandbox", "workspace-write"])
        );
        assert!(
            !Provider::Claude
                .permission_modes()
                .contains(&"bypassPermissions")
        );
        assert!(
            !Provider::Codex
                .permission_modes()
                .contains(&"danger-full-access")
        );
    }

    #[cfg(unix)]
    #[test]
    fn confirmed_dispatch_resumes_only_the_bound_provider_uuid() {
        use crate::store::Sqlite;
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "lazygtd-native-fixture-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let native = "01892af6-8270-7ced-86c1-929b50dadcb5";
        let wrong = "361bf867-7c96-4097-9b3f-01cc00f12629";
        for (provider, resume_key, events) in [
            (
                "codex",
                "resume",
                format!(
                    "{{\"type\":\"thread.started\",\"thread_id\":\"{native}\"}}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"fixture\"}}}}\n{{\"type\":\"turn.completed\"}}"
                ),
            ),
            (
                "claude",
                "--resume",
                format!(
                    "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{native}\"}}\n{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"fixture\",\"session_id\":\"{native}\"}}"
                ),
            ),
        ] {
            let workspace = root.join(provider);
            fs::create_dir(&workspace).unwrap();
            let exe = root.join(format!("{provider}-fixture"));
            fs::write(
                &exe,
                format!(
                    "#!/bin/sh\nset -eu\n[ -z \"${{OPENAI_API_KEY:-}}\" ] && [ -z \"${{ANTHROPIC_API_KEY:-}}\" ]\ncase \" $* \" in *' --last '*|*' --continue '*|*' --ephemeral '*|*' --no-session-persistence '*) exit 2;; esac\ncase \" $* \" in *' {resume_key} '*) case \" $* \" in *' {resume_key} {native} '*|*' {resume_key} {wrong} '*) ;; *) exit 3;; esac ;; esac\ncat >/dev/null\ncat <<'EOF'\n{events}\nEOF\n"
                )
            ).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            let config_path = root.join("agent.json");
            let mut cfg = json!({
                "provider": provider, "executable": exe, "workspace": workspace,
                "session_mode": "persist"
            });
            fs::write(&config_path, cfg.to_string()).unwrap();
            let mut db = Sqlite::open(&root.join(format!("{provider}.db"))).unwrap();
            let item = db.add_with_body("synthetic", "", "user").unwrap();
            let item = db
                .send_message(item.id, item.revision, "first task-only prompt", "user")
                .unwrap();
            let result = run_verified(
                &mut db,
                item.id,
                item.revision,
                &Config::load(&config_path).unwrap(),
                None,
            )
            .unwrap()
            .unwrap();
            assert_eq!(result.session_id.as_deref(), Some(native));

            let item = db.show(item.id).unwrap();
            let item = db
                .send_message(item.id, item.revision, "next task-only prompt", "user")
                .unwrap();
            cfg["resume_session"] = json!(native);
            fs::write(&config_path, cfg.to_string()).unwrap();
            let config = Config::load(&config_path).unwrap();
            assert!(config.history_warning().is_some());
            assert!(config.destination().contains(native));
            let command = config.command().unwrap();
            let args = command.get_args().collect::<Vec<_>>();
            assert!(args.windows(2).any(|args| args == [resume_key, native]));
            assert!(!args.iter().any(|arg| matches!(
                arg.to_str(),
                Some("--last" | "--continue" | "--ephemeral" | "--no-session-persistence")
            )));
            assert_eq!(
                run_verified(&mut db, item.id, item.revision, &config, None)
                    .unwrap()
                    .unwrap()
                    .session_id
                    .as_deref(),
                Some(native)
            );

            let second = db.add_with_body("unrelated", "", "user").unwrap();
            let second = db
                .send_message(second.id, second.revision, "reject before spawn", "user")
                .unwrap();
            assert!(
                run_verified(&mut db, second.id, second.revision, &config, None)
                    .unwrap_err()
                    .to_string()
                    .contains("another task or workspace")
            );
            assert!(db.latest_run(second.id).unwrap().is_none());

            cfg["resume_session"] = json!(wrong);
            fs::write(&config_path, cfg.to_string()).unwrap();
            let item = db.show(item.id).unwrap();
            let item = db
                .send_message(
                    item.id,
                    item.revision,
                    "mismatched result must fail",
                    "user",
                )
                .unwrap();
            let err = run_verified(
                &mut db,
                item.id,
                item.revision,
                &Config::load(&config_path).unwrap(),
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains("exact native session"));
            let run = db.latest_run(item.id).unwrap().unwrap();
            assert_eq!(run.state, "failed");
            assert_eq!(run.session_id, None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn deadline_stops_benign_local_fixture() {
        let started = Instant::now();
        let err = execute_with_timeout(
            Command::new("/bin/sh").args(["-c", "sleep 5"]),
            "synthetic fixture only",
            Provider::Codex,
            None,
            Duration::from_millis(100),
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn normalizes_events_and_rejects_denied_claude_results() {
        let mut a = Stream::default();
        assert_eq!(
            a.accept(
                Provider::Codex,
                &json!({"type":"item.started","item":{"type":"command_execution"}})
            ),
            Some("reading")
        );
        a.accept(
            Provider::Codex,
            &json!({"type":"item.completed","item":{"type":"agent_message","text":"ok\u{1b}"}}),
        );
        a.accept(Provider::Codex, &json!({"type":"turn.completed"}));
        assert!(a.success);
        assert_eq!(a.result.as_deref(), Some("ok"));
        let mut b = Stream::default();
        b.accept(
            Provider::Claude,
            &json!({"type":"result","subtype":"success","is_error":false,
            "result":"report","permission_denials":[{"tool_name":"Bash"}]}),
        );
        assert!(!b.success && b.error);
    }
}
