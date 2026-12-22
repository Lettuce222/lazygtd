"""Allocate a release for a main commit and stamp the build's Cargo version."""

import json
import pathlib
import re
import subprocess
import sys

NUMBER = r"(0|[1-9][0-9]{0,8})"
TAG = re.compile(rf"v{NUMBER}\.{NUMBER}\.{NUMBER}")
HEADER = re.compile(r"([\w-]+)(?:\([^)\n]+\))?(!)?: \S")
BREAKING = re.compile(r"^BREAKING[ -]CHANGE: \S", re.MULTILINE)


def key(tag):
    match = TAG.fullmatch(tag)
    return tuple(map(int, match.groups())) if match else None


def commit_messages(base, commit):
    log = subprocess.check_output(
        ["git", "log", "--no-merges", "-z", "--format=%B", f"{base}..{commit}", "--"],
        encoding="utf-8", errors="replace",
    )
    return log.split("\0")


def bump(version, messages):
    major, minor, patch = version
    candidates = []
    for message in messages:
        header = HEADER.match(message)
        if BREAKING.search(message) or (header and header[2]):
            return (major + 1, 0, 0) if major else (0, minor + 1, 0)
        if header and header[1].lower() == "feat":
            candidates.append((major, minor + 1, 0))
        elif header and header[1].lower() in ("fix", "perf", "revert", "build"):
            candidates.append((major, minor, patch + 1))
    return max(candidates, default=None)


def root_version(metadata):
    manifest = pathlib.Path("Cargo.toml").resolve()
    packages = [
        p for p in metadata["packages"]
        if p["name"] == "lazygtd" and pathlib.Path(p["manifest_path"]).resolve() == manifest
    ]
    if len(packages) != 1:
        raise ValueError("missing or ambiguous root lazygtd Cargo package")
    return packages[0]["version"]


def next_tag(source_version, refs, published, commit, is_ancestor, messages=commit_messages):
    source = key("v" + source_version)
    if source is None:
        raise ValueError("expected a normal lazygtd version (X.Y.Z)")

    # Historical preview tags do not reserve their normal release.
    reserved = {v: target for tag, target in refs.items() if (v := key(tag))}
    latest = max(filter(None, map(key, published)), default=None)
    if latest:
        if latest not in reserved:
            raise ValueError("missing Git tag for the latest published release")
        base = reserved[latest]
        if base == commit or is_ancestor(commit, base):
            return ""

    # Resume a failed publish without allocating a second tag for this commit.
    own = max((v for v, target in reserved.items() if target == commit), default=None)
    if own and latest and own <= latest:
        return ""
    version = own or source
    if not own and latest and source <= latest:
        version = bump(latest, messages(base, commit))
        if not version:
            return ""
    # An interrupted publish may already have reserved this version.
    highest = max(reserved, default=None)
    if not own and highest and version <= highest:
        major, minor, patch = highest
        version = (major, minor, patch + 1)
    return "v" + ".".join(map(str, version))


def read_refs(lines):
    refs = {}
    for line in lines:
        tag, commit, peeled = line.split("\t")
        refs[tag] = peeled or commit
    return refs


def is_ancestor(older, newer):
    result = subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], check=False)
    if result.returncode not in (0, 1):
        result.check_returncode()
    return result.returncode == 0


def stamp(tag, directory):
    if key(tag) is None:
        raise ValueError("unsupported lazygtd release tag")
    changed = {}
    for name in ("Cargo.toml", "Cargo.lock"):
        path = directory / name
        contents, found = re.subn(
            r'(?m)^name = "lazygtd"\nversion = "[^"\n]+"$',
            f'name = "lazygtd"\nversion = "{tag[1:]}"',
            path.read_text(encoding="utf-8"),
        )
        if found != 1:
            raise ValueError(f"missing or ambiguous lazygtd version in {path}")
        changed[path] = contents
    for path, contents in changed.items():
        path.write_bytes(contents.encode("utf-8"))


if __name__ == "__main__":
    if sys.argv[1] == "stamp":
        stamp(sys.argv[2], pathlib.Path.cwd())
    else:
        _, _, metadata_path, published_path, refs_path, commit = sys.argv
        metadata = json.loads(pathlib.Path(metadata_path).read_bytes())
        published = pathlib.Path(published_path).read_text(encoding="utf-8").splitlines()
        refs = read_refs(pathlib.Path(refs_path).read_text(encoding="utf-8").splitlines())
        print(next_tag(root_version(metadata), refs, published, commit, is_ancestor))
