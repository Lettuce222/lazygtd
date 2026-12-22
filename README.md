# lazygtd

lazygtd is a standalone terminal GTD desk inspired by lazygit. It does not need
Go, Python, dotfiles, Hub, Linear or a separately installed SQLite. SQLite
3.54.1 is bundled in the executable. lazygtd starts with a separate empty
database and does not import legacy GTD files.

## Run a prebuilt release

On macOS and Linux (including WSL), run `sh install.sh` from a checkout or
download the [standalone installer](https://raw.githubusercontent.com/Lettuce222/lazygtd/main/install.sh).
It uses curl, Python 3, tar and sha256sum or shasum to install the latest
normal release to `~/.local/bin/lazygtd`. On native Windows, run
`.\install.ps1` from a checkout in PowerShell with curl.exe available.
It installs to `%LOCALAPPDATA%\Programs\lazygtd`. Both scripts verify
the archive checksum and executable version before replacing a binary.
They leave PATH unchanged.

For a manual install, download the archive for your terminal from [GitHub Releases](https://github.com/Lettuce222/lazygtd/releases). No local compiler is required.

| Terminal | Archive platform suffix |
| --- | --- |
| Windows x64, including native PowerShell | windows-x86_64.zip |
| Windows on ARM64 | windows-arm64.zip |
| Linux x64, including Ubuntu WSL | linux-x86_64.tar.gz |
| Linux ARM64, including Ubuntu WSL | linux-aarch64.tar.gz |
| macOS on Apple Silicon | macos-arm64.tar.gz |
| macOS on Intel | macos-x86_64.tar.gz |

Compare SHA-256 with `SHA256SUMS` before extracting. Use
`Get-FileHash -Algorithm SHA256 PATH` in PowerShell, `sha256sum PATH` in
Linux/WSL, or `shasum -a 256 PATH` on macOS. Run `./lazygtd --demo` on
Linux/macOS or `.\lazygtd.exe --demo` in PowerShell. Release binaries are
not signed or notarized; checksums do not override platform trust prompts.

Run `lazygtd update` to install the latest normal release (`vX.Y.Z`). Existing
`0.1.0-preview.N` builds can update directly to `0.1.0`. New releases ignore
prereleases. When opening the interactive TUI, lazygtd checks for a newer
release. Press `y` to update and reopen the TUI with the same arguments, or
`n` to continue. The update verifies the release archive against
`SHA256SUMS` and replaces the executable in its current location. An
unavailable update check leaves the TUI available offline. The demonstration
and ordinary data commands run without an update check.

To run the newest `main` before its release, run `sh scripts/install-local.sh`
from any checkout. It builds `origin/main` (not the checked-out branch) and
installs it to `~/.local/bin/lazygtd`. Such a build prints
`<version>+main.<commit>` for `--version` and skips the startup release
check. The version follows the highest normal tag reachable from that commit,
with the Cargo version as a minimum. Use `lazygtd update` to switch to an
equal or newer published version.

A running TUI notices when another lazygtd version is put in place of its
executable (by either of these). It waits until you are on the plain desk
with no popup, field, terminal or send open and have left the keys and mouse
alone for five seconds, then runs the new one with the same arguments, back
on the same box, item, Agents pane focus and Details scroll, and says
`lazygtd を <version> に入れ替えました` at the bottom. Windows, which cannot
replace a running process this way, only says that the new version is there.

## Profiles and commands

- `--demo` loads 46 synthetic Japanese sample tasks covering six visible boxes into an in-memory SQLite database.
  Everything is discarded on exit, and no disk profile is created.
- The default work profile is persistent: Windows
  `%LOCALAPPDATA%\lazygtd\work.sqlite3`, Linux/WSL
  `${XDG_DATA_HOME:-$HOME/.local/share}/lazygtd/work.sqlite3`, macOS
  `~/Library/Application Support/lazygtd/work.sqlite3`.
- Choose a separate database with `--db PATH` before the command. Put it on
  a local filesystem, not a shared/network drive or synchronized folder.
  For a file backup, close all lazygtd processes first, or run
  `lazygtd backup /absolute/new.sqlite3 [--assets]`, which takes an SQLite online
  backup while the app stays open (owner-only on Unix; the target must not exist).
  SQLite may create adjacent `-wal` and `-shm` files while a process is running. On Unix new
  databases are owner-only; for older profiles close the app and run
  `chmod go-rwx` on the DB and any journal files before reopening. On Windows
  use the default protected local profile, or a private user-owned directory.
  There is no database encryption.
- With no command, open the TUI. Use a terminal of at least 66 columns and
  27 rows. `1`–`6`, `h`/`l` or Tab/Shift+Tab select a box, `0` the Agents pane; `j`/`k`
  select a row (wrapping at the ends); `c` opens an Inbox draft: first line title,
  following lines body. Ctrl+J or Shift+Enter inserts a line (if the terminal
  distinguishes it); Enter saves. In every input field the cursor is shown and
  emacs-style keys edit at it: Ctrl+B/F or Left/Right move, Ctrl+A/E or
  Home/End go to the line ends, Ctrl+P/N or Up/Down change lines, Ctrl+H/D
  delete, Ctrl+K/U delete to the line ends, Ctrl+W deletes a word. `e` edits the body, `/` filters the current
  box by title/body, and Ctrl+D/U or Page Down/Up scrolls the detail. While the
  reply box or the filter is open, Ctrl+D/U edit the text there, so only Page
  Down/Up scroll the detail; its border names the keys that scroll right now.
  `f` then a number moves the task; `x`
  marks it done; `X` lists done items; `r` reloads; `?` shows help; `q` closes help or quits.
  Next Actions includes tasks that need your review, due confirmations, and active
  approval waits. Entries can also remain visible in their original project
  or waiting box. Legacy review/desk data is shown in Next Actions without changes
  to the underlying database.
  Someday and Reference collapse to their headers when they are not selected.
  Every task list shows its position and current filtered count at the bottom right.
  Finished items are available from the CLI, not shown in active TUI boxes.
  `Enter` focuses the instruction/reply box, `p` manages project steps, `t`
  edits planning fields, `!` opens questions, and `o` shows artifacts.
  A question asked on an item shows in that item's row, not as a row of its
  own: the item comes into Next Actions (even while the agent has the turn
  or it sits under Waiting For, where it keeps the same mark), goes to the
  top, and is drawn in the question colour with its kind in front
  (`◆ 承認の問い · 題名`, or `◆ 問い 2 件 · 題名`). `j`/`k` stop on each of
  its questions in turn, and Details shows the question above the item's
  body and conversation. Questions with no item (or whose item Next Actions
  does not list) sit at the top as rows of their own
  (`◆ 承認の問い: 項目なし「問い」`). Next Actions opens on the first question.
  Details shows the whole question, and it is answered in place:
  `y` approves (approval, send, permission) or picks the recommended choice
  (desk, worker); `n` pressed twice declines (the first `n` only asks again,
  any other key takes it back); `o` writes the answer (a reason for a
  permission, a requested change for a send; approvals take no text);
  `Enter` or `!` opens the question popup to pick any choice by number.
  For an approval, send or permission, `y` answers only once Details has
  shown the question down to its last line (`Space`, `PgDn`, `Ctrl+D` or the
  wheel); before that it says to read on. With three or more choices, `n`
  has nothing to pick, so `Enter` opens the popup. Number keys keep switching
  boxes.
  The mouse works too: a click picks the box or row under it, focuses a
  question row (only a key answers it), opens the reply box, puts the cursor where an input field is
  clicked, and picks rows or choices in the steps, done-items and move
  popups. The wheel scrolls Details (or the question on top) and moves the
  selection in a list. A click outside an open popup does nothing, and a
  click elsewhere keeps an unsent reply open.
  Copying from Details: a click on code (an inline `` `code` `` span, or any
  row of a fenced or indented code block) copies all of that code exactly as
  written, wrapped rows and all. A drag in Details selects only Details'
  text: it stops at its border (past the left border, at the start of the
  row; past the right one, at its end), scrolls when dragged above or below,
  and copies on release, one line per row on screen, without trailing blanks
  or the conversation's bars. The selection shows reversed until the next
  click or key, and the status line says what was copied. Copies go to the OS
  clipboard (`pbcopy`, `wl-copy`, `xclip` or `xsel`) and, inside tmux, to a
  tmux buffer (`load-buffer -w`); with neither, to the terminal as OSC 52.
  Shift+drag still selects with the terminal (across the whole screen), and
  inside tmux with `mouse on` a plain drag no longer starts tmux's copy mode
  in lazygtd's pane. `M` turns the mouse off and on again for the session,
  giving drags back to the terminal or tmux.
  While the TUI has the mouse, the terminal no longer opens links (Ghostty
  stops looking for them, so Cmd+click does nothing), so a click on a link in
  Details or in a question (its text, destination and draft, but not its
  command) opens it here, answering nothing: on its label or its address, for Markdown links,
  `<...>` links and bare `http(s)://` and `file://` URLs. Web pages go to the
  OS opener (`open`, `xdg-open`), and so does a `file://` HTML file (`.html`,
  `.htm`), to show it in the default browser. A `file://` Markdown file opens in `leaf
  --watch` when `leaf` is on `PATH`, other text in the editor
  (`$LAZYGTD_EDITOR`, `$EDITOR`, or `nvim`, at the line of a `#L12`
  fragment), both in a 90% tmux popup inside tmux and otherwise in this
  terminal until the viewer quits. Folders and files that are not text go to
  the OS opener (Finder on macOS); a bundle such as `.app` is only revealed,
  and an executable that is not text is not opened. Other schemes are not
  opened.
  leaf itself opens the links inside a file only on Ctrl+click. To run leaf
  through a script of your own, set `LAZYGTD_LEAF_VIEW` to the absolute path
  of a Python script; Markdown then opens with `python3 SCRIPT --editor EDITOR
  -- LEAF FILE`. Without the variable, the script or `python3` (and on
  Windows), leaf runs directly as above.
  `T` opens your shell (`$SHELL`) in a frame over the desk, in the directory
  lazygtd was started from, for a command you only want to see the result of.
  It is a real terminal inside: colours, Japanese, Ctrl+C, full-screen
  programs and their mouse. Ctrl+Q closes it, and so does leaving the shell.
  If something still runs there, in the background too, Ctrl+Q names it and
  asks; Ctrl+Q again or `y` ends it (SIGHUP, then SIGKILL), any other key goes
  back. Shift+PgUp/PgDn and the wheel read earlier output, and a drag copies it.
  `$` opens it with code from Details (or from the explanation in a focused
  question) on the command line; with several pieces, pick one first, the
  latest message's on top. Nothing runs until you press Enter: the code goes
  in as one bracketed paste, and only once the shell itself asked for those
  and reads keys one by one, so its newlines do not run it. Otherwise (the
  bash 3.2 of macOS, a shell not ready within 8 seconds, code with control or
  invisible characters) it is copied to the clipboard instead. It works the
  same inside and outside tmux; not on Windows.
  See the [Japanese demo walkthrough](docs/spec-progress.md).

```text
lazygtd add "Check tomorrow's plan" "Decide on the first step"
lazygtd list --json
lazygtd show 1
lazygtd move 1 1 next
lazygtd done 1 2
```

Mutations require the item's current revision except for add. A stale
revision fails with exit code 3. Reload with `show` or `list` before
deciding whether to retry. The item change and its event history are
committed together. Agents can create, read, edit, archive and reply
through the same CLI with JSON output; see the
[agent CLI guide](docs/agent-cli.md). There is no account, synchronization, legacy data import,
encryption, or Linear integration.

## Maintain or stage a release

```sh
cargo test --locked
cargo build --release --locked
```

The build compiles bundled SQLite with the developer or CI toolchain.
Normal releases start at `v0.1.0`. GitHub Actions selects the next
[SemVer version from Conventional Commits](CONTRIBUTING.md#versioning)
on `main`. It stamps the build, then tags the tested commit and publishes
after lint and the platform matrix pass. Pull requests run CI only.
Use **Run workflow** on `main` to retry an unpublished build.
The release includes
SHA256SUMS, bundled notices and GitHub build provenance, not OS signatures. When the native Apple Silicon runner is unavailable, the ARM Mac binary is cross-compiled and architecture-checked on Intel macOS, not runtime-tested on Apple Silicon. The previous Go implementation is [in dotfiles history](https://github.com/Lettuce222/dotfiles/tree/322bea95fea96e491cc1c742e32a92c231c5b61f/tools/lazygtd).

### Agent handoff (preview)

Run the binary directly. No shell function, worker scripts, background
orchestrator or approval hook is required. Choose how to use the desk.

| Launch | What happens when you write a message |
| --- | --- |
| `lazygtd` | Uses the work profile's `agent.json` if present. Otherwise saves messages locally as unsent. |
| `lazygtd --no-agent` | Skips the work profile's agent configuration. |
| `lazygtd --agent-config agent.json` | Shows the configured destination and prompt. Press `y` to run or `Esc` to leave the message queued. |
| `lazygtd --watch-agents /path/to/claude` | Adds live Claude Code sessions. Forwarding requires a separately running orchestrator. |

For example, save this as `agent.json` with absolute paths for your machine.
Install and authenticate Codex separately.

```json
{
  "provider": "codex",
  "executable": "/home/me/.local/bin/codex",
  "workspace": "/home/me/src/project",
  "background": true,
  "max_parallel": 2,
  "inbox_review": true
}
```

Open `lazygtd --agent-config agent.json`. For a persistent default, put the file
beside `work.sqlite3` in your private profile. Only the normal work TUI reads
that default. An explicit config takes precedence. `--demo`, `--db PATH`,
`--watch-agents` and CLI subcommands skip automatic loading.

Press `0` then `N` for a new request, or pick a task and press Enter to write.
Review the prompt (Space to continue), then press `y` to send. With this
example Codex runs in the background and records its reply even if you
close the TUI. New Inbox items also get a [review prompt](docs/dispatcher.md).
Press Esc to leave a note alone or `s` on an Inbox item to request a review.
To send a queued message later, open the same DB with that option, press
`0`, pick the item with `j`/`k` and press `s` to preview it. Each queued or
running item has its own row. The reply appears on the item. A separate
process watching the same DB can read pending messages even before you
confirm. Use a separate `--db PATH` if you already run such a watcher.

For implementation, add a trusted Git root to the Codex configuration above.

```json
{
  "workspaces": [
    {"name":"app","path":"/home/me/src/app","worktree":true,"worker":true}
  ]
}
```

Press `0`, then `N`, enter `/work app Fix the failing test` and confirm the
preview. This opts that item into a writable worktree. You can send follow-up
instructions, review permission requests and resume the same thread. See
[implementation workers and GitHub/Slack monitoring](docs/workers.md).

For Claude Code, change the provider to `claude` and point the executable at
Claude Code. For other noninteractive agents, use a trusted executable that
reads a prompt on stdin and writes a UTF-8 report to stdout.

```json
{"provider":"command","mode":"trusted","name":"local-agent","executable":"/home/me/bin/my-agent","args":["--stdin"],"workspace":"/home/me/src/project"}
```

The arguments are literal, optional and visible in the preview and process
list. Keep secrets out of them. A command runs with your permissions and
can write or send data. Only use a program and arguments you trust.
See the [command protocol and limits](docs/trusted-launch.md#ほかの-cli-を使う).

#### Following work

GTD box, assignee and agent run are independent. `2 次の行動` lists only what
you move next. While an agent holds a next action, look for it in the
Agents pane. One mark before the title tells where your words stand.
`◌` means the message is queued and a
spinning `⠋` means an agent has them or is running. An unread agent reply
turns the row's text green (the cursor on it is green, too) and lifts the row
to the top of its box, below a live approval, until you read it; the other rows
keep their order, and the cursor stays on the item it was on. A reply is read
when you move off it (another row, box or agent) after it was open for five
seconds or more; a glance leaves it unread, and staying on it does not read
it. A reply just read leads the read rows of its box, the latest read first,
until lazygtd restarts, so it does not jump back to its old place.
Details spell it out with who has them and how long ago you wrote.

The title stays the request as written; each box puts what matters there in
front of it, so a long row clips the part you already know. `2 次の行動` leads
with the first line of your turn (`your_turn`, set by `handback`) when there
is one (`lazygtd を開き直して一覧を確かめる · 題名`), and `4 連絡待ち` with since
when and on whom it waits (`11/24〜 who · 題名`, the year only when it is not
this one's).

The Agents pane (`エージェント`) sits on top of the boxes, as tall as half a
box, as `4 連絡待ち` is. With the optional `--watch-agents` integration it also lists the
orchestrator (`窓口`), each worker bound to an item (the first line of the
item's directions is `worker: <session name>`) that holds your words, waits for
them or runs, and lazygtd's own runs. A row names the item and what the agent
does now (`⠋ impl-x #52 · 届けて2分 · 題名`).
`0` (or a click on a row) gives the pane the focus: `j`/`k` pick an agent (the
pane keeps its height and scrolls to the one picked, one line each), and
Details shows the conversation with it, drawn like an item's but oldest first,
opening at its end on what it does now and following what is said. `Enter` writes to it, `g` (or a second click) opens its item, and
`Esc` goes back to the box. The conversation joins two sources by time: the
item's messages in the database, with `◌`, `⠋` and `●` for where your words
stand, and, with `--watch-agents`, the end of the session's Claude Code
transcript (`~/.claude/projects/*/<session>.jsonl`), read on its own thread.
From the transcript only words are shown: what the agent was asked, what it
wrote and what a worker reported, long ones cut short; no tool calls or output.
A message goes onto the item the worker holds. A worker without one gets a new
item in `4 連絡待ち` bound to it, and words to the orchestrator go onto one item
of their own, `窓口との会話` in `6 資料`, reused while it is open. The orchestrator
hands them over as it does any reply, and a message is never an approval.
The rows come from the database alone. Open the TUI with
`--watch-agents /absolute/path/to/claude` to also read `claude agents --json`
every few seconds on its own thread, so rows show running sessions that are
busy and the step each is on (`⠋ impl-x #52 · 実装する（2/4） · ゴール`), read from
its Claude Code task list; the goal in its tasks' `metadata.goal` (what the
worker was given to do) takes the title's place when it has one. A slow or failing listing never holds the screen;
the pane then says `一覧を読めません` and keeps the database's rows. In the
conversation at the end of an item's Details (`エージェントとの会話（新しい順）`,
newest first, so the latest reply is at its top below the item's body), your
words sit on a raised background behind
a thick blue `▌`, and the agent's behind a thin green `│`, so the turns stand
apart at a glance. In the TUI, `a` switches assignee and `i` saves
directions without sending anything. Try `lazygtd --demo`, press `4`, select the
AI task, then press `s`. Or press Enter and write a follow-up directly in the
reply box. This uses a fake agent, returns the task to `2 次の行動`, and keeps
it open for your review.

#### Running from the CLI

For the built-in Codex and Claude Code providers, you may also specify a
`"model"`. The workspace must be an existing absolute path you trust. Verify which
account you are using. Use a trusted official CLI and workspace; the provider's own settings and
capabilities are outside lazygtd's isolation boundary. File tools are not
requested by default; `allow_file_reads: true` explicitly requests read-only
file tools. `"mode": "trusted"` launches the CLI with your normal settings
instead (see below). Don't use this as a sandbox or send work data without authorization.
The default configuration requires confirmation and never registers credentials.

1. Set assignee and directions with TUI, or run `assign ID REV agent` and
   `instruct ID REV "directions"` (each edit increments the revision).
2. `lazygtd agent-preview ID agent.json` prints the destination, workspace, revision
   and exact outbound prompt without connecting.
3. `lazygtd agent-run ID REV agent.json --send` submits the exact preview.
   Queued conversation includes the task body and recent previous turns.
   The TUI can also be opened with `--agent-config agent.json`, with an outgoing
   preview followed by a separate explicit confirmation. Do not include secrets or confidential
   material you are not authorized to send. Use the preview's revision.
4. `lazygtd agent-status ID` in another terminal or the TUI detail pane shows
   current activity and then the report or failure. With `--db PATH`, pass
   the same DB to each command.

The worker cannot mark a GTD task complete via its response. The app reserves
at most one active run per task; the exit status and provider protocol
determine the result. A report or failure makes the task visible in Next Actions under your responsibility. Fresh setup and existing v1–v14 databases use the same v15
schema; older binaries cannot open a migrated database. See [storage design and spec progress](docs/spec-progress.md).

#### Two launch modes

- **Read-only (default).** For research and planning in a trusted
  workspace. lazygtd requests the provider's read-only tool restrictions,
  does not load your hooks, MCP servers or skills, narrows the environment,
  and does not bypass permission prompts. This is not OS isolation for
  arbitrary or untrusted repositories.
- **Trusted (explicit opt-in only).** For work that is more than reading:
  implementation, pushing your own branch, or drafting text to post
  elsewhere. lazygtd launches the official CLI with your normal settings or
  runs your configured command, so
  whether the agent can write, push or post is decided by the CLI's
  permission settings and your own hooks, not by lazygtd. Only choose it
  with a CLI configuration you already rely on to guard approvals and
  outbound actions.

In trusted mode lazygtd does not isolate the process, and the safeguards for
approvals and outbound actions belong to your settings (hooks and similar).
lazygtd's part is to make the choice visible: every preview and confirmation
says that the launch is trusted, which settings the CLI will read, and which
rules file is passed. Demo mode cannot use either mode. See
[trusted launch](docs/trusted-launch.md).

Optional integrations:
- [GitHub PR monitoring](docs/pr-watch.md) while the TUI runs: public repositories, or private ones with `--watch-private`.
- [Resume an exact Codex or Claude Code session](docs/agent-sessions.md).
- [Background and parallel runs](docs/background-runs.md) (Codex or trusted Claude Code).
- [Choose a workspace per item](docs/workspaces.md), optionally in a git worktree.
- [Answer approvals, send confirmations and permission prompts in the TUI](docs/approval-hook.md), handed to your own hooks.
- [A dispatcher item](docs/dispatcher.md) that hears about new inbox items and sorts them with the CLI.
- [Live, narrowly scoped Codex and Claude review](docs/approvals.md) (read-only mode only).

Only implementation workers and opt-in Claude hooks relay live permission
decisions. Monitoring runs while `lazygtd watch github|slack|all --loop` is
running. Import from the old Hub is outside this scope. Real runs are foreground in the
launching terminal unless the configuration opts into background runs. A forced process shutdown may leave an active record
that needs manual recovery. After verifying the worker really stopped, run
`agent-recover ID RUN --confirmed-stopped`. This only repairs the local record,
it does not stop a live process. Demo mode never calls any configured agent. Work data is
not synchronized with dotfiles or Linear.
