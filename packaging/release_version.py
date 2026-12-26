"""Select a stable version for the updater, including pushes without a version bump."""

from hashlib import sha256
from pathlib import Path
import re
import subprocess
import sys


def parse(value):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", value):
        raise ValueError(f"Invalid stable release version {value!r}")
    return tuple(map(int, value.split(".")))


def contains(older, newer):
    return subprocess.run(["git", "merge-base", "--is-ancestor", older, newer]).returncode == 0


def select(declared, tags, revision, is_ancestor=contains):
    requested = parse(declared)
    releases = {}
    for line in tags.splitlines():
        target, tag = line.split()
        if re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
            releases[parse(tag[1:])] = target
    latest = max(releases, default=None)
    if latest is None:
        return declared
    if releases[latest] == revision:
        return ".".join(map(str, latest))
    if revision in releases.values() or not is_ancestor(releases[latest], revision):
        raise ValueError("Refusing to publish a revision behind the latest stable tag")
    if requested > latest:
        return declared
    major, minor, patch = latest
    return f"{major}.{minor}.{patch + 1}"


def manifests(version, root):
    # Rewrite only this package in the build checkout. Keep dependency pins intact.
    for file, prefix in [("Cargo.toml", r"\[package\]"), ("Cargo.lock", r"\[\[package\]\]")]:
        path = root / file
        text, count = re.subn(
            rf'(?m)^({prefix}\nname = "myremote"\nversion = ")[^"]+"$',
            rf'\g<1>{version}"', path.read_text(encoding="utf-8"),
        )
        if count != 1:
            raise ValueError(f"Could not locate myremote version in {file}")
        yield path, text


def stamp(version, root=Path(".")):
    parse(version)
    for path, text in list(manifests(version, root)):
        path.write_text(text, encoding="utf-8")


def fingerprint(root=Path(".")):
    # Keep the same dependency cache across app-only version bumps.
    digest = sha256()
    for _, text in manifests("0.0.0", root):
        digest.update(text.encode() + b"\0")
    return digest.hexdigest()


if __name__ == "__main__":
    if sys.argv[1] == "select":
        tags = subprocess.check_output(
            ["git", "for-each-ref",
             "--format=%(if)%(*objectname)%(then)%(*objectname)%(else)%(objectname)%(end) %(refname:strip=2)",
             "refs/tags"],
            text=True,
        )
        print(select(sys.argv[2], tags, sys.argv[3]))
    elif sys.argv[1] == "stamp":
        stamp(sys.argv[2])
    elif sys.argv[1] == "fingerprint":
        print(fingerprint())
    else:
        raise SystemExit("Expected select, stamp or fingerprint")
