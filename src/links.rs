//! Opening a link clicked in Details. While the TUI takes the mouse, the
//! terminal no longer opens links itself, so the TUI does what a click on a
//! link did before:
//!
//! - `http`/`https`: the OS opener (macOS `open`, `xdg-open`, Explorer).
//! - `file://` Markdown: `leaf --watch` when it is installed, else the editor.
//!   `$LAZYGTD_LEAF_VIEW` may name a Python script that runs leaf instead
//!   (to open the links inside it on a click, say).
//! - `file://` web pages (`.html`, `.htm`): the OS opener, so the default
//!   browser shows them.
//! - `file://` other text: the editor (`$LAZYGTD_EDITOR`, `$EDITOR`, or `nvim`),
//!   at the line of a `#L<n>` fragment when it is vi-like.
//! - `file://` folders and files that are not text: the OS opener. Windows has
//!   no execute bit, so there only well-known documents are opened and other
//!   files are shown in their folder.
//!
//! Inside tmux, a viewer runs in a `display-popup` and the TUI stays on
//! screen; otherwise the TUI steps aside while the viewer runs.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{self, Stdio},
};

/// A program, its arguments, and where it runs.
#[derive(Debug, PartialEq)]
pub(crate) struct Command {
    program: OsString,
    args: Vec<OsString>,
    dir: PathBuf,
}

impl Command {
    fn new(program: impl Into<OsString>, dir: &Path) -> Self {
        Command {
            program: program.into(),
            args: Vec::new(),
            dir: dir.to_owned(),
        }
    }

    fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    fn process(&self) -> process::Command {
        let mut cmd = process::Command::new(&self.program);
        cmd.args(&self.args).current_dir(&self.dir);
        cmd
    }

    /// Runs in this terminal until it exits.
    pub(crate) fn run(&self) -> io::Result<()> {
        let status = self.process().status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{} exited with {status}",
                self.program.to_string_lossy()
            )))
        }
    }

    /// Starts without the terminal and does not wait for it.
    fn spawn(&self) -> io::Result<()> {
        let mut child = self
            .process()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
}

/// How a link opens.
#[derive(Debug, PartialEq)]
pub(crate) enum Plan {
    /// Started in the background: the OS opener or a tmux popup.
    Background(Command),
    /// A viewer for this terminal, run while the TUI steps aside.
    Foreground(Command),
}

/// Launches a background plan. A foreground one is for `Command::run`.
pub(crate) fn launch(plan: Plan) -> io::Result<()> {
    match plan {
        Plan::Background(command) => command.spawn(),
        Plan::Foreground(command) => command.run(),
    }
}

/// The user's own script that runs leaf, called as
/// `python3 SCRIPT --editor EDITOR -- LEAF FILE`.
struct LeafView {
    python: PathBuf,
    script: PathBuf,
}

impl LeafView {
    /// `None`, so that leaf runs directly, unless the script is an absolute
    /// path to a file and there is a Python to run it. Such a script needs a
    /// pty, so Windows never uses one.
    fn new(script: Option<OsString>, python: Option<PathBuf>) -> Option<Self> {
        let script = PathBuf::from(script?);
        (cfg!(unix) && script.is_absolute() && script.is_file()).then_some(())?;
        Some(LeafView {
            python: python?,
            script,
        })
    }
}

/// What the plan depends on besides the link and the file it names.
pub(crate) struct Env {
    tmux: bool,
    leaf: Option<PathBuf>,
    leaf_view: Option<LeafView>,
    editor: OsString,
    home: PathBuf,
}

