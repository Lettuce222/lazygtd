# 振り分け係の項目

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
