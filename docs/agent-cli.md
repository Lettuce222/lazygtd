# エージェントから CLI で項目を扱う

Codex や Claude Code などのエージェントが、lazygtd の項目を作る・読む・直す・閉じるための使い方。
TUI を開かずに、1 回のコマンドで 1 つの書き込みをし、結果を JSON で受け取る。

## 決まり

- 書き込みのコマンドは、`add` を除いて `ID REV` を取る。REV が今の revision と違えば、
  何も変えずに exit 3 で終わる。`show ID` で読み直してから、やり直すかを決める。
- 書き込みが成功すると、結果の項目を 1 行の JSON で標準出力に書く。次の書き込みには、
  その `revision` を使う。中身が変わらない書き込み（同じ題名への `retitle` など）は、
  revision を上げずに今の項目を返す。
- 失敗は exit 1（revision の食い違いだけ exit 3）で、理由は標準エラーに出る。
- 項目の変更と履歴（event）は、1 つのトランザクションでまとめて書く。途中で失敗したら何も残らない。
- 書き込みに `--by NAME` を付けると、event の actor に `agent:NAME` として残る。付けなければ `user`
  （`reply` は `agent`、`watch-resolve` は `system:watch`）。NAME は 1〜64 文字の ASCII 英数字と `-` `_` `.`。
- `--` のあとの引数は、`--` で始まってもオプションとして読まない。
- `--db PATH` はコマンドの前に置く。エージェントごとに別の DB を使うときも同じ。

## 作る

```sh
lazygtd add "レビューの返事を待つ" \
  --box waiting --assignee me \
  --meta who=レビュアー --meta follow_up=2026-12-01 \
  --meta since=2026-11-20 --meta source=https://example.invalid/pr/1 \
  --body-file notes.md --by importer
```

- 箱・担当・planning の欄・本文を一度に渡し、1 つのトランザクションで作る。
  どれかが誤っていれば、項目を作らずに失敗する。
- `--box` を省くと `inbox`、`--assignee` を省くと `me`。
- `--meta KEY=VALUE` は欄ごとに 1 回。`links` だけは繰り返すと 1 行ずつ足す。
  `who`・`follow_up`・`then`・`watch` は `--box waiting` のときだけ、`outcome`・`short` は `--box projects` のときだけ受け付ける。
- `since` は箱に入った日（YYYY-MM-DD）。`inbox` 以外に作るときに省くと今日になる。
  連絡待ちを始めた日など、今日でない日を残すときに渡す。`move` で箱を変えると、その日に書き換わる。
- 連絡待ちの一覧の行は、題の前に `since` と `who` の 1 行目を出す（`11/24〜 who · 題名`）。題には待っている中身を書き、誰を待つかは `who` に書く。
- `source` は項目の出どころ（チャットのスレッド、PR、ほかの仕組みでの id など）。URL か短い文で、どの箱でも使える。

## 本文の渡し方

長い Markdown は、引数ではなくファイルか標準入力で渡す。シェルの引用や長さの上限で中身が変わらないようにするため。

| 書き方 | 使えるコマンド |
| --- | --- |
| `--body-file PATH` | `add`、`edit-body`、`step-add`、`reply` |
| `--body -`（標準入力） | `add`、`edit-body`、`step-add`、`reply` |
| 位置の `-`（標準入力） | `edit-body ID REV -`、`reply ID REV --as agent -` |
| 引数の文字列 | 今までどおり |

本文は 32000 バイトまでの UTF-8。どの渡し方でも同じに入る（改行の CRLF は LF にそろえる）。
1 つのコマンドに本文の渡し方は 1 つだけ。`edit-body` と `reply` では、`-` だけの本文は引数で渡せない。

## 直す

```sh
lazygtd retitle 12 3 "新しい題名"
lazygtd edit-body 12 4 - < body.md
lazygtd move 12 5 next
lazygtd meta 12 6 source https://example.invalid/issue/7
lazygtd assign 12 7 agent
lazygtd instruct 12 8 "再現手順を整理する"
```

`meta ID REV FIELD VALUE` の FIELD は `due` `follow_up` `who` `then` `watch` `outcome` `short` `links` `since` `source` `workspace`（[作業場所の候補の名前](workspaces.md)） `your_turn`（下の「あなたの番」）。
空の VALUE で欄を消す。

## 閉じる・開き直す

```sh
lazygtd done 12 9      # 済んだ
lazygtd archive 12 9   # 済まさずに閉じる
lazygtd reopen 12 10   # done と archive のどちらも開き直す
```

- `archive` は項目を消さない。event とステップのつながりは残り、`list` と TUI の箱から外れる。
  `list --all` と `show ID` で読める。物理的に消すコマンドは無い。
- プロジェクトのステップを `done` か `archive` で閉じると、並びの次のステップが「次の行動」に繰り上がる。
  まだ開いているステップのあるプロジェクトは、どちらでも閉じられない。
