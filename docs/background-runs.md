# バックグラウンドで並べて動かす

信頼する起動（[trusted-launch.md](trusted-launch.md)）の Claude Code は、実行を
起動した端末の前で待たずに、バックグラウンドのセッションとして動かせる。
TUI を閉じても実行は続き、次に TUI か `agent-status` で確かめたときに結果が入る。

```json
{
  "provider": "claude",
  "executable": "/absolute/path/to/official/claude",
  "workspace": "/absolute/path/to/trusted/project",
  "mode": "trusted",
  "session_mode": "persist",
  "background": true,
  "max_parallel": 2
}
```

- `background`（trusted の Claude Code だけ）: `claude --bg --name lazygtd-<項目>-<実行>` で
  起動する。送る文はコマンドの引数で渡す（`--` のあと）。バックグラウンドのセッションは
  CLI が保存するので、`session_mode: persist` を明示する。`resume_session` も使える。
  引数は同じマシンのほかのユーザーからプロセスの一覧で見えることがあるので、共有の
  マシンでは使わない。
- `max_parallel`（`background` のときだけ、1〜16、既定 1）: DB の中で同時に
  `running` にしてよい実行の数。上限に達していると、起動の前に断る。
  1 項目に動いている実行は 1 つの決まりは今のまま。

## 終わりを見つける

- 起動のあと、`claude agents --json --all` の一覧から、lazygtd が付けた名前の
  セッションを 1 つだけ探し、その id（`attach`・`logs`・`rm` が取る値）を実行に結ぶ。
  見つからなければ、実行を失敗にする。
- TUI は 10 秒ごと、`agent-status ITEM CONFIG` は呼ばれるたびに、同じ一覧を読む。
  - `done` か `stopped`: 実行を終わりにする。最後の返事は、セッションの記録
    （`~/.claude/projects/*/<セッションの UUID>.jsonl`、`inherit_env` なら
    `CLAUDE_CONFIG_DIR`）の最後の assistant の文から取る。読めなければ、
    `claude logs <id>` で確かめるよう書く。
  - `blocked`: 実行は動いたまま、activity を `blocked` にする。`claude attach <id>` で答える。
  - 一覧に無い: 外で消されたとみなし、実行を失敗にする。
- 設定を渡さない `agent-status ITEM` は、一覧を読まず、記録だけを出す。

## 進み具合を見る

- 一覧で見つけたセッションの UUID を、実行に結んで覚える（`agent-status` の `background_session`）。
- 詳細には、そのセッションの Claude Code のタスクの一覧（`~/.claude/tasks/<UUID>/<番号>.json`、
  `inherit_env` なら `CLAUDE_CONFIG_DIR`）から、ゴールとステップ（`[x]` 済み、`[>]` 進行中、`[ ]` これから）を出す。
  読めなければ、今までどおり activity だけを出す。CLI では `agent-progress ITEM CONFIG`。
- 前で動いた実行も、終わって結んだセッションがあれば、同じように出す。

## 片付ける

`lazygtd agent-cleanup ITEM RUN CONFIG` は、終わった実行のセッションを
`claude rm <id>` で一覧から外す。lazygtd は作業場所を消さない。`claude rm` が
自分で作った worktree を消すかどうかは CLI の決まりに従う。動いている実行と、
片付け済みの実行は断る。
