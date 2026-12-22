# 項目ごとに作業場所を選ぶ

作業ごとにリポジトリが違うときは、エージェントの設定に作業場所の候補を並べ、
項目ごとに 1 つを選ぶ。選ばなかった項目は、今までどおり `workspace` で動く。

```json
{
  "provider": "claude",
  "executable": "/absolute/path/to/official/claude",
  "workspace": "/absolute/path/to/default/project",
  "mode": "trusted",
  "workspaces": [
    {"name": "notes", "path": "/absolute/path/to/notes"},
    {"name": "app", "path": "/absolute/path/to/app", "worktree": true}
  ]
}
```

- `workspaces`（32 件まで）: `name` は ASCII の英数字と `.` `_` `-` で 64 文字まで、
  重ならないこと。`path` は `workspace` と同じ決まり（絶対パスのある
  フォルダ、ホームやルートでない）で、読み込むときと起動の直前に確かめる。
- Codex の [実装 worker](workers.md) では `background` を有効にし、Git ルートの候補に
  `"worktree": true` と `"worker": true` を指定する。その候補を選んだ項目は trusted で動く。
  全体が trusted の場合は Codex の `worktree` だけでも実装用になる。
- trusted の Claude Code での `worktree` は `--worktree lazygtd-<項目の ID>` を付けて
  起動し、CLI に git の worktree を作らせる。同じ項目は同じ名前を使う。
- 項目で選ぶ: `lazygtd meta ID REV workspace NAME`、作るときなら
  `add ... --meta workspace=NAME`。TUI では `t` で `workspace=NAME`。
  選んだ名前は項目の情報（details の planning）に残り、詳細に出る。空で解除する。
- 起動のとき、項目の名前が設定の候補に無ければ、起動の前に断る。パスを推測しない。
- 確認の画面と `agent-preview` は、選んだ作業場所の名前・パスと worktree の名前を出す。
- [保存型のセッション](agent-sessions.md)は、選んだ作業場所のパスに結ばれる。
  別の作業場所に選び直した項目で、前のセッションを再開することはできない。