- `reopen` は閉じたときの箱に戻す。ステップは、プロジェクトが閉じていれば開き直せない（先にプロジェクトを開き直す）。
- 閉じた項目は、`reopen` のほかは書き換えられない（済んだステップをプロジェクトにつなぐ・外すのは除く）。

## 読む

```sh
lazygtd list --json --box next --assignee agent --open
lazygtd list --json --all
lazygtd show 12 --with conversation,steps
```

- `list --json` は、閉じていない（archive していない）項目を ID の順に返す。済んだものは含む。
  - `--box BOX`: その箱だけ（`review` と `desk` は TUI では「次の行動」に出るが、ここでは元の ID で絞る）
  - `--assignee me|agent`: その担当だけ
  - `--done` / `--open`: 済んだものだけ / 済んでいないものだけ
  - `--all`: archive したものも含める
- `show ID --with conversation,steps` は、項目の欄に `conversation` と `steps` の配列を足して返す。
  `--with` を省けば、今までどおり項目だけ。会話は新しいほうから 40 件まで。

## エージェントとして返事を書く

```sh
lazygtd reply 12 11 --as agent --body-file report.md --by researcher
```

- 会話に role `agent`、`run_id` 無し、未読の返事として入る。TUI では項目が「次の行動」に未読の印付きで出て、
  ユーザーが読むと既読になる。
- 次にその項目を lazygtd から実行するとき、この返事は「これまでの会話」としてプロンプトに入る。
- `message ID REV TEXT` はユーザーからの指示で、次の実行に渡す待ちの行に入る。エージェントの返事には使わない。
  TUI の「エージェントへ」も同じ。書くと手番がエージェントに移り（`agent_turn` が true）、項目は「次の行動」から
  「連絡待ち」に移る。`reply`・`agent-report`・`handback`・実行の終わりで手番がユーザーに戻り、「次の行動」にまた出る。
- 返事は、`agent_turn` が false の項目でも、未読があれば「次の行動」に戻す。
- `reply` は、実行が動いている項目には書けない。動いている実行からは、下の `agent-report` を使う。

## 実行の外で届けた指示を記録する

```sh
lazygtd message-delivered 12 31 impl-x --by orchestrator
```

- `message-delivered ID THROUGH TO` は、会話の ID が THROUGH までの、まだ実行に渡していないユーザーの指示を、
  lazygtd の実行の外で TO（worker の名前など、1〜64 文字）に届けたと記録する。窓口が「エージェントへ」の入力を
  worker に渡したあとに使う。
- 記録した指示は待ちの行から外れ、`pending_message` が false になり、TUI の（未送信）が「（TO に届けた）」になる。
  次に lazygtd から実行するときは、新しい指示ではなく「これまでの会話」としてプロンプトに入る。
- 手番（`agent_turn`）は変えない。エージェントが返事か handback をするまで、項目は「連絡待ち」のまま。
- revision を取らず、上げない（既読にするのと同じ扱い）。event も残さない。結果の項目を JSON で出す。

## あなたの番を戻す

```sh
lazygtd handback 12 14 --body-file next-step.md --by researcher
lazygtd handback-done 12 15
```

- `handback ID REV (TEXT | - | --body-file PATH)` は、エージェントがユーザーに戻す行動を、返事とは別に
  planning の `your_turn` に書く。項目は「次の行動」に出て、詳細の先頭に「あなたの番」として出る。
  一覧の行は、題の前に本文の空でない最初の行を出す（`lazygtd を開き直して一覧を確かめる · 題名`）。
  1 行目は、ユーザーが次にすることを言い切る短い文にする。
  手番もユーザーに戻す（`agent_turn` を false にする）。
  実行が動いている項目にも書ける（ほかの planning の欄は書けない）。`--by` を省いたときの actor は `agent`。
- 済んだら、TUI の `m` か `handback-done ID REV` で消す。event は kind `plan-meta`。

## 成果物のフォルダ

- `assets-init ID` は `<DB 名>.assets/<ID>/` を、持ち主だけが入れるフォルダ（`0700`）として作る
  （あれば何もしない）。`assets ID` はフォルダのパスと中身の名前を JSON で出す。
- 名前は `report.md` を先頭に、あとは名前の順。フォルダは末尾に `/`。隠しファイルと symlink は出さない。
- TUI の詳細にも同じ一覧が出る。`o` でフォルダを開く。

## 動いている実行から報告する・問う

lazygtd から起動したエージェントには、次の環境変数を渡す。

| 変数 | 中身 |
| --- | --- |
| `LAZYGTD_ITEM` | 項目の ID |
| `LAZYGTD_RUN` | 実行の ID |
| `LAZYGTD_DB` | DB のファイルのパス（CLI の `--db` に渡す） |

