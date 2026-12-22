# lazygtd

Rust の TUI（GTD の項目と、エージェントの窓口のフロントエンド）。ビルドとテストの決まりは [CONTRIBUTING.md](CONTRIBUTING.md)、使い方は [README.md](README.md) を見る。

## 変更の流れ

lazygtd はまだ形を探している途中なので、使い勝手の直しや体験の変更は、持ち主の承認を待たずに main に入れ、手元の lazygtd にすぐ反映する。ほかの worker が別のブランチで並行して直していることを前提にする。

1. ブランチ: worktree のブランチを、push の前に `feat/…`・`fix/…`・`docs/…` などに `git branch -m` で変える（既存の PR の head の名前に合わせる）。
2. テストを通す: 次の 5 つをすべて通す。TUI の見た目や操作を変えたら、`cargo run --locked -- --demo` で触って確かめる。

   ```sh
   cargo fmt --all -- --check
   cargo clippy --locked --all-targets -- -D warnings
   cargo test --locked
   python3 -m unittest discover -s .github/scripts -p test_release_plan.py
   python3 -m unittest discover -s scripts -p 'test_*.py'
   ```

3. コミットして push する: Conventional Commits の形で、署名つきでコミットし、`git push -u origin <ブランチ>` で push する。force push はしない。
4. PR を作る: draft にせず、`--repo` を必ず付ける（hook は `--repo Lettuce222/lazygtd` の付いた呼び出しだけを承認なしで通す）。本文の `#123` はリンク（`[#123](https://github.com/Lettuce222/lazygtd/pull/123)`）にする。

   ```sh
   gh pr create --repo Lettuce222/lazygtd --base main --head <ブランチ> --title '<コミットと同じ形の題>' --body-file <本文のファイル>
   ```

5. マージする: PR の CI を待たずに、手元の 5 つが通っていればマージする。マージのやり方は merge commit（これまでの履歴に合わせる）。`--admin` と `--auto` は付けない。

   ```sh
   gh pr merge <番号> --repo Lettuce222/lazygtd --merge --delete-branch
   ```

   main が先に進んで衝突したら、`git fetch origin && git merge origin/main` で取り込み、テストを通し直して push してからマージする（rebase して force push しない）。

   gh が PR を作れないとき（`Resource not accessible by integration`。gh のトークンに PR の権限が無い）は、PR を作らずに main へ直接入れる。`origin/main` から作ったブランチで `git merge --no-ff origin/<ブランチ>` し、テストを通し直してから、1 つのコマンドで push する。hook は lazygtd の checkout からの force でない main への push を承認なしで通す。

   ```sh
   git switch -c merge-<ブランチ> origin/main
   git merge --no-ff origin/<ブランチ>
   git push origin HEAD:main
   ```

   push が non-fast-forward で断られたら（ほかの worker が先に入れた）、`git fetch origin` して `git merge origin/main` で取り込み、テストを通してから push し直す。

6. 手元の lazygtd を入れ替える: マージしたら、自分の worktree から実行する。

   ```sh
   sh scripts/install-local.sh
   lazygtd --version
   ```

   - `origin/main` を fetch して、`~/.cache/lazygtd/install-local/` に書き出して build し、`~/.local/bin/lazygtd` を置き換える。自分のブランチではなく main を build するので、並行する worker が互いのブランチの build で上書きし合わない。どの worktree から実行しても同じものが入る。
   - `lazygtd --version` が `<版>+main.<マージのコミットの先頭 7 文字>` になっていれば反映済み。同じ main がもう入っていれば build せずに終わる。ほかの worker が同時に実行したら、終わるまで待つ。
   - 動いている lazygtd の TUI は古いままなので、開き直すと新しいものになる。
   - main の checkout（worktree でない元の clone）は、入れ替えには要らない。更新するのは窓口で、`git -C <main の checkout> pull --ff-only` だけを実行する。

## リリース

- GitHub Actions が main の前回リリース以降の Conventional Commits から次の版を決め、検証後に公開する。`feat` は minor、`fix` は patch。破壊的変更には `!` または `BREAKING CHANGE:` を付ける。文書やテストだけの変更では公開しない。通常の作業では Cargo の版を変更しない。詳細は [採番規則](CONTRIBUTING.md#versioning) を参照。
- 手元の lazygtd は install-local の build を使い、リリースを待たない。install-local の build は、起動時の新しいリリースの確認を飛ばす（リリースが手元の main より古いことがあるため）。リリースに戻すときは `lazygtd update` を実行する。
- main の CI が落ちたら（ほかの OS だけで落ちるテストなど）、直すのも同じ流れで行う。

## 気をつけること

- DB の形を変えるときは、移行（migration）とそのテストを足す。入れ替えた lazygtd は、持ち主の本物の DB をすぐ移行するので、古い版に戻すと開けなくなることがある。
- テストでは、合成したデータと一時的な DB だけを使う。本物の DB（macOS は `~/Library/Application Support/lazygtd/`）や個人のデータをリポジトリに入れない。
- 承認が要らないのは、このリポジトリの PR の作成・マージ・main への push・install-local だけ。PR へのコメントやレビュー、issue の操作、ほかのリポジトリは、今までどおり窓口の承認を通す。
