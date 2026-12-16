"""Select a stable version for the updater, including pushes without a version bump."""

from pathlib import Path
import re
import subprocess
import sys


def parse(value):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", value):
        raise ValueError(f"Invalid stable release version {value!r}")
    return tuple(map(int, value.split(".")))


def select(declared, tags, revision):
    requested = parse(declared)
    releases = {}
    for line in tags.splitlines():
        target, tag = line.split()
        if re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
            releases[parse(tag[1:])] = target
    latest = max(releases, default=None)
    if latest is None or requested > latest:
        return declared
    if releases[latest] != revision:
        if revision in releases.values():
            raise ValueError("Refusing to republish an older tagged commit")
        major, minor, patch = latest
        latest = major, minor, patch + 1
    return ".".join(map(str, latest))


def stamp(version, root=Path(".")):
    parse(version)
    # Rewrite only this package in the build checkout. Keep dependency pins intact.
    for file, prefix in [("Cargo.toml", r"\[package\]"), ("Cargo.lock", r"\[\[package\]\]")]:
        path = root / file
        text, count = re.subn(
            rf'(?m)^({prefix}\nname = "myremote"\nversion = ")[^"]+"$',
            rf'\g<1>{version}"', path.read_text(encoding="utf-8"),
        )
        if count != 1:
            raise ValueError(f"Could not locate myremote version in {file}")
        path.write_text(text, encoding="utf-8")


if __name__ == "__main__":
    if sys.argv[1] == "select":
        tags = subprocess.check_output(
            ["git", "for-each-ref", "--format=%(objectname) %(refname:short)", "refs/tags"],
            text=True,
        )
        print(select(sys.argv[2], tags, sys.argv[3]))
    elif sys.argv[1] == "stamp":
        stamp(sys.argv[2])
    else:
        raise SystemExit("Expected select or stamp")