```sh
lazygtd --db "$LAZYGTD_DB" agent-report "$LAZYGTD_ITEM" --run "$LAZYGTD_RUN" --body-file progress.md
```

- `agent-report ID --run RUN (TEXT | - | --body-file PATH)` は、実行に結んだ agent の返事（未読）として会話に入る。
  revision は要らない。RUN がその項目の動いている実行でなければ断る（終わった実行、ほかの項目の実行も）。
  event は kind `reply`、actor は `agent`（`--by NAME` で `agent:NAME`）。
- `question-import JSON` の JSON に `run_id` を書くと、問いがその実行に結ばれる。`item_id` が要り、
  RUN がその項目の動いている実行でなければ断る。`questions` の一覧に `run_id` が出る。
- [バックグラウンドの実行](background-runs.md)でも、環境変数は Codex の `codex exec`、Claude Code の `claude --bg` に渡す。Claude Code の場合、
  セッションに届くかは CLI の動きによる。届かないときは、セッション名 `lazygtd-<項目>-<実行>` から読み取れる。

## 問いの答えを届ける

実行に結んだ問い（`run_id` のある kind `desk`・`worker`）に答えると、答えは「送る待ち」になる。
その実行（と項目のほかの実行）が止まったら、lazygtd はその実行の保存されたセッションを再開し
（Claude Code は `--resume`、[バックグラウンド](background-runs.md)の設定なら `--bg --resume`）、次の文だけを送る。

```text
lazygtd からの答えです（承認ではありません）

問い: <問いの題>
答え: <選んだ選択肢の番号と文面、または書いた文>
```

- TUI にエージェントの設定があれば、10 秒ごとに送る待ちの答えを送る。CLI では
  `lazygtd question-deliver QUESTION CONFIG` で送る（実行が動いていれば断り、送る待ちのまま）。
- 送れなかったら、項目の詳細に「届いていません」と理由を出す。TUI の `R` か `question-deliver` で送り直す。
  `question-status QUESTION` は状態（`pending` `sent` `failed`）と理由、送った実行を JSON で出す。
- 問いを出した実行が保存型のセッション（`session_mode: persist`）でなければ、再開できないので送らない。
  項目の作業場所や provider がその実行と違うときも送らない。
- kind `approval`・`permission` の答えは、この口では送らない（記録だけ）。
- 送った文は、会話にユーザーの発言として、送った実行に結んで残る。

## 出力の JSON

`add`・`show`・書き込みの結果と、`list --json` の要素は、次の形の項目になる。

```json
{
  "id": 12, "revision": 4, "title": "レビューの返事を待つ",
  "box_id": "waiting", "done": false, "archived": false,
  "assignee": "me", "instructions": "", "body": "…",
  "pending_message": false, "unread_reply": false,
  "planning": {
    "due": null, "calendar_action": false, "since": "2026-11-20",
    "follow_up": "2026-12-01", "who": "レビュアー", "then": null, "watch": null,
    "outcome": null, "short": null, "links": [], "source": "https://example.invalid/pr/1", "workspace": null, "your_turn": null
  },
  "project_id": null, "agent_review": false, "agent_active": false, "agent_turn": false
}
```

| 欄 | 意味 |
| --- | --- |
| `revision` | 次の書き込みに渡す値。書き込みのたびに上がる |
| `box_id` | `inbox` `next` `projects` `waiting` `someday` `reference`（古い `review` `desk` もある） |
| `done` / `archived` | 済んだ / 済まさずに閉じた |
| `pending_message` | まだ実行に渡していないユーザーの指示がある |
| `unread_reply` | ユーザーが読んでいないエージェントの返事がある |
| `project_id` | ステップなら属するプロジェクトの ID |
| `agent_review` / `agent_active` | 実行の結果がレビュー待ち / 実行中（実行中の項目は書き換えられない） |
| `agent_turn` | ユーザーが指示を書き、エージェントの返事か handback を待っている（TUI では「次の行動」に出さず「連絡待ち」に出す） |

`show --with` の `conversation` の要素は `{"id", "role": "user"|"agent", "body", "run_id", "read", "written_at", "delivered_to"}`（`delivered_to` は `message-delivered` で記録した届け先）、
`steps` の要素は `{"id", "revision", "title", "state"}` で、`state` は `next` `waiting` `planned` `review` `done` `archived` など。

## 履歴

どの書き込みも event の表に 1 行を残す（kind は `add` `move` `done` `archive` `reopen` `retitle` `edit-body`
`assign` `instruct` `message` `reply` `plan-meta` `step-attach` `step-detach` `step-reorder`）。
ステップの繰り上げなどの規則による変更は、actor `system:planning` で残る。
DB の版は v15（実行履歴の provider に `command` を追加）。v1〜v14 の DB は開いたときに移行し、古いアプリでは開けなくなる。
