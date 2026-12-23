# lazygtd から Codex に実装を依頼する

lazygtd が項目ごとに Git worktree を用意し、Codex をバックグラウンドで起動する。
起動、追加指示、許可の確認、結果の受け取りは同じ DB で完結する。
dotfiles、常駐の orchestrator、エージェント用スキルは不要。

## 準備

Git とログイン済みの Codex CLI が必要。Codex 0.179.0 で動作を確認した。
[仕事用 DB](../README.md) の隣の `agent.json` に、実在する絶対パスで設定する。
Unix では自分だけが読み書きできるようにする。例では通常の相談は読み取り専用で、
`app` を選んだ項目だけが実装用になる。

```json
{
  "provider": "codex",
  "executable": "/home/me/.local/bin/codex",
  "workspace": "/home/me/notes",
  "mode": "readonly",
  "background": true,
  "max_parallel": 2,
  "workspaces": [
    {"name": "app", "path": "/home/me/src/app", "worktree": true, "worker": true}
  ]
}
```

- `path` は信頼する Git リポジトリのルート。存在しない `worker` 候補は読み飛ばし、
  その名前への依頼は断る。別の場所で代わりに実行することはない。
- 実装用は [trusted](trusted-launch.md) で、CLI の設定やリポジトリの指示、Git の hook も信頼する。
  `workspace-write`、ネットワーク既定オフ、許可は要求ごとに確認、環境変数の引き継ぎは限定する。
  worktree は変更を分ける手段で、OS や Git の管理領域の隔離を保証しない。
- `background` は必須。`dispatcher_auto`、明示的な `resume_session`、
  `permission_mode` の `read-only` とは併用できない。同じ項目は同時に 1 件まで。

## 操作

1. `0` → `N` で `/work app 空の入力で落ちる問題を修正して回帰テストを追加して` と書き、Enter。
   既存の項目なら `t` で `workspace=app` に設定し、その項目で Enter を押して依頼を書く。
2. 送信先、権限、依頼本文を確認する。長い場合は Space で続きを読み、`y` で実行する。
   Esc で未送信のまま残し、後から `0` で項目を選び `s` で確認し直せる。
   プレビューでは worktree を作らない。
3. `0` で進捗を確認する。追加指示は同じ項目で Enter から入力し、再び送信を確認する。
   実行中は同じターンに届け、受領を確認できた分だけ送信済みにする。
   終了後は同じ worktree と保存済みのセッションを再開する。
4. 許可要求は `2` の Next Actions で選び、詳細を最後まで読んで `y` で許可、`n` を 2 回で拒否。
   `!` の問いの一覧からも回答できる。許可できるのは TUI だけ。
   コマンドと差分は 1 回分、ファイルやネットワークへの追加権限は表示された範囲でそのターン中だけ有効。
   未対応の要求、対象が違う要求、180 秒以内に回答がない要求は許可しない。
5. 完了したら報告内のパスとブランチを確認する。変更はレビュー用に残る。
   lazygtd は自動でコミット、push、投稿、マージ、worktree の削除を行わない。

初回は起動時のローカル HEAD から `codex/lazygtd-<項目ID>-<識別子>` を作る。
元の作業場所の未コミット変更は引き継がない。作成先は DB の隣の `worktrees/`。
DB が対象リポジトリの中にある場合はリポジトリの隣を使う。
再開時にリポジトリやブランチが違う場合、保存済みの作業場所が消えた場合は停止する。

