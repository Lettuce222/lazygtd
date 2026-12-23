# バックグラウンドで並べて動かす

Codex と Claude Code は、`background` を有効にすると TUI を閉じても実行が続く。
`max_parallel` は DB 内で同時に動かせる件数（1〜16、既定 1）。上限に達したら
新たな起動は断る。同じ項目で同時に動かせる実行は 1 つ。

## Codex

[実装 worker](workers.md) を選んだ項目は `worker-<PID>` として動く。
専用の worktree と app-server で実装し、実行中の追加指示と許可の確認に対応する。
以下は通常のバックグラウンド実行の設定。

```json
{
  "provider": "codex",
  "executable": "/absolute/path/to/codex",
  "workspace": "/absolute/path/to/workspace",
  "mode": "readonly",
  "background": true,
  "max_parallel": 2
}
```

送信を確定すると lazygtd が実行ごとに専用のプロセスを起動する。本文は標準入力で
`codex exec --json` に渡し、進捗と最終回答、失敗を同じ DB に書き込んで終了する。
常駐の窓口や完了の問い合わせは不要。`lazygtd agent-status ITEM` で記録を読める。
`codex-<PID>` は記録を担当するプロセスの識別子。実行の制限時間は通常と同じ 10 分。

[起動モード](trusted-launch.md)は readonly と trusted に対応する。
[セッション保存と再開](agent-sessions.md)は任意。対話レビューとは併用できない。
再起動などで記録だけが実行中のまま残ったら、処理が止まったことを確かめてから
`lazygtd agent-recover ITEM RUN --confirmed-stopped` で記録を直す。

## Claude Code

[信頼する起動](trusted-launch.md)で保存型セッションを使う。
次に TUI か `agent-status ITEM CONFIG` で確かめたときに結果が入る。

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

### 終わりを見つける

- 起動のあと、`claude agents --json --all` の一覧から、lazygtd が付けた名前の
  セッションを 1 つだけ探し、その id（`attach`・`logs`・`rm` が取る値）を実行に結ぶ。
  見つからなければ、実行を失敗にする。
- TUI は 10 秒ごと、`agent-status ITEM CONFIG` は呼ばれるたびに、同じ一覧を読む。
  - `done` か `stopped`: 実行を終わりにする。最後の返事は、セッションの記録
    （`~/.claude/projects/*/<セッションの UUID>.jsonl`、`inherit_env` なら
    `CLAUDE_CONFIG_DIR`）の最後の assistant の文から取る。読めなければ、
    `claude logs <id>` で確かめるよう書く。
  - `blocked` で、記録が assistant の文で終わっている: 質問などで発言を終えて、返事を待っている。
    `done` と同じく最後の返事を取り込んで実行を終わりにし、`max_parallel` の枠を空ける。
    返事は lazygtd の項目に書く。
  - それ以外の `blocked`（ツールの許可や選択を待っている、記録を読めないなど）: 実行は動いたまま、
    activity を `blocked` にする。`claude attach <id>` で答える。
  - 一覧に無い: 外で消されたとみなし、実行を失敗にする。
- 設定を渡さない `agent-status ITEM` は、一覧を読まず、記録だけを出す。

### 進み具合を見る

- 一覧で見つけたセッションの UUID を、実行に結んで覚える（`agent-status` の `background_session`）。
- 詳細には、そのセッションの Claude Code のタスクの一覧（`~/.claude/tasks/<UUID>/<番号>.json`、
  `inherit_env` なら `CLAUDE_CONFIG_DIR`）から、ゴールとステップ（`[x]` 済み、`[>]` 進行中、`[ ]` これから）を出す。
  読めなければ、今までどおり activity だけを出す。CLI では `agent-progress ITEM CONFIG`。
- 前で動いた実行も、終わって結んだセッションがあれば、同じように出す。

### 片付ける

`lazygtd agent-cleanup ITEM RUN CONFIG` は、終わった実行のセッションを
`claude rm <id>` で一覧から外す。lazygtd は作業場所を消さない。`claude rm` が
自分で作った worktree を消すかどうかは CLI の決まりに従う。動いている実行と、
片付け済みの実行は断る。