impl Env {
    fn current() -> Self {
        let editor = [env::var_os("LAZYGTD_EDITOR"), env::var_os("EDITOR")]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| "nvim".into());
        Env {
            tmux: env::var_os("TMUX").is_some_and(|s| !s.is_empty()),
            leaf: find_program("leaf"),
            leaf_view: LeafView::new(env::var_os("LAZYGTD_LEAF_VIEW"), find_program("python3")),
            editor,
            home: env::var_os("HOME").map_or_else(env::temp_dir, PathBuf::from),
        }
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

pub(crate) fn plan(url: &str) -> Result<Plan, String> {
    plan_with(url, &Env::current())
}

fn plan_with(url: &str, env: &Env) -> Result<Plan, String> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Ok(Plan::Background(system_open(OsStr::new(url), &env.home)));
    }
    let Some(rest) = lower
        .starts_with("file://")
        .then(|| &url["file://".len()..])
    else {
        return Err(format!("http(s) と file:// のリンクだけを開きます: {url}"));
    };
    let rest = if rest.starts_with('/') {
        rest
    } else if rest.len() > "localhost".len()
        && rest[.."localhost".len()].eq_ignore_ascii_case("localhost")
        && rest["localhost".len()..].starts_with('/')
    {
        &rest["localhost".len()..]
    } else {
        return Err(format!("別ホストの file URL は開けません: {url}"));
    };
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let rest = rest.split_once('?').map_or(rest, |(path, _)| path);
    let line = fragment
        .strip_prefix('L')
        .map(|n| n.bytes().take_while(u8::is_ascii_digit).count())
        .filter(|&n| n > 0)
        .map(|n| &fragment[1..=n]);
    let path = percent_decode(rest).ok_or_else(|| format!("読めない URL です: {url}"))?;
    #[cfg(windows)]
    let path = windows_path(&path)
        .ok_or_else(|| format!("ドライブのパスでない file URL は開けません: {url}"))?;
    let path = PathBuf::from(path);
    let meta =
        fs::metadata(&path).map_err(|_| format!("ファイルがありません: {}", path.display()))?;
    let dir = path.parent().unwrap_or(&path).to_owned();
    if meta.is_dir() {
        if path.extension().is_some() {
            // A bundle (an .app is a folder) is shown in Finder, not launched.
            return Ok(Plan::Background(reveal(&path, &env.home)));
        }
        return Ok(Plan::Background(system_open(path.as_os_str(), &env.home)));
    }
    if !text(&path) {
        if executable(&meta) {
            return Err(format!(
                "実行できるファイルは開きません: {}",
                path.display()
            ));
        }
        #[cfg(windows)]
        if !document(&path) {
            return Ok(Plan::Background(reveal(&path, &env.home)));
        }
        return Ok(Plan::Background(system_open(path.as_os_str(), &env.home)));
    }
    // A web page is for the browser, though it reads as text. One that can
    // run stays with the editor, as before.
    if html(&path) && !executable(&meta) {
        return Ok(Plan::Background(system_open(path.as_os_str(), &env.home)));
    }
    let markdown = path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
    let viewer = match (&env.leaf, markdown) {
        // leaf cannot jump to a line; --watch follows edits.
        (Some(leaf), true) => match &env.leaf_view {
            Some(view) => Command::new(&view.python, &dir)
                .arg(&view.script)
                .arg("--editor")
                .arg(&env.editor)
                .arg("--")
                .arg(leaf)
                .arg(&path),
            None => Command::new(leaf, &dir).arg("--watch").arg("--").arg(&path),
        },
        _ => {
            let mut editor = Command::new(&env.editor, &dir);
            if let Some(line) = line
                && vi_like(&env.editor)
            {
                editor = editor.arg(format!("+{line}"));
            }
            editor.arg("--").arg(&path)
        }
    };
    if !env.tmux {
        return Ok(Plan::Foreground(viewer));
    }
    let title = path
        .file_name()
        .map_or_else(|| path.as_os_str().to_owned(), OsStr::to_owned);
    let mut popup = Command::new("tmux", &dir)
        .arg("display-popup")
        .arg("-E")
        .arg("-w")
        .arg("90%")
        .arg("-h")
        .arg("90%")
        .arg("-d")
        .arg(&dir)
        .arg("-T")
        .arg({
            let mut t = OsString::from(" ");
            t.push(title);
            t.push(" ");
            t
        })
        .arg(viewer.program);
    popup.args.extend(viewer.args);
    Ok(Plan::Background(popup))
}

fn vi_like(editor: &OsStr) -> bool {
    Path::new(editor)
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| matches!(name, "vi" | "vim" | "nvim" | "gvim" | "mvim"))
}

/// `%XX` back to bytes; `None` when the result is not UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let out = String::from_utf8(out).ok()?;
    (!out.contains('\0')).then_some(out)
}

