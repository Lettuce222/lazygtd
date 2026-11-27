# 承認・送信の確認・権限の確認を TUI で答える

承認が要る操作の守りは、使う人の hooks が持つ。lazygtd は承認の中身を解かず、
TUI で人が答えたことを、使う人のコマンドに渡すだけにする。

## 承認を hooks に渡す（`on_approval`）

エージェントの設定に、承認を受け取る実行ファイルの絶対パスを書く。

```json
{
  "provider": "claude",
  "executable": "/absolute/path/to/official/claude",
  "workspace": "/absolute/path/to/trusted/project",
  "on_approval": "/absolute/path/to/your/approval-writer"
}
```

- `on_approval` は `executable` と同じ決まり（普通のファイル、実行できる、グループやほかの人が
  書けない）で、読み込むときと呼ぶ直前に確かめる。
- TUI で kind `approval` か `send` の問いに「承認する」「送る（承認）」を選んだときだけ呼ぶ。
  CLI の `questions ID CHOICE` からは呼ばない（記録だけ）。
- 標準入力に次の JSON を渡す。終了コード 0 なら渡せた、ほかは「承認は書けていません」と
  項目の詳細と状態の行に出す。30 秒で終わらなければ止めて失敗にする。

```json
{
  "question": 7, "kind": "approval", "item_id": 12, "run_id": 3,
  "title": "…", "body": "…", "choice": {"id": 1, "label": "承認する"},
  "command": "…", "draft_path": null, "draft_sha256": null, "destination": null,
  "token": "<64 桁の 16 進>"
}
```

- 答えるたびに 1 回だけの token を作り、持ち主だけが読めるファイル（`0600`、持ち主だけが入れる
  一時フォルダの中）に書く。そのパスを環境変数 `LAZYGTD_APPROVAL_TOKEN_FILE` で渡す。
  呼ばれた側は、ファイルの token と JSON の `token` が同じことで、TUI から呼ばれたことを確かめる。
  ファイルは、コマンドが終わったら消す。
- 「1 回だけ使える承認」をどう書き、どう使うかは、呼ばれた側（使う人の hooks）が決める。

## 承認の問いにコマンドと下書きを持たせる

`question-import` の JSON に、kind `approval` なら `command`（実行するコマンドの全文、16 KiB まで）と
`draft_path`（送る下書きの絶対パス）を書ける。TUI はそれを問いの本文と一緒に出し、
全文を最後までスクロールするまで「承認する」を選ばせない。

## 送信の確認待ち（kind `send`）

エージェントが外に出す文面（PR のコメントなど）を下書きしたら、kind `send` の問いにする。

```json
{
  "item_id": 12, "run_id": 3, "kind": "send",
  "title": "PR にコメントを送りますか", "body": "レビューへの返事です",
  "destination": "example.invalid/owner/repo/pull/1",
  "draft_path": "/absolute/path/to/draft.md",
  "draft_sha256": "<下書きの sha256>",
  "command": "gh pr comment 1 --body-file /absolute/path/to/draft.md"
}
```

- `destination`・`draft_path`・`draft_sha256` が要る。登録するとき、下書き（1 MiB までの UTF-8 の
  普通のファイル、symlink は不可）の sha256 が `draft_sha256` と違えば断る。
- TUI は下書きの全文を読み込んで出す。出した中身の sha256 が登録のものと違えば、承認させない。
  承認を選んだときにもう一度読み、出したものと登録のものの両方と合うときだけ `on_approval` に渡す。
- 選択肢は「送る（承認）」と「見送る」。`t` で直しを頼む文を書ける。実行に結んだ問いなら、
  その文は [実行のセッションを再開して](agent-cli.md#問いの答えを届ける) 届ける。

## 権限の確認を待つ（`question-wait`）

外の hook（Claude Code の PreToolUse など）が、期限付きの問いを書いて答えを待つ口。

```sh
lazygtd --db "$LAZYGTD_DB" question-wait permission.json --timeout 120
```

- JSON は kind `permission` の問い。`--timeout` は 1〜180 秒。
- 答えか期限まで待ち、標準出力に `{"id", "decision", "expired", "choice", "reason"}` を出す。
  `decision` は、許可なら `allow`、拒否と理由を書いた拒否なら `deny`（理由は `reason`）、
  「ターミナルで決める」なら `ask`。
- 期限が過ぎたら問いは閉じ（答えられなくなる）、`decision: deny`・`expired: true` を返す。
- 外に出る操作かどうかの判断は、呼ぶ側の hook が持つ。lazygtd は選択肢を出し、答えを返すだけ。
