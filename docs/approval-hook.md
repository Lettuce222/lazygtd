# 承認・送信の確認・権限の確認を TUI で答える

承認が要る操作の守りは、使う人の hooks が持つ。lazygtd は承認の中身を解かず、
TUI で人が答えたことを、使う人のコマンドに渡すだけにする。

## 承認を hooks に渡す（`on_approval`）

承認を受け取る実行ファイルの絶対パスを、TUI の引数かエージェントの設定に書く。両方にあれば引数を使う。

```sh
lazygtd --on-approval /absolute/path/to/your/approval-writer
```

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
  CLI からは呼ばない。CLI の `questions ID CHOICE` は、承認と送信の確認の問いには 2（見送る）だけを
  書ける（1 は「承認は TUI で答えてください」で exit 1）。
- 標準入力に次の JSON を渡す。30 秒で終わらなければ止めて失敗にする。
- 先に `on_approval` を呼び、終了コード 0 のときだけ答えを記録する。0 以外なら答えは記録せず、
  問いは開いたまま（もう一度承認できる）。標準エラーの最初の 1 行（200 文字まで、見えない文字は
  `⟨U+XXXX⟩` の形）を理由として、状態の行と項目の詳細に出す。
- `on_approval` が無いときは、答えを記録するだけで、承認は書けていないと出す。

```json
{
  "question": 7, "kind": "approval", "item_id": 12, "run_id": 3,
  "title": "…", "body": "…", "choice": {"id": 1, "label": "承認する"},
  "command": "…", "draft_path": null, "draft_sha256": null, "destination": null,
  "action": {"type": "bash", "worker": "…"},
  "token": "<64 桁の 16 進>"
}
```

- 答えるたびに 1 回だけの token を作り、持ち主だけが読めるファイル（`0600`、持ち主だけが入れる
  一時フォルダの中）に書く。そのパスを環境変数 `LAZYGTD_APPROVAL_TOKEN_FILE` で渡す。
  ファイルは、コマンドが終わったら消す。token は呼び方の取り違えを見つけるためのもので、
  同じユーザーのほかのプロセスも同じ形のファイルを作れる。TUI から呼ばれたことを確かめるには、
  呼ばれた側がプロセスの親（lazygtd の実行ファイル）なども見る。
- 「1 回だけ使える承認」をどう書き、どう使うかは、呼ばれた側（使う人の hooks）が決める。

## 承認の問いにコマンドと下書きを持たせる

`question-import` の JSON に、kind `approval` と `send` なら次のものを書ける。

- `command`: 実行するコマンドの全文（16 KiB まで）
- `draft_path` と `draft_sha256`: 送る下書きの絶対パスと、その sha256。`draft_path` を書くなら
  `draft_sha256` も要る（kind `approval` でも）。登録・表示・承認の 3 回で中身を照らす。
- `action`: `on_approval` にそのまま渡す JSON の object（16 KiB まで）。MCP のツールと引数、
  実行する人など、コマンドの形にならないものを書く。lazygtd は中身を解かず、整形した全文を出す。

TUI の問いの画面は、次の順に出す。

1. 題（と残り時間）
2. lazygtd の欄: 送り先、実行するコマンド、下書きのパスと sha256 と全文、action。
   Markdown を通さず 1 行ずつそのまま出し、改行とタブのほかの制御文字・書式の文字（ゼロ幅の文字、
   向きを変える文字、異体字セレクタ、U+0020 でない空白など）は `⟨U+200B⟩` の形で出す。
3. 「問いを出した側の説明」: 本文（Markdown）
4. 選択肢と、承認すると呼ぶ `on_approval` のパス

全文を最後までスクロールするまで「承認する」を選ばせない。別の問いに移ったときは、先頭から読み直す。

### 次の行動の中で答える

答えを待つ問いは、次の行動（欄 2）の先頭に 1 行ずつ強調して並ぶ。j/k でフォーカスすると、
Details に問いの画面と同じ中身（上の 1〜4）を出し、ダイアログを開かずに答えられる。

- `y`: kind `approval`・`send` は「承認する」「送る（承認）」、`permission` は「許可する」。
  Details で全文を最後の行まで表示するまでは答えず、最後まで読むよう案内する（Space・PgDn・Ctrl+D・
  ホイールで読む）。一度最後まで表示したら、上に戻しても承認できる。別の行に移ると読み直し。
  `desk`・`worker` は推奨の選択肢（推奨が 1 つのときだけ）。
- `n`: 「見送る」（`permission` は「拒否」、選択肢が 2 つの `desk`・`worker` は推奨でないほう）。
  取り消せないので、2 回続けて押したときだけ答える。1 回目は確かめを出し、ほかのキーでやめる。
- `o`: 文で答える（`send` は直しを頼む、`permission` は理由を書いて拒否）。`approval` は文で
  答えられない。
- `Enter`・`!`: 今までの問いの画面を開き、番号で選ぶ（選択肢が 3 つ以上のときなど）。数字キーは
  欄の切り替えのまま。
- 承認の呼び方は問いの画面と同じ。`on_approval` を先に呼び、`send` は Details に出した下書きと
  登録のものが今の中身と合うときだけ承認する。
- マウスのクリックは問いの行にフォーカスするだけで、答えない。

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