/// The path of a Windows file URL: `/C:/a/b` is `C:\a\b`. `None` without a
/// drive, so that `//host/share` never reaches another host.
#[cfg(any(windows, test))]
fn windows_path(path: &str) -> Option<String> {
    let path = path.strip_prefix('/')?;
    let [drive, b':', b'/' | b'\\', ..] = path.as_bytes() else {
        return None;
    };
    drive.is_ascii_alphabetic().then(|| path.replace('/', "\\"))
}

/// Whether the name is of a type that Explorer shows rather than runs.
#[cfg(any(windows, test))]
fn document(path: &Path) -> bool {
    const TYPES: [&str; 12] = [
        "png", "jpg", "jpeg", "gif", "webp", "bmp", "pdf", "docx", "xlsx", "pptx", "mp4", "zip",
    ];
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| TYPES.iter().any(|t| ext.eq_ignore_ascii_case(t)))
}

/// Whether the name is of a web page (`.html`, `.htm`, any case).
fn html(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// Whether the file reads as UTF-8 text without NUL bytes. Empty is text.
fn text(path: &Path) -> bool {
    let mut head = Vec::new();
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    if file.take(8192).read_to_end(&mut head).is_err() {
        return false;
    }
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(&head) {
        Ok(_) => true,
        // A character cut by the 8 KiB limit is still text.
        Err(e) => e.error_len().is_none(),
    }
}

#[cfg(unix)]
fn executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn system_open(target: &OsStr, dir: &Path) -> Command {
    Command::new("open", dir).arg(target)
}

#[cfg(target_os = "macos")]
fn reveal(target: &Path, dir: &Path) -> Command {
    Command::new("open", dir).arg("-R").arg(target)
}

#[cfg(windows)]
fn system_open(target: &OsStr, dir: &Path) -> Command {
    Command::new("explorer.exe", dir).arg(target)
}

#[cfg(windows)]
fn reveal(target: &Path, dir: &Path) -> Command {
    let mut select = OsString::from("/select,");
    select.push(target);
    Command::new("explorer.exe", dir).arg(select)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn system_open(target: &OsStr, dir: &Path) -> Command {
    Command::new("xdg-open", dir).arg(target)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn reveal(target: &Path, dir: &Path) -> Command {
    system_open(target.parent().unwrap_or(target).as_os_str(), dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(tmux: bool, leaf: bool) -> Env {
        Env {
            tmux,
            leaf: leaf.then(|| PathBuf::from("/bin/leaf")),
            leaf_view: None,
            editor: "nvim".into(),
            home: PathBuf::from("/"),
        }
    }

    fn file_url(path: &Path) -> String {
        let path = path.to_str().unwrap().replace(' ', "%20");
        if cfg!(windows) {
            format!("file:///{}", path.replace('\\', "/"))
        } else {
            format!("file://{path}")
        }
    }

    #[test]
    fn a_windows_file_url_names_a_path_on_a_drive() {
        assert_eq!(
            windows_path("/C:/a b/c.md").as_deref(),
            Some(r"C:\a b\c.md")
        );
        assert_eq!(windows_path("/d:/").as_deref(), Some(r"d:\"));
        for other in ["//host/share/a", "/a/b", "/C:a", "/C:", "/", "/é:/a"] {
            assert_eq!(windows_path(other), None, "{other}");
        }
    }

    #[test]
    fn programs_are_not_documents_on_windows() {
        assert!(document(Path::new("a.PNG")));
        for program in ["a.exe", "a.png.lnk", "a.exe.", "a.exe ", "a"] {
            assert!(!document(Path::new(program)), "{program}");
        }
    }

    #[test]
    fn web_links_go_to_the_os_opener_and_other_schemes_are_refused() {
        let Ok(Plan::Background(cmd)) =
            plan_with("https://example.invalid/a?b#c", &env(false, true))
        else {
            panic!("background");
        };
        assert_eq!(cmd.args.last().unwrap(), "https://example.invalid/a?b#c");
        assert!(plan_with("javascript:alert(1)", &env(false, true)).is_err());
        assert!(plan_with("mailto:a@example.invalid", &env(false, true)).is_err());
        assert!(plan_with("file://elsewhere/etc/hosts", &env(false, true)).is_err());
    }

    #[test]
    fn markdown_opens_in_leaf_text_in_the_editor_at_its_line() {
        let dir = tempfile::tempdir().unwrap();
        let md = dir.path().join("メモ 1.md");
        fs::write(&md, "# 見出し\n").unwrap();
        let txt = dir.path().join("a.rs");
        fs::write(&txt, "fn main() {}\n").unwrap();

        let url = file_url(&md).replace("メモ", "%E3%83%A1%E3%83%A2");
        let Ok(Plan::Foreground(cmd)) = plan_with(&url, &env(false, true)) else {
            panic!("foreground");
        };
        assert_eq!(cmd.program, "/bin/leaf");
        assert_eq!(cmd.args, ["--watch", "--", md.to_str().unwrap()]);
        assert_eq!(cmd.dir, dir.path());

        // Without leaf, Markdown is text for the editor.
        let Ok(Plan::Foreground(cmd)) = plan_with(&url, &env(false, false)) else {
            panic!("foreground");
        };
        assert_eq!(cmd.program, "nvim");

        let url = format!("{}#L12", file_url(&txt));
        let Ok(Plan::Foreground(cmd)) = plan_with(&url, &env(false, true)) else {
            panic!("foreground");
        };
        assert_eq!(cmd.args, ["+12", "--", txt.to_str().unwrap()]);

        // Inside tmux the viewer runs in a popup and the TUI stays.
        let Ok(Plan::Background(cmd)) = plan_with(&url, &env(true, true)) else {
            panic!("popup");
        };
        assert_eq!(cmd.program, "tmux");
        assert_eq!(cmd.args[0], "display-popup");
        assert_eq!(cmd.args[9], " a.rs ");
        assert_eq!(cmd.args[10..], ["nvim", "+12", "--", txt.to_str().unwrap()]);
    }

    #[test]
    fn web_pages_open_in_the_browser_not_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["design.html", "old.HTM", "設計 案.html"] {
            let page = dir.path().join(name);
            fs::write(&page, "<!doctype html><p>synthetic</p>\n").unwrap();
            let url = format!("{}#L3", file_url(&page));
            for tmux in [false, true] {
                assert_eq!(
                    plan_with(&url, &env(tmux, true)),
                    Ok(Plan::Background(system_open(
                        page.as_os_str(),
                        Path::new("/")
                    ))),
                    "{name}"
                );
            }
        }
        // Only an existing page is opened.
        let missing = file_url(&dir.path().join("missing.html"));
        assert!(plan_with(&missing, &env(false, true)).is_err());
        // Other text keeps going to the editor.
        let near = dir.path().join("design.html.txt");
        fs::write(&near, "<p>synthetic</p>\n").unwrap();
        let Ok(Plan::Foreground(cmd)) = plan_with(&file_url(&near), &env(false, true)) else {
            panic!("editor");
        };
        assert_eq!(cmd.program, "nvim");
    }

    /// Side by side, as set up with a leaf view script: Markdown still goes
    /// to leaf (a tmux popup, or this terminal outside tmux), a web page to
    /// the browser.
    #[cfg(unix)]
    #[test]
    fn markdown_stays_with_leaf_while_html_goes_to_the_browser() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("view.py");
        fs::write(&script, "").unwrap();
        let md = dir.path().join("memo.md");
        fs::write(&md, "# synthetic\n").unwrap();
        let page = dir.path().join("memo.html");
        fs::write(&page, "<p>synthetic</p>\n").unwrap();
        let with_view = |tmux| Env {
            leaf_view: LeafView::new(Some(script.clone().into()), Some("/bin/python3".into())),
            ..env(tmux, true)
        };
        let leaf = [
            "/bin/python3",
            script.to_str().unwrap(),
            "--editor",
            "nvim",
            "--",
            "/bin/leaf",
            md.to_str().unwrap(),
        ];

        let Ok(Plan::Background(popup)) = plan_with(&file_url(&md), &with_view(true)) else {
            panic!("popup");
        };
        assert_eq!(popup.program, "tmux");
        assert_eq!(popup.args[0], "display-popup");
        assert_eq!(popup.args[10..], leaf);
        let Ok(Plan::Foreground(here)) = plan_with(&file_url(&md), &with_view(false)) else {
            panic!("foreground");
        };
        assert_eq!(here.program, leaf[0]);
        assert_eq!(here.args, leaf[1..]);

        for tmux in [true, false] {
            assert_eq!(
                plan_with(&file_url(&page), &with_view(tmux)),
                Ok(Plan::Background(system_open(
                    page.as_os_str(),
                    Path::new("/")
                )))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_leaf_view_script_runs_leaf_for_markdown_only() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("view.py");
        fs::write(&script, "").unwrap();
        let md = dir.path().join("a.md");
        fs::write(&md, "# a\n").unwrap();
        let txt = dir.path().join("a.txt");
        fs::write(&txt, "a\n").unwrap();
        let with_view = |tmux, leaf| Env {
            leaf_view: LeafView::new(Some(script.clone().into()), Some("/bin/python3".into())),
            ..env(tmux, leaf)
        };
        let expected = [
            "/bin/python3",
            script.to_str().unwrap(),
            "--editor",
            "nvim",
            "--",
            "/bin/leaf",
            md.to_str().unwrap(),
        ];

        let Ok(Plan::Foreground(cmd)) = plan_with(&file_url(&md), &with_view(false, true)) else {
            panic!("foreground");
        };
        assert_eq!(cmd.program, expected[0]);
        assert_eq!(cmd.args, expected[1..]);
        let Ok(Plan::Background(cmd)) = plan_with(&file_url(&md), &with_view(true, true)) else {
            panic!("popup");
        };
        assert_eq!(cmd.args[10..], expected);

        // Other text, and Markdown without leaf, still go to the editor.
        for (path, leaf) in [(&txt, true), (&md, false)] {
            let Ok(Plan::Foreground(cmd)) = plan_with(&file_url(path), &with_view(false, leaf))
            else {
                panic!("foreground");
            };
            assert_eq!(cmd.program, "nvim");
        }
    }

    #[test]
    fn an_unusable_leaf_view_script_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("view.py");
        let python = || Some(PathBuf::from("/bin/python3"));
        assert!(LeafView::new(None, python()).is_none());
        assert!(LeafView::new(Some("".into()), python()).is_none());
        assert!(LeafView::new(Some("Cargo.toml".into()), python()).is_none());
        assert!(LeafView::new(Some(script.clone().into()), python()).is_none());
        fs::write(&script, "").unwrap();
        assert!(LeafView::new(Some(script.clone().into()), None).is_none());
        assert_eq!(
            LeafView::new(Some(script.into()), python()).is_some(),
            cfg!(unix)
        );
    }

    #[test]
    fn folders_and_binaries_go_to_the_os_opener_but_not_programs() {
        let dir = tempfile::tempdir().unwrap();
        let Ok(Plan::Background(cmd)) = plan_with(&file_url(dir.path()), &env(false, true)) else {
            panic!("folder");
        };
        assert_eq!(cmd.args, [dir.path().as_os_str()]);

        let bundle = dir.path().join("Tool.app");
        fs::create_dir(&bundle).unwrap();
        let Ok(Plan::Background(cmd)) = plan_with(&file_url(&bundle), &env(false, true)) else {
            panic!("bundle");
        };
        assert_ne!(cmd.args, [bundle.as_os_str()], "a bundle is not launched");

        let image = dir.path().join("a.png");
        fs::write(&image, [0x89, b'P', b'N', b'G', 0, 0, 1]).unwrap();
        assert!(matches!(
            plan_with(&file_url(&image), &env(false, true)),
            Ok(Plan::Background(_))
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let program = dir.path().join("run");
            fs::write(&program, [0x7f, b'E', b'L', b'F', 0]).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(plan_with(&file_url(&program), &env(false, true)).is_err());
        }

        #[cfg(windows)]
        {
            let program = dir.path().join("run.exe");
            fs::write(&program, [b'M', b'Z', 0]).unwrap();
            assert_eq!(
                plan_with(&file_url(&program), &env(false, true)),
                Ok(Plan::Background(reveal(&program, Path::new("/")))),
                "a program is not launched"
            );
        }

        assert!(plan_with(&file_url(&dir.path().join("missing")), &env(false, true)).is_err());
    }
}
