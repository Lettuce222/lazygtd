# 依頼と Inbox の振り分け

## 本体から直接依頼する

仕事用の `work.sqlite3` と同じ場所に `agent.json` を置くか、
`lazygtd --agent-config PATH` で[起動設定](background-runs.md)を指定する。
dotfiles や常駐する窓口は要らない。仕事用の設定を一時的に外すには `lazygtd --no-agent` を使う。

- [実装 worker](workers.md) を登録しておくと、`0` → `N` から
  `/work 作業場所名 依頼文` で Codex に専用 worktree での実装を依頼できる。
- `0` → `N` で新しい依頼を書き、Enter で独立した項目を作る。
  送信先と本文を確認して `y` を押す。長い本文は Space で続きを表示し、`g` で先頭に戻る。
  Esc で未送信のまま残せる。`0` で未送信の項目を選び、`s` で再確認できる。
- 設定に `"confirm_send": false`（既定は `true`）を加えると、TUI で依頼や返事を書いて
  Enter を押したときに、確認画面を出さずにそのまま送る。`s` で送るときと、`inbox_review` や
  振り分け係の知らせでは今までどおり確認する。起動できなかった依頼は未送信のまま残る。
  エージェントが外に出す操作の承認や権限の確認は変わらない。
- Inbox の指示のない項目で `s` を押すと、題と本文を使って質問への回答、次の行動の提案、
  メモの要約を依頼できる。設定に `"inbox_review": true` を加えると、TUI を開いてから
  追加された項目について一度ずつ確認画面を出す。Esc なら会話を追加せず Inbox に残す。
  起動前の項目は自分で選んだときだけ送る。既定は無効で、`dispatcher_item` とは併用できない。
- 設定に `"inbox_auto": true`（既定は `false`）を加えると、自分が Inbox に入れた項目に、
  確認なしでエージェントが着手する。TUI を開いている間、約 10 秒ごとに古いものから 1 件ずつ、
  項目ごとに起動する。TUI を閉じている間に入れたものや、前から Inbox にあるものも、次に開くと対象になる。
  - 対象は actor が `user` の、会話も実行もまだない項目だけ。`lazygtd watch` のように `--by` を付けて
    入れた項目は、外の人の文面を含むので自動では着手しない（`s` で依頼する）。
  - `max_parallel` の件数が動いている間は待つ。起動できなかったものは未送信で残り、自動では再試行しない。
  - 着手させたくないメモは、いつかやる・資料など Inbox 以外に入れる。
  - `inbox_review`・`dispatcher_item` とは併用できない。`--codex-review`・`--claude-review` では動かない。
- 実行結果は元の項目の会話に入り、次の行動で確認できる。追加の指示はその項目で Enter。
  [バックグラウンド実行](background-runs.md)なら TUI を閉じても開始済みの依頼は続く。
  閉じている間に新しい項目を監視したり、未送信の依頼を自動送信したりはしない。

## 振り分け係を一つの項目にまとめる場合

inbox に入れたものの振り分け（その場で答える、エージェントに任せる、方針を相談する）と、
次の 1 件の提案を、1 つのエージェントに任せる。lazygtd は知らせるだけで、
項目を動かすのは振り分け係のエージェントが CLI（[agent-cli.md](agent-cli.md)）で行う。

```json
{
  "provider": "claude",
  "executable": "/absolute/path/to/official/claude",
  "workspace": "/absolute/path/to/trusted/project",
  "mode": "trusted",
  "session_mode": "persist",
  "rules_file": "/absolute/path/to/dispatcher-rules.md",
  "dispatcher_item": 1,
  "dispatcher_auto": false
}
```

- `dispatcher_item`: 振り分け係にする項目の ID。[信頼する起動](trusted-launch.md)
  （`mode: trusted`）と[保存型のセッション](agent-sessions.md)（`session_mode: persist`）が要る。
  決まりのファイル（`rules_file`）に、振り分けの決まりと使ってよい CLI を書く。
- 振り分け係の項目は、最後に結んだセッションを自動で再開する（`resume_session` を書けば、それが優先）。
  会話は 1 つのセッションに続く。
- `dispatcher_auto`（既定 `false`）: `true` なら確認の画面を出さずに送る。

## 知らせ方

- TUI は 10 秒ごとに、まだ知らせていない inbox の項目（済み・archive と振り分け係の項目自身を除く、
  1 回に 50 件まで）を探す。あれば、振り分け係の項目にだけ、次のメッセージを未送信の指示として足し、
  その項目を「知らせ済み」として覚える。

  ```text
  新しい inbox の項目:
  - #12 題
  - #13 題
  ```

- 続けて、いつもの送信の確認の画面（送り先・起動の仕方・本文）を出す。`y` で送り、`Esc` なら
  未送信のまま振り分け係の項目に残る（同じ項目を 2 度知らせない）。
- 振り分け係が動いている間は、メッセージだけを足し、次の実行で一緒に送る。
- CLI では `lazygtd dispatch-queue CONFIG` でメッセージを足し、返った `revision` で
  `agent-run DISPATCHER REV CONFIG --send` を実行する。知らせる項目が無ければ `items` は空。
- event は、振り分け係の項目に kind `message`、actor `system:dispatch` で残る。
- 振り分け係の項目が済み・archive なら知らせない（エラーを出す）。
