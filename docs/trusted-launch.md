# 信頼する起動

lazygtd のエージェントの起動は 2 つに分かれる。

| | 読むだけの起動（既定） | 信頼する起動 |
| --- | --- | --- |
| 選び方 | 何も書かない（`"mode": "readonly"`） | `"mode": "trusted"` を明示する |
| ユーザーの設定・hooks・MCP・スキル | 読まない | CLI の既定のとおり読む |
| ツール | 読むだけに絞るよう求める | CLI の権限の設定で決まる |
| 環境変数 | 絞って渡す | 既定は絞る。`"inherit_env": true` で引き継ぐ |
| 書く・push する・外に出す操作 | 求めない | CLI の権限の設定とユーザーの hooks で決まる |

[Codex の実装 worker](workers.md) を選んだ項目も trusted で動く。
この場合は作業場所ごとに明示し、権限要求は lazygtd の TUI で確認する。

## 責任の分け方

- lazygtd は OS の隔離をしない。どちらの起動でも、公式 CLI は起動した人の権限で動く。
- 信頼する起動では、承認が要る操作と外に出す操作の守りは、ユーザーの設定（Claude Code の hooks や権限の設定、Codex の sandbox や config）が持つ。守りを持つ設定でだけ使う。
- lazygtd は、起動の前に信頼する起動であることを毎回はっきり出す。TUI の送信の確認と `agent-preview` に、信頼する起動であること、読む設定、権限、決まりのファイル、環境変数の扱いを出す。
- `--demo` では、どちらの起動も使えない（エージェントの設定を読まない）。

## 設定

```json
{
  "provider": "claude",
  "executable": "/absolute/path/to/official/claude",
  "workspace": "/absolute/path/to/trusted/project",
  "mode": "trusted",
  "permission_mode": "acceptEdits",
  "rules_file": "/absolute/path/to/rules.md"
}
```

- `mode`: `readonly`（既定）か `trusted`。
- `permission_mode`（trusted だけ）: Claude Code では `--permission-mode` に渡す。`default`（既定）、`acceptEdits`、`plan`、`auto`、`dontAsk` から選ぶ。Codex では `--sandbox` に渡し、`read-only` か `workspace-write` から選ぶ。書かなければ Codex の設定のまま。権限の確認をまるごと飛ばすモード（`bypassPermissions`、`danger-full-access`）は選べない。
- `rules_file`（trusted、Claude Code だけ）: エージェントに守らせる決まりのファイル。`--append-system-prompt-file` で渡す。絶対パスの普通のファイルで、持ち主が自分であり、グループやほかの人が書けないこと（`chmod go-w`）を、読み込むときと起動の直前に確かめる。Codex の決まりは `AGENTS.md` か Codex の設定に書く。
- `inherit_env`（trusted だけ）: `true` なら、起動した端末の環境変数をすべて引き継ぐ。hooks が `PATH` やツールの設定を要るときに使う。保存型のセッションでは、API キーの変数だけは今までどおり渡さない。
- `background`・`max_parallel`（Codex の両モード、Claude Code の trusted）: [バックグラウンドで並べて動かす](background-runs.md)。
- `workspaces` の `worktree`（Codex の実装 worker と trusted の Claude Code）: [項目ごとに作業場所を選ぶ](workspaces.md)。
- `allow_file_reads` は読むだけの起動のための設定で、trusted では使えない。
- 信頼する起動は、[対話確認つきのレビュー](approvals.md)には使えない。

信頼する起動で外す引数は次のとおり。

- Claude Code: `--safe-mode`、`--setting-sources ""`、`--tools`、`--strict-mcp-config`、`--mcp-config`、`--disallowedTools`。`-p --verbose --output-format stream-json` と `--permission-mode` は残す。
- Codex: `--ignore-user-config`、`--disable`、`-c` での上書き、`-a never`、`--sandbox read-only`、プロジェクトの `.codex/config.toml` を断る確かめ。`exec --json --skip-git-repo-check --color never` は残す。

セッションの再開（[agent-sessions.md](agent-sessions.md)）は、どちらの起動でも同じ決まりで使える。

## ほかの CLI を使う

標準入力で依頼を受け取り、標準出力に返事を書いて終了する CLI は `command` で起動できる。
dotfiles、Claude Code、常駐の窓口は不要。信頼できる実行ファイルと作業場所を絶対パスで指定する。

```json
{
  "provider": "command",
  "mode": "trusted",
  "name": "local-agent",
  "executable": "/home/me/bin/my-agent",
  "args": ["--stdin"],
  "workspace": "/home/me/src/project"
}
```

- `args` は省略できる。指定した文字列をその順で渡す。シェルによる展開やプロンプトの引数への追加は行わない。
  引数は確認画面やプロセス一覧に出るので、認証情報を含めない。
- `agent-preview` の `prompt` が UTF-8 で標準入力に届く。入力の終わりは EOF。
  終了コード 0 で、標準出力に空白以外の本文があれば成功。標準エラーは保存しない。
  出力は UTF-8 で合計 1 MiB まで。制御文字を除き、改行とタブを残して先頭 12,000 文字を記録する。制限時間は 10 分。
- `LAZYGTD_ITEM`、`LAZYGTD_RUN`、`LAZYGTD_DB` は[実行中の報告](agent-cli.md)に使える。
  既定では API キーを環境変数から渡さない。`inherit_env: true` ではすべての環境変数を引き継ぐ。
- `command` は前面での単発実行に対応する。直近の会話は項目からプロンプトに入る。
  CLI 固有のモデルなどは `args` に指定する。セッションの保存・再開、ライブレビュー、バックグラウンド起動、worktree の自動作成は使えない。
  実行ファイルは利用者と同じ権限で動く。設定ファイルの入手元と中身も確かめる。

`lazygtd --agent-config agent.json` で開き、項目で Enter を押して依頼を書く。
送信前にコマンドと本文を確認し、`y` で実行する。`Esc` で未送信のまま残せる。
設定なしで保存した依頼も、同じ DB を設定付きで開き直し、`0` → `j` / `k` → `s` で確認できる。
別の窓口が同じ DB の未送信の指示を読む環境では、確認前の依頼もその窓口から見える。
直接実行用の DB を `--db PATH` で分けて使う。
