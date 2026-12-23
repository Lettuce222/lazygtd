# Security

Only the latest published version is supported. Reports should include the
release or commit, platform, and a concise description, without sharing real
task data, API credentials, or access tokens. Use this repository's private
vulnerability report form under **Security** when available. Do not publish
exploit details in open issues.

lazygtd is local by default, but does not encrypt its database. Use a private
filesystem directory and secure backups. Agent dispatch is opt-in and transmits
the confirmed text to the selected provider. Only run against a workspace and
CLI you trust. Demo mode is local and does not invoke a real provider.

The work TUI automatically reads `agent.json` beside `work.sqlite3` if present.
Keep this file private. On Unix it must be owned by you and only you may
write it. Use `--no-agent` to skip it. The optional `inbox_review` only
offers a preview. Enabling `dispatcher_auto` explicitly allows unattended
dispatch of Inbox announcements. Enabling `inbox_auto` starts an agent on each
Inbox item recorded as added by `user`, without a preview; items added with
`--by`, such as the watcher's, are left alone. Setting `confirm_send` to `false` sends what
you write in the TUI on Enter, without the preview. Background runs can outlive the TUI.

Agent launches come in two modes. The default read-only mode requests the
provider's read-only restrictions and skips your hooks, MCP servers and
skills. The trusted mode, selected by `"mode": "trusted"` or by choosing an
explicit Codex implementation workspace (`"worker": true` with
`"worktree": true`), starts the official CLI with your normal settings
or a user-selected executable for the `command` provider. Treat the entire
configuration as executable code. Review the path and arguments before use.
An independent watcher of the same database can see queued messages
before dispatch. Use a separate database for direct runs in that case.
Trusted launches are in scope for reports about lazygtd itself, for example
a launch that is not shown as trusted before it runs, a rules file that is
accepted although others can write to it, or arguments that differ from the
preview. What a trusted agent may write, push or post is decided by the
CLI's permission settings and your hooks; lazygtd does not isolate the
process, so weaknesses in those settings are outside lazygtd's scope.

[Implementation workers](docs/workers.md) use a separate checkout of a
trusted repository. Git metadata and hooks are shared. Inspect the target
and the scope of each request before approving. A turn-scoped network or
filesystem grant may cover multiple operations. The database can contain
prompts, permission requests, commands, diffs and results. Keep the
adjacent watch history private too. Supply Slack credentials only to the
watch process.

Download from GitHub Releases, then verify the archive against SHA256SUMS. For
signed GitHub build provenance, run:

    gh attestation verify ARCHIVE --repo Lettuce222/lazygtd

This checks provenance, not that the application is free of vulnerabilities.
Binaries do not have Windows Authenticode or macOS signing/notarization.
