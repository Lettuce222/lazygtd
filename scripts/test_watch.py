"""lazygtd の watch.py のテスト。

実行: python3 -m unittest scripts/test_watch.py

判定の関数、検索のページ送り、設定の読み込み、seen の記録を確かめる。gh は呼ばない（差し替える）。
"""

import datetime as dt
import importlib.util
import io
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).with_name("watch.py")

spec = importlib.util.spec_from_file_location("watch", SCRIPT)
watch = importlib.util.module_from_spec(spec)
spec.loader.exec_module(watch)

ME = "me"
NOW = dt.datetime(2026, 11, 5, 10, 0, tzinfo=dt.timezone(dt.timedelta(hours=9)))


def pr(url="https://github.com/o/r/pull/1", head="h1", **extra):
    base = {
        "number": 1,
        "title": "T",
        "url": url,
        "isDraft": False,
        "headRefOid": head,
        "headRefName": "topic",
        "repository": {"nameWithOwner": "o/r"},
        "reviewRequests": {"nodes": []},
        "latestReviews": {"nodes": []},
        "comments": {"nodes": []},
        "reviewThreads": {"nodes": []},
        "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "SUCCESS"}}}]},
    }
    base.update(extra)
    return base


def request(login, typename="User", code_owner=False):
    return {"asCodeOwner": code_owner, "requestedReviewer": {"__typename": typename, "login": login}}


def comment(cid, login, at="2026-11-05T00:00:00Z", typename="User"):
    return {"id": cid, "url": f"https://github.com/o/r/pull/1#{cid}", "createdAt": at,
            "author": {"__typename": typename, "login": login}}


class ReviewRequestTest(unittest.TestCase):
    def test_named_request_only(self):
        prs = [
            pr(url="u1", reviewRequests={"nodes": [request(ME)]}),
            pr(url="u2", reviewRequests={"nodes": [request(ME, code_owner=True)]}),
            pr(url="u3", reviewRequests={"nodes": [{"asCodeOwner": False, "requestedReviewer": {"__typename": "Team"}}]}),
            pr(url="u4", reviewRequests={"nodes": [request("other")]}),
            pr(url="u5", isDraft=True, reviewRequests={"nodes": [request(ME)]}),
        ]
        events = watch.review_request_events(prs, ME)
        self.assertEqual([e["url"] for e in events], ["u1"])
        self.assertEqual(events[0]["key"], "review_request:u1@h1")

    def test_new_head_is_a_new_event(self):
        a = watch.review_request_events([pr(reviewRequests={"nodes": [request(ME)]})], ME)
        b = watch.review_request_events([pr(head="h2", reviewRequests={"nodes": [request(ME)]})], ME)
        self.assertNotEqual(a[0]["key"], b[0]["key"])


