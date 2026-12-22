import pathlib
import tempfile
import unittest

from release_plan import bump, next_tag, read_refs, stamp


class ReleasePlanTest(unittest.TestCase):
    def test_first_normal_release_ignores_preview_tags(self):
        refs = {"v0.1.0-preview.53": "first", "v1.0.0-rc.1": "other"}
        self.assertEqual(next_tag("0.1.0", refs, refs, "second", lambda *_: False), "v0.1.0")
        self.assertEqual(next_tag("0.1.0", {}, [], "first", lambda *_: False), "v0.1.0")
        for invalid in ("0.1.0-preview.54", "0.1.0+dev", "0.01.0", "0.1"):
            with self.assertRaises(ValueError):
                next_tag(invalid, refs, refs, "second", lambda *_: False)

    def test_conventional_commit_bumps(self):
        for kind in ("fix", "fix(cli)", "perf", "build(deps)", "revert"):
            with self.subTest(kind=kind):
                self.assertEqual(bump((0, 1, 9), [f"{kind}: update"]), (0, 1, 10))
        self.assertEqual(bump((0, 1, 9), ["feat: add search"]), (0, 2, 0))
        self.assertEqual(bump((1, 1, 9), ["feat(cli): add search", "fix: bug"]), (1, 2, 0))
        self.assertIsNone(bump((0, 1, 9), [
            "docs: update", "ci: workflow", "test: exercise", "chore: tidy",
            "not conventional", "docs: examples\n\nfeat: example",
        ]))

    def test_breaking_changes_before_and_after_one(self):
        for change in (
            "refactor!: migrate", "feat(cli)!: remove flag",
            "fix: change\n\nBREAKING CHANGE: removed field",
            "refactor: change\n\nBREAKING-CHANGE: new config",
        ):
            with self.subTest(change=change):
                self.assertEqual(bump((0, 3, 7), [change]), (0, 4, 0))
                self.assertEqual(bump((1, 3, 7), ["feat: search", change]), (2, 0, 0))

    def test_bumps_once_from_latest_published_version(self):
        refs = {"v0.1.9": "first", "v0.1.10": "second", "v0.1.11": "failed"}

        def changes(base, head):
            self.assertEqual((base, head), ("second", "third"))
            return ["fix: bug", "feat(cli): add", "feat: more", "docs: guide"]

        published = ["v0.1.9", "v0.1.10"]
        self.assertEqual(
            next_tag("0.1.0", refs, published, "third", lambda *_: False, changes), "v0.2.0"
        )
        self.assertEqual(
            next_tag("0.1.0", refs, published, "third", lambda *_: False, lambda *_: ["fix: bug"]),
            "v0.1.12",
        )
        self.assertEqual(
            next_tag("0.1.0", refs, published, "third", lambda *_: False, lambda *_: ["docs: guide"]),
            "",
        )
        self.assertEqual(next_tag("1.0.0", refs, published, "third", lambda *_: False), "v1.0.0")

    def test_retries_finish_the_same_tag_only_once(self):
        refs = {"v0.1.0": "first", "v0.1.1": "second"}
        self.assertEqual(
            next_tag("0.1.0", refs, ["v0.1.0"], "second", lambda *_: False), "v0.1.1"
        )
        self.assertEqual(next_tag("0.1.0", refs, refs, "second", lambda *_: False), "")

    def test_an_older_rerun_cannot_supersede_a_newer_release(self):
        refs = {"v0.1.1": "newer"}
        self.assertEqual(
            next_tag("0.1.0", refs, refs, "older", lambda a, b: (a, b) == ("older", "newer")),
            "",
        )

    def test_missing_published_tag_stops_the_build(self):
        with self.assertRaisesRegex(ValueError, "missing Git tag"):
            next_tag("0.1.0", {}, ["v0.1.2"], "third", lambda *_: False)

    def test_annotated_tags_use_the_peeled_commit(self):
        self.assertEqual(read_refs(["v0.1.0\tobject\tcommit", "v0.2.0\tother\t"]), {
            "v0.1.0": "commit",
            "v0.2.0": "other",
        })

    def test_stamps_only_the_root_package_in_the_manifest_and_lockfile(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            package = 'name = "lazygtd"\nversion = "0.1.0-preview.8"\n'
            dependency = 'name = "other"\nversion = "0.1.0-preview.8"\n'
            manifest = root / "Cargo.toml"
            lock = root / "Cargo.lock"
            manifest.write_text("[package]\n" + package, encoding="utf-8")
            lock.write_text("[[package]]\n" + package + "\n[[package]]\n" + dependency, encoding="utf-8")
            stamp("v0.2.0", root)
            self.assertIn(package.replace("0.1.0-preview.8", "0.2.0"), manifest.read_text())
            self.assertIn(package.replace("0.1.0-preview.8", "0.2.0"), lock.read_text())
            self.assertIn(dependency, lock.read_text())
