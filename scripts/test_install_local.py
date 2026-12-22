"""Tests for scripts/install-local.sh with a fake cargo and throwaway repositories."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import textwrap
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parent / "install-local.sh"

FAKE_CARGO = textwrap.dedent(
    """\
    #!/bin/sh
    # Pretend to build: the binary prints the version the real build would.
    set -eu
    echo "$PWD" >> "$FAKE_CARGO_LOG"
    version=$(awk '/^name = "lazygtd"$/ { getline; sub(/^version = "/, ""); sub(/"$/, ""); print; exit }' Cargo.toml)
    mkdir -p "$CARGO_TARGET_DIR/release"
    printf '#!/bin/sh\\necho "lazygtd %s+%s"\\n# %s\\n' "$version" "$LAZYGTD_LOCAL_BUILD" "$(cat marker)" \\
        > "$CARGO_TARGET_DIR/release/lazygtd"
    chmod +x "$CARGO_TARGET_DIR/release/lazygtd"
    """
)


def git(cwd, *args):
    return subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()


class InstallLocalTest(unittest.TestCase):
    def setUp(self):
        self.tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.origin = self.tmp / "origin.git"
        git(self.tmp, "init", "--quiet", "--bare", "-b", "main", str(self.origin))
        self.upstream = self.tmp / "upstream"
        git(self.tmp, "clone", "--quiet", str(self.origin), str(self.upstream))
        self.commit_main("one")
        self.clone = self.tmp / "clone"
        git(self.tmp, "clone", "--quiet", str(self.origin), str(self.clone))
        (self.clone / "scripts").mkdir()
        shutil.copy(SCRIPT, self.clone / "scripts" / "install-local.sh")
        bindir = self.tmp / "bin"
        bindir.mkdir()
        (bindir / "cargo").write_text(FAKE_CARGO)
        (bindir / "cargo").chmod(0o755)
        self.dest = self.tmp / "home" / ".local" / "bin" / "lazygtd"
        self.log = self.tmp / "cargo.log"
        self.env = {
            **os.environ,
            "CARGO": str(bindir / "cargo"),
            "LAZYGTD_INSTALL_DEST": str(self.dest),
            "LAZYGTD_INSTALL_CACHE": str(self.tmp / "cache"),
            "FAKE_CARGO_LOG": str(self.log),
        }

    def commit_main(self, marker):
        (self.upstream / "Cargo.toml").write_text('[package]\nname = "lazygtd"\nversion = "0.1.0"\n')
        (self.upstream / "Cargo.lock").write_text('[[package]]\nname = "lazygtd"\nversion = "0.1.0"\n')
        (self.upstream / "marker").write_text(marker)
        git(self.upstream, "add", ".")
        git(self.upstream, "commit", "--quiet", "-m", marker)
        git(self.upstream, "push", "--quiet", "origin", "HEAD:main")
        return git(self.upstream, "rev-parse", "--short=7", "HEAD")

    def run_script(self, *args):
        return subprocess.run(
            ["sh", str(self.clone / "scripts" / "install-local.sh"), *args],
            cwd=self.clone,
            env=self.env,
            capture_output=True,
            text=True,
        )

    def installed(self):
        return subprocess.run([str(self.dest)], capture_output=True, text=True, check=True).stdout.strip()

    def builds(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def test_installs_origin_main_not_the_checked_out_branch(self):
        git(self.clone, "switch", "--quiet", "-c", "feature")
        (self.clone / "marker").write_text("feature")
        git(self.clone, "commit", "--quiet", "-am", "feature")
        newer = self.commit_main("two")

        result = self.run_script()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed(), f"lazygtd 0.1.0+main.{newer}")
        self.assertIn("# two", self.dest.read_text())
        self.assertEqual(git(self.clone, "rev-parse", "--abbrev-ref", "HEAD"), "feature")
        self.assertEqual((self.clone / "marker").read_text(), "feature")

    def test_stamps_highest_reachable_normal_version_on_the_export_only(self):
        for tag in ("v0.1.9", "v0.1.10", "v0.2.0-preview.1"):
            git(self.upstream, "tag", "--no-sign", tag)
        git(self.upstream, "push", "--quiet", "origin", "--tags")
        newer = self.commit_main("two")
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.installed(), f"lazygtd 0.1.10+main.{newer}")
        for name in ("Cargo.toml", "Cargo.lock"):
            self.assertIn('version = "0.1.10"', (self.tmp / "cache" / "src" / name).read_text())
            self.assertIn('version = "0.1.0"', (self.clone / name).read_text())

    def test_skips_a_build_that_is_already_installed_unless_forced(self):
        self.assertEqual(self.run_script().returncode, 0)
        again = self.run_script()
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertIn("already", again.stdout)
        self.assertEqual(len(self.builds()), 1)
        self.assertEqual(self.run_script("--force").returncode, 0)
        self.assertEqual(len(self.builds()), 2)

    def test_leaves_a_symlinked_destination_alone(self):
        self.dest.parent.mkdir(parents=True)
        target = self.tmp / "elsewhere"
        target.write_text("keep")
        self.dest.symlink_to(target)
        result = self.run_script()
        self.assertEqual(result.returncode, 1)
        self.assertIn("not a regular file", result.stderr)
        self.assertEqual(target.read_text(), "keep")
        self.assertEqual(self.builds(), [])

    def test_rejects_unknown_arguments(self):
        self.assertEqual(self.run_script("feature").returncode, 2)


if __name__ == "__main__":
    unittest.main()