class OwnPrTest(unittest.TestCase):
    def test_ci_failed(self):
        p = pr(commits={"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]})
        kinds = [e["kind"] for e in watch.own_pr_events([p], ME, [])]
        self.assertEqual(kinds, ["ci_failed"])

    def test_no_rollup(self):
        p = pr(commits={"nodes": [{"commit": {"statusCheckRollup": None}}]})
        self.assertEqual(watch.own_pr_events([p], ME, []), [])

    def test_changes_requested(self):
        p = pr(latestReviews={"nodes": [
            {"author": {"login": "rev"}, "state": "CHANGES_REQUESTED", "submittedAt": "t1", "url": "x"},
            {"author": {"login": "ok"}, "state": "APPROVED", "submittedAt": "t1", "url": "y"},
        ]})
        events = watch.own_pr_events([p], ME, [])
        self.assertEqual([(e["kind"], e["note"]) for e in events], [("changes_requested", "rev")])

    def test_comments_grouped_and_filtered(self):
        p = pr(
            comments={"nodes": [comment("c1", "alice", "2026-11-05T01:00:00Z"), comment("c2", ME)]},
            reviewThreads={"nodes": [{"comments": {"nodes": [comment("c3", "bob", "2026-11-05T02:00:00Z"), comment("c4", "ci-bot")]}}]},
        )
        events = watch.own_pr_events([p], ME, ["ci-bot"])
        self.assertEqual(len(events), 1)
        e = events[0]
        self.assertEqual(e["kind"], "comment")
        self.assertEqual(e["keys"], ["comment:c1", "comment:c3"])
        self.assertEqual(e["note"], "alice, bob")
        self.assertTrue(e["url"].endswith("#c3"))


    def test_comment_of_a_deleted_account(self):
        p = pr(comments={"nodes": [dict(comment("c1", "x"), author=None)]})
        [e] = watch.own_pr_events([p], ME, [])
        self.assertEqual((e["keys"], e["note"]), (["comment:c1"], ""))


class QuietBranchTest(unittest.TestCase):
    def bulk_pr(self):
        return pr(
            headRefName="chore/bulk-1",
            commits={"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]},
            latestReviews={"nodes": [
                {"author": {"__typename": "User", "login": "rev"}, "state": "CHANGES_REQUESTED", "submittedAt": "t1"},
                {"author": {"__typename": "Bot", "login": "ai"}, "state": "CHANGES_REQUESTED", "submittedAt": "t1"},
            ]},
            comments={"nodes": [comment("c1", "ai", typename="Bot"), comment("c2", "alice"), comment("c3", "ci-user")]},
        )

    def split(self, quiet_branches):
        events = watch.own_pr_events([self.bulk_pr()], ME, [], quiet_branches, ["ci-user"])
        return ([(e["kind"], e.get("note")) for e in events if not e.get("quiet")],
                [(e["kind"], e.get("note")) for e in events if e.get("quiet")])

    def test_only_people_are_shown(self):
        for pattern in ("chore/bulk-1", "chore/bulk-*"):
            shown, quiet = self.split([pattern])
            self.assertEqual(shown, [("changes_requested", "rev"), ("comment", "alice")])
            self.assertEqual(quiet, [("ci_failed", None), ("changes_requested", "ai"), ("comment", "ai, ci-user")])

    def test_other_branches_are_not_quiet(self):
        for patterns in ([], ["chore/bulk"]):
            shown, quiet = self.split(patterns)
            self.assertEqual(shown, [("ci_failed", None), ("changes_requested", "rev"), ("changes_requested", "ai"),
                                     ("comment", "ai, alice, ci-user")])
            self.assertEqual(quiet, [])


def fake_search(prs, total=None, limit=1000):
    """gh の代わり。GitHub の検索と同じく、limit 件より後ろは返さない。"""
    calls = []

    def gh(args, what=""):
        if args[:2] == ["api", "user"]:
            return ME + "\n"
        if args[:2] == ["api", "-i"]:
            return "HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n{}"
        fields = dict(a.split("=", 1) for a in args if "=" in a)
        calls.append(fields)
        if "user-review-requested" in fields["q"]:
            nodes, count, start, end = [], 0, 0, 0
        else:
            start = int(fields.get("after", 0))
            end = min(start + int(fields["n"]), len(prs), limit)
            nodes, count = prs[start:end], len(prs) if total is None else total
        return json.dumps({"data": {"search": {
            "issueCount": count, "nodes": nodes,
            "pageInfo": {"hasNextPage": end < min(len(prs), limit) and bool(nodes), "endCursor": str(end)}}}})

    return gh, calls


class SearchTest(unittest.TestCase):
    def search(self, gh, page=20):
        with mock.patch.object(watch, "gh", gh):
            return watch.search(watch.OWN_QUERY, watch.OWN_SEARCH, page)

    def events(self, gh):
        err = io.StringIO()
        with mock.patch.object(watch, "gh", gh), redirect_stderr(err):
            return watch.github_events(dict(watch.DEFAULTS), NOW), err.getvalue()

    def test_reads_every_page(self):
        gh, calls = fake_search([pr(url=f"u{i}") for i in range(84)])
        prs, read, total = self.search(gh)
        self.assertEqual([p["url"] for p in prs], [f"u{i}" for i in range(84)])
        self.assertEqual((read, total), (84, 84))
        self.assertEqual([c.get("after") for c in calls], [None, "20", "40", "60", "80"])

    def test_pr_on_two_pages_is_kept_once(self):
        gh, _ = fake_search([pr(url="u1"), pr(url="u2"), pr(url="u2"), pr(url="u3")])
        prs, read, total = self.search(gh, page=2)
        self.assertEqual([p["url"] for p in prs], ["u1", "u2", "u3"])
        self.assertEqual((read, total), (4, 4))

    def test_complete_read_has_no_incomplete_event(self):
        gh, _ = fake_search([pr(url=f"u{i}") for i in range(84)])
        self.assertEqual(self.events(gh), ([], ""))

    def test_over_the_limit_is_reported(self):
        gh, _ = fake_search([pr(url=f"u{i}") for i in range(1005)])
        [event], err = self.events(gh)
        self.assertEqual(event["kind"], "incomplete")
        self.assertIn("2026-11-05", event["key"])
        self.assertIn("1005 件のうち 1000 件", event["title"])
        self.assertIn("1005 件のうち 1000 件", err)

    def test_unreadable_pr_is_reported(self):
        gh, _ = fake_search([pr(url="u1"), None])
        [event], _ = self.events(gh)
        self.assertIn("2 件のうち 1 件", event["title"])


class ConfigTest(unittest.TestCase):
    def load(self, text):
        err = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp, redirect_stderr(err):
            if text is not None:
                (Path(tmp) / "watch.json").write_text(text)
            return watch.load_config(Path(tmp)), err.getvalue()

    def test_missing_file_is_the_default(self):
        self.assertEqual(self.load(None), (watch.DEFAULTS, ""))

    def test_reads_quiet_branches(self):
        cfg, err = self.load('{"quiet_branches": ["chore/bulk-*"]}')
        self.assertEqual((cfg["quiet_branches"], cfg["work_start"], err), (["chore/bulk-*"], 9, ""))

    def test_broken_file_falls_back(self):
        for text in ("{", "[]"):
            cfg, err = self.load(text)
            self.assertEqual(cfg, watch.DEFAULTS)
            self.assertIn("watch.json", err)

    def test_wrong_type_falls_back_for_that_key(self):
        cfg, err = self.load('{"quiet_branches": "chore/*", "work_end": 20}')
        self.assertEqual((cfg["quiet_branches"], cfg["work_end"]), ([], 20))
        self.assertIn("quiet_branches", err)


class UnseenTest(unittest.TestCase):
    def test_filters_seen_keys(self):
        events = [
            {"key": "a"},
            {"key": "c1", "keys": ["c1", "c2"]},
            {"key": "c3", "keys": ["c3"]},
        ]
        out = watch.unseen(events, {"a", "c1", "c3"})
        self.assertEqual(out, [{"key": "c2", "keys": ["c2"]}])


class HoursTest(unittest.TestCase):
    def test_work_hours(self):
        cfg = dict(watch.DEFAULTS)
        self.assertTrue(watch.in_work_hours(NOW, cfg))  # 木曜 10 時
        self.assertFalse(watch.in_work_hours(NOW.replace(hour=19), cfg))
        self.assertFalse(watch.in_work_hours(NOW.replace(day=7), cfg))  # 土曜


class CommandTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.env = mock.patch.dict(os.environ, {"LAZYGTD_WATCH_STATE": self.tmp.name})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def run_main(self, argv, events=None, stdin=None):
        buf = io.StringIO()
        with mock.patch.object(watch, "github_events", return_value=events or []), redirect_stdout(buf):
            rc = watch.main(argv, now=NOW, stdin=stdin)
        return rc, [json.loads(line) for line in buf.getvalue().splitlines()]

    def test_first_run_hides_comments_then_only_new(self):
        events = [
            {"source": "github", "kind": "review_request", "key": "r1", "url": "u", "title": "t"},
            {"source": "github", "kind": "comment", "key": "c1", "keys": ["c1"], "url": "u", "title": "t"},
        ]
        rc, out = self.run_main(["prs"], events)
        self.assertEqual(rc, 0)
        self.assertEqual([e["key"] for e in out], ["r1"])
        self.assertEqual(set((self.dir / "seen.txt").read_text().split()), {"r1", "c1"})

        events.append({"source": "github", "kind": "comment", "key": "c2", "keys": ["c1", "c2"], "url": "u", "title": "t"})
        rc, out = self.run_main(["prs"], events)
        self.assertEqual([e["keys"] for e in out], [["c2"]])
        logged = [json.loads(l) for l in (self.dir / "events.jsonl").read_text().splitlines()]
        self.assertEqual([e["key"] for e in logged], ["r1", "c2"])
        self.assertEqual(logged[0]["at"], NOW.isoformat(timespec="seconds"))

    def test_quiet_events_are_recorded_but_not_shown(self):
        (self.dir / "seen.txt").write_text("old\n")
        event = {"source": "github", "kind": "ci_failed", "key": "x", "url": "u", "title": "t"}
        _, out = self.run_main(["prs"], [dict(event, quiet=True)])
        self.assertEqual(out, [])
        self.assertEqual((self.dir / "seen.txt").read_text().split(), ["old", "x"])
        self.assertFalse((self.dir / "events.jsonl").exists())
        # 設定を外しても、あとからまとめて出ない。
        _, out = self.run_main(["prs"], [event])
        self.assertEqual(out, [])

    def test_failed_page_records_nothing(self):
        (self.dir / "seen.txt").write_text("old\n")
        ok, _ = fake_search([pr(url=f"u{i}", commits={"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]})
                             for i in range(30)])

        def gh(args, what=""):
            if "after=20" in args:
                raise watch.GhError("timeout")
            return ok(args)

        out = io.StringIO()
        with mock.patch.object(watch, "gh", gh), redirect_stdout(out), redirect_stderr(io.StringIO()):
            self.assertEqual(watch.main(["prs"], now=NOW), 2)
        self.assertEqual(out.getvalue(), "")
        self.assertEqual((self.dir / "seen.txt").read_text(), "old\n")

    def test_dry_run_records_nothing(self):
        self.run_main(["prs", "--dry-run"], [{"kind": "ci_failed", "key": "x", "url": "u", "title": "t"}])
        self.assertFalse((self.dir / "seen.txt").exists())

    def test_seen_for_slack(self):
        lines = '{"key": "slack:C1/1.0", "url": "p1", "title": "要点"}\n{"key": "slack:C1/2.0", "url": "p2", "title": "要点"}\n'
        rc, out = self.run_main(["seen", "slack"], stdin=io.StringIO(lines))
        self.assertEqual(rc, 0)
        self.assertEqual([e["source"] for e in out], ["slack", "slack"])
        rc, out = self.run_main(["seen", "slack"], stdin=io.StringIO(lines))
        self.assertEqual(out, [])

    def test_seen_rejects_line_without_key(self):
        rc, _ = self.run_main(["seen", "slack"], stdin=io.StringIO('{"url": "p"}\n'))
        self.assertEqual(rc, 2)

    def test_hours_exit_code(self):
        rc, _ = self.run_main(["hours"])
        self.assertEqual(rc, 0)


class HeartbeatTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        patcher = mock.patch.dict(os.environ, {"LAZYGTD_WATCH_STATE": tmp.name})
        patcher.start()
        self.addCleanup(patcher.stop)

    def stale_output(self, now):
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(watch.main(["stale"], now=now), 0)
        return out.getvalue()

    def test_hours_writes_heartbeat_even_outside_work_hours(self):
        night = NOW.replace(hour=23)
        self.assertEqual(watch.main(["hours"], now=night), 1)
        self.assertEqual(watch.read_heartbeat(watch.state_dir()), night)

    def test_recent_heartbeat_is_not_stale(self):
        watch.main(["hours"], now=NOW)
        self.assertEqual(self.stale_output(NOW + dt.timedelta(minutes=59)), "")

    def test_old_heartbeat_is_stale_in_work_hours(self):
        watch.main(["hours"], now=NOW)
        self.assertIn("見張り", self.stale_output(NOW + dt.timedelta(minutes=61)))

    def test_missing_heartbeat_is_stale_in_work_hours(self):
        self.assertIn("記録なし", self.stale_output(NOW))

    def test_not_stale_outside_work_hours(self):
        self.assertEqual(self.stale_output(NOW.replace(hour=23)), "")


def waiting_item(iid, watch_value, box="waiting", who="レビュアー", then="続きを頼む"):
    return {"id": iid, "revision": 4, "title": f"t{iid}", "box_id": box, "done": False, "archived": False,
            "planning": {"watch": watch_value, "who": who, "then": then}}


PR1 = "https://github.com/o/r/pull/1"
PR2 = "https://github.com/o/r/pull/2"


class WaitingTest(unittest.TestCase):
    def test_watched_urls_only_when_all_are_prs(self):
        self.assertEqual(watch.watched_urls(waiting_item(1, f"{PR1} {PR2}")), [PR1, PR2])
        self.assertEqual(watch.watched_urls(waiting_item(1, f"{PR1} https://example.invalid/x")), [])
        self.assertEqual(watch.watched_urls(waiting_item(1, None)), [])

    def test_resolved_when_every_pr_is_closed(self):
        items = [waiting_item(1, f"{PR1} {PR2}")]
        states = {PR1: {"state": "MERGED"}, PR2: {"state": "CLOSED"}}
        [(item, line)] = watch.waiting_report(items, states)
        self.assertEqual(line["kind"], "resolved")
        self.assertEqual(line["then"], "続きを頼む")

    def test_open_carries_the_reviews(self):
        items = [waiting_item(1, f"{PR1} {PR2}")]
        states = {PR1: {"state": "MERGED"}, PR2: {"state": "OPEN", "reviews": [{"author": "x", "state": "APPROVED"}]}}
        [(_, line)] = watch.waiting_report(items, states)
        self.assertEqual(line["kind"], "open")
        self.assertEqual(line["prs"][PR2]["reviews"][0]["state"], "APPROVED")

    def test_unreadable_pr_is_left_alone(self):
        self.assertEqual(watch.waiting_report([waiting_item(1, PR1)], {}), [])

    def test_other_boxes_are_ignored(self):
        self.assertEqual(watch.waiting_report([waiting_item(1, PR1, box="next")], {PR1: {"state": "MERGED"}}), [])

    def test_cmd_waiting_resolves_closed_items(self):
        calls = []

        def fake_lazygtd(args):
            calls.append(args)
            if args[0] == "list":
                return json.dumps([waiting_item(1, PR1), waiting_item(2, PR2)])
            return "{}"

        states = {PR1: {"state": "MERGED"}, PR2: {"state": "OPEN", "reviews": []}}
        out = io.StringIO()
        with mock.patch.object(watch, "lazygtd", fake_lazygtd), \
                mock.patch.object(watch, "pr_states", lambda urls: states), redirect_stdout(out):
            code = watch.main(["waiting"])
        self.assertEqual(code, 0)
        self.assertIn(["watch-resolve", "1", "4", PR1, "--by", "lazygtd-watch"], calls)
        self.assertFalse(any(c[0] == "watch-resolve" and c[1] == "2" for c in calls))
        lines = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual([line["kind"] for line in lines], ["resolved", "open"])

    def test_cmd_waiting_dry_run_writes_nothing(self):
        calls = []

        def fake_lazygtd(args):
            calls.append(args)
            return json.dumps([waiting_item(1, PR1)])

        with mock.patch.object(watch, "lazygtd", fake_lazygtd), \
                mock.patch.object(watch, "pr_states", lambda urls: {PR1: {"state": "MERGED"}}), \
                redirect_stdout(io.StringIO()):
            self.assertEqual(watch.main(["waiting", "--dry-run"]), 0)
        self.assertEqual([c[0] for c in calls], ["list"])


SAML_MESSAGE = (
    "Resource protected by organization SAML enforcement. Your token's access was revoked. "
    "Please re-authenticate."
)


def gh_search_ok(nodes=(), count=0):
    return json.dumps({"data": {"search": {"issueCount": count, "nodes": list(nodes),
                                           "pageInfo": {"hasNextPage": False, "endCursor": None}}}})


class FakeGhTest(unittest.TestCase):
    """偽の gh（実行ファイル）を LAZYGTD_WATCH_GH に置き、gh の失敗を出力ごと再現する。

    偽の gh は、引数に合う場面（user・sso・search・states）の stdout・stderr・終了コードを返す。
    """

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.scenes = {
            "user": (ME + "\n", "", 0),
            "sso": ("HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n{}", "", 0),
            "search": (gh_search_ok(), "", 0),
            "states": ('{"data": {}}', "", 0),
        }
        fake = self.dir / "gh"
        fake.write_text(
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            f"scenes = json.load(open({str(self.dir / 'scenes.json')!r}))\n"
            "args = sys.argv[1:]\n"
            "if args[:2] == ['api', 'user']: scene = 'user'\n"
            "elif args[:2] == ['api', '-i']: scene = 'sso'\n"
            "elif any(a.startswith('q=') for a in args): scene = 'search'\n"
            "else: scene = 'states'\n"
            "out, err, rc = scenes[scene]\n"
            "sys.stdout.write(out); sys.stderr.write(err); sys.exit(rc)\n"
        )
        fake.chmod(0o755)
        self.env = mock.patch.dict(os.environ, {"LAZYGTD_WATCH_GH": str(fake), "LAZYGTD_WATCH_STATE": str(self.dir / "state")})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def run_watch(self, argv, **scenes):
        self.scenes.update(scenes)
        (self.dir / "scenes.json").write_text(json.dumps(self.scenes))
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            rc = watch.main(argv, now=NOW)
        return rc, out.getvalue(), err.getvalue()

    def blocks(self, err):
        return [line for line in err.splitlines() if line.startswith("ブロック:")]

    def test_saml_failure_of_gh_is_an_auth_block(self):
        rc, out, err = self.run_watch(["prs"], search=("", f"gh: {SAML_MESSAGE}\n", 1))
        self.assertEqual((rc, out), (2, ""))
        self.assertIn("prs: GitHub の検索（レビュー依頼）を読めません（認証切れ、1 回続けて）", err)
        self.assertIn("SAML enforcement", err)
        [block] = self.blocks(err)
        self.assertIn("gh auth login -h github.com -w", block)
        self.assertIn("SSO", block)
        self.assertFalse((self.dir / "state" / "seen.txt").exists())

    def test_graphql_errors_with_exit_0_are_not_silent(self):
        # gh が 0 で終わっても、errors が付いていれば読めなかったとみなす。
        body = json.dumps({"data": {"search": None}, "errors": [{"type": "FORBIDDEN", "message": SAML_MESSAGE}]})
        rc, out, err = self.run_watch(["prs"], search=(body, "", 0))
        self.assertEqual((rc, out), (2, ""))
        self.assertEqual(len(self.blocks(err)), 1)

    def test_sso_partial_results_are_an_auth_block(self):
        # SSO が切れた組織の PR は、検索から何も言わずに除かれる。ヘッダーでだけ分かる。
        head = "HTTP/2.0 200 OK\r\nX-Github-Sso: partial-results; organizations=123\r\n\r\n{}"
        rc, out, err = self.run_watch(["prs"], sso=(head, "", 0))
        self.assertEqual((rc, out), (2, ""))
        self.assertIn("組織の ID: 123", err)
        self.assertIn("gh auth login -h github.com -w", self.blocks(err)[0])

    def test_same_auth_failure_is_told_once_until_it_recovers(self):
        failing = {"search": ("", f"gh: {SAML_MESSAGE}\n", 1)}
        self.assertEqual(len(self.blocks(self.run_watch(["prs"], **failing)[2])), 1)
        _, _, err = self.run_watch(["prs"], **failing)
        self.assertIn("2 回続けて", err)
        self.assertEqual(self.blocks(err), [])
        rc, _, err = self.run_watch(["prs"], search=(gh_search_ok(), "", 0))
        self.assertEqual((rc, err), (0, ""))
        self.assertEqual(len(self.blocks(self.run_watch(["prs"], **failing)[2])), 1)

    def test_other_failures_are_told_on_the_third_time(self):
        failing = {"search": ("", "gh: connection reset\n", 1)}
        counts = [len(self.blocks(self.run_watch(["prs"], **failing)[2])) for _ in range(4)]
        self.assertEqual(counts, [0, 0, 1, 0])
        _, _, err = self.run_watch(["prs"], **failing)
        self.assertIn("（失敗、5 回続けて）: gh: connection reset", err)

    def test_a_new_cause_starts_a_new_count(self):
        self.run_watch(["prs"], search=("", "gh: connection reset\n", 1))
        self.run_watch(["prs"], search=("", "gh: connection reset\n", 1))
        _, _, err = self.run_watch(["prs"], search=("", f"gh: {SAML_MESSAGE}\n", 1))
        self.assertIn("認証切れ、1 回続けて", err)
        self.assertEqual(len(self.blocks(err)), 1)

    def test_http_401_is_auth(self):
        _, _, err = self.run_watch(["prs"], user=("", "HTTP 401: Bad credentials (https://api.github.com/user)\n", 1))
        self.assertIn("GitHub の自分の login を読めません（認証切れ", err)

    def waiting(self, **scenes):
        items = [waiting_item(1, PR1)]
        with mock.patch.object(watch, "lazygtd", lambda args: json.dumps(items)):
            return self.run_watch(["waiting"], **scenes)

    def test_waiting_reports_saml_instead_of_dropping_the_line(self):
        body = json.dumps({"data": {"p0": None},
                           "errors": [{"type": "FORBIDDEN", "path": ["p0"], "message": SAML_MESSAGE}]})
        rc, out, err = self.waiting(states=(body, f"gh: {SAML_MESSAGE}\n", 1))
        self.assertEqual((rc, out), (2, ""))
        self.assertIn("waiting: 連絡待ちの PR の状態を読めません（認証切れ", err)
        self.assertIn("gh auth login -h github.com -w", self.blocks(err)[0])

    def test_waiting_still_skips_a_deleted_pr(self):
        body = json.dumps({"data": {"p0": {"pullRequest": None}},
                           "errors": [{"type": "NOT_FOUND", "path": ["p0", "pullRequest"], "message": "gone"}]})
        rc, out, err = self.waiting(states=(body, "gh: gone\n", 1))
        self.assertEqual((rc, out, err), (0, "", ""))

    def test_lazygtd_failure_names_the_command(self):
        def broken(args):
            raise watch.LazygtdError("database is locked", "lazygtd（list）")

        with mock.patch.object(watch, "lazygtd", broken):
            rc, _, err = self.run_watch(["waiting"])
        self.assertEqual(rc, 2)
        self.assertIn("waiting: lazygtd（list）を読めません（失敗、1 回続けて）: database is locked", err)

    def test_slack_failure_is_counted_and_cleared_by_seen(self):
        argv = ["failed", "slack", "invalid_auth", "--what", "Slack のメンション"]
        rc, out, _ = self.run_watch(argv)
        self.assertEqual(rc, 0)
        self.assertIn("slack: Slack のメンションを読めません（認証切れ、1 回続けて）: invalid_auth", out)
        self.assertIn("LAZYGTD_SLACK_TOKEN", self.blocks(out)[0])
        self.assertEqual(self.blocks(self.run_watch(argv)[1]), [])
        with redirect_stdout(io.StringIO()):
            watch.main(["seen", "slack"], now=NOW, stdin=io.StringIO(""))
        self.assertEqual(len(self.blocks(self.run_watch(argv)[1])), 1)


M1 = "https://x.slack.com/archives/C01/p1796960719046629"
M2 = "https://x.slack.com/archives/C01/p1796960458107599?thread_ts=1796959275.819869&cid=C01"
K1 = "slack:C01/1796960719.046629"
K2 = "slack:C01/1796960458.107599"


def item(iid=1, box="next", body="", source=None, links=(), **extra):
    base = {"id": iid, "revision": 1, "title": f"項目 {iid}", "box_id": box, "done": False, "archived": False,
            "body": body, "planning": {"source": source, "links": list(links)}}
    base.update(extra)
    return base


class SlackMessageTest(unittest.TestCase):
    def test_top_level_permalink(self):
        m = watch.slack_message(M1)
        self.assertEqual((m["key"], m["channel"], m["ts"], m["thread_ts"]), (K1, "C01", "1796960719.046629", None))

    def test_reply_in_a_thread_carries_the_parent(self):
        m = watch.slack_message(M2)
        self.assertEqual((m["key"], m["thread_ts"]), (K2, "1796959275.819869"))

    def test_other_urls_are_not_messages(self):
        self.assertIsNone(watch.slack_message("https://x.slack.com/archives/C01"))
        self.assertIsNone(watch.slack_message("https://github.com/o/r/pull/1"))

    def test_urls_from_source_links_and_markdown_body(self):
        it = item(body=f"- [1 件目]({M1})\n- [2 件目]({M2})\n", source=M1)
        self.assertEqual(watch.item_urls(it), [M1, M2])


class MentionItemsTest(unittest.TestCase):
    notified = {K1, K2}

    def ids(self, items, notified=None):
        return [line["id"] for line in watch.mention_items(items, self.notified if notified is None else notified)]

    def test_item_of_notified_mentions(self):
        lines = watch.mention_items([item(body=f"[a]({M1}) [b]({M2})")], self.notified)
        self.assertEqual([m["key"] for m in lines[0]["mentions"]], [K1, K2])

    def test_mention_that_was_not_notified_is_left_alone(self):
        self.assertEqual(self.ids([item(source=M1)], notified={K2}), [])

    def test_item_with_other_urls_is_left_alone(self):
        self.assertEqual(self.ids([item(source=M1, body="https://github.com/o/r/pull/1")]), [])

    def test_file_links_do_not_count(self):
        self.assertEqual(self.ids([item(source=M1, body="下書き: file:///tmp/draft.md")]), [1])

    def test_closed_items_and_other_boxes_are_ignored(self):
        items = [item(1, source=M1, done=True), item(2, source=M1, archived=True),
                 item(3, box="projects", source=M1), item(4, box="someday", source=M1),
                 item(5, box="waiting", source=M1), item(6, box="inbox", source=M1)]
        self.assertEqual(self.ids(items), [5, 6])

    def test_item_without_urls_is_ignored(self):
        self.assertEqual(self.ids([item(body="返事する")]), [])

    def test_closed_only_when_every_mention_was_replied(self):
        lines = watch.mention_items([item(1, source=M1), item(2, body=f"{M1} {M2}")], self.notified)
        self.assertEqual([line["id"] for line in watch.replied_items(lines, {K1})], [1])
        self.assertEqual([line["id"] for line in watch.replied_items(lines, {K1, K2})], [1, 2])


class RepliedCommandTest(unittest.TestCase):
    """返信済みのメンションの扱い。lazygtd は差し替えるか、ダミーの DB で動かす。"""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.env = mock.patch.dict(os.environ, {"LAZYGTD_WATCH_STATE": self.tmp.name})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def run_main(self, argv, stdin=""):
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = watch.main(argv, now=NOW, stdin=io.StringIO(stdin))
        return rc, [json.loads(line) for line in buf.getvalue().splitlines()]

    def notify(self, *urls):
        lines = "".join(json.dumps({"key": watch.slack_message(u)["key"], "url": u, "title": "t",
                                    "kind": "mention"}) + "\n" for u in urls)
        return self.run_main(["seen", "slack"], lines)

    def test_replied_mention_is_recorded_but_not_shown(self):
        lines = (json.dumps({"key": K1, "url": M1, "title": "t", "kind": "mention", "replied": True}) + "\n"
                 + json.dumps({"key": K2, "url": M2, "title": "t", "kind": "mention"}) + "\n")
        rc, out = self.run_main(["seen", "slack"], lines)
        self.assertEqual((rc, [e["key"] for e in out]), (0, [K2]))
        self.assertIn(K1, (self.dir / "seen.txt").read_text())
        self.assertNotIn(K1, (self.dir / "events.jsonl").read_text())
        # 返信が消えても（replied が付かなくなっても）、また知らせはしない。
        rc, out = self.run_main(["seen", "slack"], json.dumps({"key": K1, "url": M1, "title": "t"}) + "\n")
        self.assertEqual(out, [])

    def test_replied_closes_with_the_revision_and_by(self):
        self.notify(M1)
        calls = []

        def fake_lazygtd(args):
            calls.append(args)
            return json.dumps([item(7, source=M1)]) if args[0] == "list" else "{}"

        with mock.patch.object(watch, "lazygtd", fake_lazygtd):
            rc, out = self.run_main(["replied"], json.dumps({"key": K1}) + "\n")
        self.assertEqual(rc, 0)
        self.assertEqual(out, [{"kind": "replied", "id": 7, "title": "項目 7", "urls": [M1]}])
        self.assertEqual(calls[-1], ["done", "7", "1", "--by", "lazygtd-watch"])

    def test_conflict_is_left_for_the_next_round(self):
        self.notify(M1)

        def fake_lazygtd(args):
            if args[0] == "list":
                return json.dumps([item(7, source=M1)])
            raise watch.Conflict("item 7 changed")

        with mock.patch.object(watch, "lazygtd", fake_lazygtd):
            rc, out = self.run_main(["replied"], json.dumps({"key": K1}) + "\n")
        self.assertEqual((rc, out), (0, []))

    def test_empty_input_does_not_read_lazygtd(self):
        with mock.patch.object(watch, "lazygtd", side_effect=AssertionError("読まない")):
            self.assertEqual(self.run_main(["replied"])[0], 0)

    def test_unreadable_lazygtd_is_exit_2(self):
        def broken(args):
            raise watch.LazygtdError("database is locked", "lazygtd（list）")

        err = io.StringIO()
        with mock.patch.object(watch, "lazygtd", broken), redirect_stderr(err):
            self.assertEqual(self.run_main(["mentions"])[0], 2)
        self.assertIn("mentions: lazygtd（list）を読めません", err.getvalue())

    @unittest.skipUnless(shutil.which("lazygtd"), "lazygtd が無い")
    def test_with_a_dummy_lazygtd_db(self):
        db = self.dir / "dummy.db"

        def gtd(*args):
            res = subprocess.run(["lazygtd", "--db", str(db), *args], capture_output=True, text=True, check=True)
            return json.loads(res.stdout) if res.stdout.strip() else None

        both = gtd("add", "メンション 2 件に返事する", f"- [1 件目]({M1})\n- [2 件目]({M2})\n", "--box", "next")
        one = gtd("add", "メンションに返事する", "", "--box", "next", "--meta", f"source={M2}")
        other = gtd("add", "依頼の作業をする", f"{M1}\nhttps://github.com/o/r/pull/1", "--box", "next")
        self.notify(M1, M2)
        with mock.patch.dict(os.environ, {"LAZYGTD_DB": str(db)}):
            rc, out = self.run_main(["mentions"])
            self.assertEqual(sorted(line["id"] for line in out), sorted([both["id"], one["id"]]))
            rc, out = self.run_main(["replied", "--dry-run"], json.dumps({"key": K1}) + "\n")
            self.assertEqual(out, [])
            rc, out = self.run_main(["replied"], json.dumps({"key": K2}) + "\n")
            self.assertEqual([line["id"] for line in out], [one["id"]])
            rc, out = self.run_main(["replied"], json.dumps({"key": K1}) + "\n" + json.dumps({"key": K2}) + "\n")
            self.assertEqual([line["id"] for line in out], [both["id"]])
        self.assertTrue(gtd("show", str(both["id"]))["done"])
        self.assertTrue(gtd("show", str(one["id"]))["done"])
        self.assertFalse(gtd("show", str(other["id"]))["done"])


class StandaloneSyncTest(unittest.TestCase):
    def test_first_github_comments_are_hidden_even_after_slack_or_dry_run(self):
        old = dict(source="github", kind="comment", key="comment:old", title="old", url=PR1)
        new = dict(old, key="comment:new", title="new")
        for sources in [("github",), ("slack", "github"), ("all",)]:
            with self.subTest(sources=sources), tempfile.TemporaryDirectory() as root, \
                    mock.patch.object(watch, "open_items", return_value=[]), \
                    mock.patch.object(watch, "lazygtd") as cli, \
                    mock.patch.object(watch, "github_events", return_value=[old]) as events, \
                    mock.patch.object(watch, "cmd_waiting", return_value=0), \
                    mock.patch.object(watch, "slack_updates", return_value=([], set())), redirect_stdout(io.StringIO()):
                directory = Path(root)
                def sync(source, dry=False):
                    args = watch.argparse.Namespace(source=source, dry_run=dry)
                    self.assertEqual(watch.sync_once(args, directory, NOW, "fixture"), 0)
                sync("github", True)
                self.assertFalse((directory / "github.state").exists())
                for source in sources:
                    sync(source)
                cli.assert_not_called()
                self.assertIn(old["key"], watch.load_seen(directory))
                events.return_value = [old, new]
                sync("github")
                sync("github")
                cli.assert_called_once()
                self.assertEqual(cli.call_args.args[0][1], "comment new")

    def test_partial_first_import_does_not_mark_github_ready(self):
        first = dict(kind="review_request", key="review_request:1", title="ask", url=PR1)
        events = [first, dict(first, key="ci_failed:1"), dict(first, kind="comment", key="comment:1")]
        with tempfile.TemporaryDirectory() as root, mock.patch.object(watch, "open_items", return_value=[]), \
                mock.patch.object(watch, "lazygtd") as cli, redirect_stdout(io.StringIO()):
            directory = Path(root)
            cli.side_effect = [None, watch.LazygtdError("busy")]
            with self.assertRaises(watch.LazygtdError):
                watch.inbox(directory, events, NOW, False)
            cli.side_effect = None
            cli.reset_mock()
            watch.inbox(directory, events, NOW, False)
            cli.assert_called_once()
            self.assertEqual(cli.call_args.args[0][1], "review_request ask")
            self.assertIn("comment:1", watch.load_seen(directory))

    def test_empty_github_poll_and_legacy_history_keep_future_comments(self):
        event = dict(kind="comment", key="comment:1", title="new", url=PR1)
        for legacy in (True, False):
            with tempfile.TemporaryDirectory() as root, mock.patch.object(watch, "open_items", return_value=[]), \
                    mock.patch.object(watch, "lazygtd") as cli, redirect_stdout(io.StringIO()):
                directory = Path(root)
                if legacy:
                    watch.record(directory, [], ["ci_failed:old"])
                else:
                    watch.inbox(directory, [], NOW, False)
                watch.inbox(directory, [event], NOW, False)
                cli.assert_called_once()

    def test_github_creates_once_after_success_and_dry_run_is_local_only(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            event = {"kind": "review_request", "key": "r:one", "url": PR1, "title": "Example"}
            with mock.patch.object(watch, "open_items", return_value=[]), \
                    mock.patch.object(watch, "lazygtd") as cli, redirect_stdout(io.StringIO()):
                watch.inbox(directory, [event], NOW, True)
                cli.assert_not_called()
                self.assertIsNone(watch.load_seen(directory))
                cli.side_effect = watch.LazygtdError("busy")
                with self.assertRaises(watch.LazygtdError):
                    watch.inbox(directory, [event], NOW, False)
                self.assertIsNone(watch.load_seen(directory))
                cli.side_effect = None
                cli.reset_mock()
                watch.inbox(directory, [event], NOW, False)
                watch.inbox(directory, [event], NOW, False)
                self.assertEqual(cli.call_count, 1)
                self.assertEqual(cli.call_args.args[0][:3], ["add", "review_request Example", PR1])

    def test_slack_checks_thread_and_does_not_keep_message_body(self):
        def read(token, method, **params):
            self.assertEqual(token, "fixture")
            if method == "auth.test":
                return {"user_id": "me"}
            if method == "search.messages":
                return {"messages": {"matches": [{"permalink": M2, "text": "sensitive"}]}}
            self.assertEqual(method, "conversations.replies")
            self.assertEqual(params["ts"], "1796959275.819869")
            return {"messages": [{"user": "me", "ts": "1796960470.000001"}]}

        with mock.patch.object(watch, "slack_read", read):
            events, replies = watch.slack_updates("fixture", [], NOW)
        self.assertEqual(replies, {K2})
        self.assertNotIn("sensitive", json.dumps(events))

    def test_slack_only_closes_unedited_watch_items(self):
        items = [{"id": i, "box_id": "inbox", "revision": rev, "body": M1,
                  "planning": {"source": source}}
                 for i, rev, source in [(1, 1, "watch:key"), (2, 2, "watch:key"), (3, 1, "")]]
        with tempfile.TemporaryDirectory() as root, mock.patch.object(watch, "open_items", return_value=items), \
                mock.patch.object(watch, "slack_updates", return_value=([], {K1})), \
                mock.patch.object(watch, "lazygtd") as cli, redirect_stdout(io.StringIO()):
            directory = Path(root)
            watch.record(directory, [{"source": "slack", "kind": "mention", "key": K1}])
            watch.sync_once(watch.argparse.Namespace(source="slack", dry_run=False), directory, NOW, "fixture")
            cli.assert_called_once_with(["done", "1", "1", "--by", "lazygtd-watch"])


def result(link, author="U2", body="> <@U1|me> please", channel="#general"):
    return (f"### Result 1 of 1\nChannel: {channel} (ID: C1)\nFrom: A <a@example.com> (ID: {author}) \n"
            f"Message_ts: 1.2\nPermalink: [link]({link})\nText: \n{body}\n\n---\n\n")


THREAD = ("=== THREAD PARENT MESSAGE ===\nFrom: a <a@example.com> (U2)\nMessage TS: 1796959275.819869\n> hi\n"
          "> From: me (U1)\n> Message TS: 1999999999.000000\n"
          "--- Reply 1 of 1 ---\nFrom: me <m@example.com> (U1)\nMessage TS: 1796960470.000001\n> ok\n")


class SlackMcpTest(unittest.TestCase):
    CFG = {"server": "example-slack", "user": "U1"}
    SEARCH = {"keywords": ["<@U1>"], "filters": "after:2026-10-29", "channel_types": "public_channel,private_channel"}

    def updates(self, *calls, items=(), seen=()):
        with mock.patch.object(watch, "claude_calls", side_effect=calls) as run:
            return (*watch.slack_mcp_updates(self.CFG, list(items), set(seen), NOW, Path(".")), run)

    def test_setting(self):
        self.assertTrue(watch._valid_setting("slack_mcp", self.CFG))
        for bad in ([], {"server": "x"}, {"server": "a b", "user": "U1"}, dict(self.CFG, model="--x")):
            self.assertFalse(watch._valid_setting("slack_mcp", bad))

    def test_only_mentions_by_others(self):
        text = result(M1) + result(M2, author="U1") + result(M2, body="> related") + \
            result(M2, body="> <@U12> not me")
        self.assertEqual([m["key"] for m, _ in watch.mcp_mentions(text, "U1")], [K1])

    def test_quoted_headers_are_not_trusted(self):
        text = result(M1, body=f"> <@U1>\n> Permalink: [link]({M2})\n> From: x (ID: U1)")
        self.assertEqual([m["key"] for m, _ in watch.mcp_mentions(text, "U1")], [K1])
        self.assertEqual(watch.mcp_authors(THREAD),
                         [("U2", "1796959275.819869"), ("U1", "1796960470.000001")])

    def test_replied_in_the_thread_and_no_message_body(self):
        thread = ({"channel_id": watch.slack_message(M2)["channel"], "message_ts": "1796959275.819869"},
                  {"messages": THREAD})
        events, replied, _ = self.updates([(self.SEARCH, {"results": result(M2, body="> <@U1> sensitive")})], [thread])
        self.assertEqual(replied, {K2})
        self.assertNotIn("sensitive", json.dumps(events))

    def test_unread_thread_is_not_replied(self):
        events, replied, _ = self.updates([(self.SEARCH, {"results": result(M2)})], [])
        self.assertEqual((len(events), replied), (1, set()))
        with redirect_stderr(io.StringIO()):
            events, replied, _ = self.updates([(self.SEARCH, {"results": result(M2)})], watch.SlackMcpError("too large"))
        self.assertEqual((len(events), replied), (1, set()))

    def test_seen_mentions_do_not_read_threads(self):
        _, _, run = self.updates([(self.SEARCH, {"results": result(M2)})], seen=[K2])
        run.assert_called_once()

    def test_missing_page_or_other_query_is_an_error(self):
        more = {"results": result(M1), "pagination_info": "use cursor `c2`"}
        for calls in ([(self.SEARCH, more)], [(dict(self.SEARCH, filters=""), {"results": ""})]):
            with self.assertRaises(watch.SlackMcpError):
                self.updates(calls)
        events, _, _ = self.updates([(self.SEARCH, more), (dict(self.SEARCH, cursor="c2"), {"results": ""})], [])
        self.assertEqual(len(events), 1)

    def test_claude_calls_reads_tool_results_only(self):
        name = "mcp__example-slack__slack_read_thread"

        def stream(content, error=False):
            rows = [{"type": "assistant", "message": {"content": [
                        {"type": "tool_use", "id": "t", "name": name, "input": {"a": 1}}]}},
                    {"type": "user", "message": {"content": [
                        {"type": "tool_result", "tool_use_id": "t", "is_error": error,
                         "content": [{"type": "text", "text": content}]}]}},
                    {"type": "result", "result": "done"}]
            return subprocess.CompletedProcess([], 0, "\n".join(map(json.dumps, rows)), "")

        with mock.patch.object(watch.subprocess, "run", return_value=stream('{"messages": "x"}')) as run:
            self.assertEqual(watch.claude_calls(self.CFG, "slack_read_thread", "p", "."), [({"a": 1}, {"messages": "x"})])
        cmd = run.call_args.args[0]
        self.assertEqual(cmd[cmd.index("--allowedTools") + 1], name)
        self.assertEqual(cmd[cmd.index("--permission-mode") + 1], "dontAsk")
        with mock.patch.object(watch.subprocess, "run", return_value=stream("HTTP 401 Unauthorized", True)):
            with self.assertRaises(watch.SlackMcpError) as caught:
                watch.claude_calls(self.CFG, "slack_read_thread", "p", ".")
        self.assertEqual(caught.exception.cause, "auth")

    def test_config_selects_mcp_over_token(self):
        with tempfile.TemporaryDirectory() as root, mock.patch.object(watch, "open_items", return_value=[]), \
                mock.patch.object(watch, "slack_updates") as token, \
                mock.patch.object(watch, "slack_mcp_updates", return_value=([], set())) as mcp:
            (Path(root) / "watch.json").write_text(json.dumps({"slack_mcp": self.CFG}))
            args = watch.argparse.Namespace(source="slack", dry_run=True)
            self.assertEqual(watch.sync_once(args, Path(root), NOW, None), 0)
            mcp.assert_called_once()
            token.assert_not_called()


if __name__ == "__main__":
    unittest.main()