TUI を閉じても実装は続く。実装ターンの制限は 1 時間で、許可の期限は閉じている間も進む。
`lazygtd agent-status ID` でも状態を確認できる。CLI からは
`agent-preview ID CONFIG` で確認し、`agent-run ID REV CONFIG --send` で明示的に送る。
実行中の追加指示には [Codex app-server](https://developers.openai.com/codex/app-server/) を使う。
通常の [codex exec](background-runs.md) や Claude Code への実行中の追加送信には対応していない。

## Claude Code の hook

Unix で [trusted の Claude Code](trusted-launch.md) を使う場合、設定に
`"worker_hooks": true` を足すと、その起動の `--settings` に
[PermissionRequest と PostToolUse](https://code.claude.com/docs/en/hooks) を渡す。
`lazygtd worker-hook` が実行 ID を照合し、許可の確認とツール名の進捗を記録する。
全体の設定への hook の追加は不要。ほかの許可 hook は
`LAZYGTD_WORKER_HOOKS=1` と実行情報がそろった場合に回答を控え、二重回答を避けられる。
この値自体は許可を表さない。許可要求の入力は DB に保存される。
CLI が hook と実行環境を引き継ぐ必要がある。別途設定する [on_approval](approval-hook.md)
は承認・送信確認用で、実行中の許可要求には使わない。

## GitHub と Slack の見張り

Python 3.9 以降で、バイナリに同梱したスクリプトを実行する。外部サービスは読み取りのみ。
`--dry-run` でも問い合わせを行い、ローカルの項目と既読記録は変更しない。

```fish
lazygtd watch github --dry-run
lazygtd watch github
lazygtd watch slack
lazygtd watch all --loop
```

- GitHub はログイン済みの `gh` が必要。指名されたレビュー依頼、自分の PR の CI 失敗や
  レビュー、コメントなどを Inbox に取り込む。GitHub の初回は過去のコメントを既読にする。
  Slack の実行順に依存せず、取得が 0 件でも初回完了を記録する。
  ドライランや取り込み途中の失敗では初回を完了しない。
  連絡待ちの監視対象 PR がすべて閉じたら次の行動に戻す。
- Slack は環境変数 `LAZYGTD_SLACK_TOKEN` に
  [検索](https://docs.slack.dev/reference/methods/search.messages/) と
  [対象のスレッドの読み取り](https://docs.slack.dev/reference/methods/conversations.replies/) ができる
  ユーザートークンが必要。直近 7 日のメンションを最大 1,000 件検索し、返信済みを除く。
  トークンの代わりに [Claude Code の MCP](#slack-を-claude-code-の-mcp-で読む) でも読める。
  本文の代わりにリンクを登録する。取り込み後に返信したら、未編集のまま Inbox にある見張りの項目だけを済ませる。
- 単発実行は時間帯を問わない。`--loop` は起動した端末で動き、既定では平日の現地時間
  9 時から 19 時まで 30 分ごとに確認する。停止は Ctrl+C。TUI から自動起動しない。
  別の DB なら `lazygtd --db PATH watch github` のように指定する。
- DB ごとの `<DBファイル名>.watch/` に履歴と状態を保存する。同じ場所の `watch.json` で
  `work_days`（月曜が 1）、`work_start`、`work_end`、`ignore_authors`、`quiet_branches`、
  `bot_authors` を指定できる。DB と同じく非公開で管理する。

### Slack を Claude Code の MCP で読む

Slack のユーザートークンを用意できないときは、Claude Code に入れた Slack の MCP サーバーで読める。
見張りの `watch.json` に次を足す。あれば `LAZYGTD_SLACK_TOKEN` より優先する。

```json
{"slack_mcp": {"server": "example-slack", "user": "U0123456789", "model": "haiku"}}
```

- `server` はツール名 `mcp__<server>__slack_read_thread` の `<server>` の部分、`user` は自分の Slack の
  ユーザー ID。`model` は省略すると `haiku`。
- 1 回の確認で `claude -p` を 1 回、新しいメンションか、未編集の見張りの項目があればもう 1 回起動する。
  その分の Claude の利用枠を使い、Slack の本文は Claude に渡る。
- 許すのは `slack_search_public_and_private` と `slack_read_thread` だけ。公開・非公開チャンネルを検索し、DM は読まない。
- 取り込む内容は、モデルの文章ではなくツールの結果から読む。検索を最後のページまで読めなければ、何も記録せず失敗にする。
- 対応するのは、この 2 つのツールと同じ名前と出力の形を持つサーバーだけ。`claude` は `PATH` から探し、
  `LAZYGTD_WATCH_CLAUDE` で変えられる。
