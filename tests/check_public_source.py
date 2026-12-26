"""Check the Git index before publishing myRemote source."""

from pathlib import PurePosixPath
import re
import subprocess


allowed_files = {".gitattributes", ".gitignore", "Cargo.toml", "Cargo.lock", "AGENTS.md", "README.md", "LICENSE"}
allowed_dirs = {".github", "docs", "packaging", "src", "tests"}
allowed_extensions = {".rs", ".md", ".py", ".sh", ".swift", ".yml", ".plist", ".rules", ".desktop", ".svg"}
markers = re.compile(
    rb"-----BEGIN [A-Z ]*PRIVATE " rb"KEY-----"
    rb"|" rb"gh[pousr]_[A-Za-z0-9]{20,}"
    rb"|" rb"github_pat_[A-Za-z0-9_]{20,}"
    rb"|" rb"(?:AKIA|ASIA)[0-9A-Z]{16}"
    rb"|" rb"(?:[a-z]:[\\/]+Users[\\/]+|/Users/)[A-Za-z0-9_.-]+[\\/]",
    re.IGNORECASE,
)


def check_entry(entry, reader):
    header, name = entry.split(b"\t", 1)
    mode, digest, stage = header.decode().split()
    path = PurePosixPath(name.decode("utf-8"))
    allowed = (
        path.as_posix() in allowed_files
        or path.as_posix() == "packaging/linux/AppRun"
        or (path.parts[0] in allowed_dirs and path.suffix in allowed_extensions)
    )
    ignored_name = any(
        part.startswith(("._", ".env")) or ".sync-conflict-" in part for part in path.parts
    )
    if not allowed or ignored_name or mode not in {"100644", "100755"} or stage != "0":
        raise SystemExit(f"Unexpected public file: {path}")
    # Query the staged object, never the working copy. Read one response
    # at a time so the size check bounds memory even for an accidental binary.
    reader.stdin.write(digest.encode() + b"\n")
    reader.stdin.flush()
    oid, kind, length = reader.stdout.readline().split()
    size = int(length)
    if oid.decode() != digest or kind != b"blob" or not 0 <= size <= 512_000:
        raise SystemExit(f"Review this file before publishing: {path}")
    content = reader.stdout.read(size)
    if len(content) != size or reader.stdout.read(1) != b"\n" or b"\0" in content or markers.search(content):
        raise SystemExit(f"Review this file before publishing: {path}")


entries = subprocess.check_output(["git", "ls-files", "--stage", "-z"])
with subprocess.Popen(["git", "cat-file", "--batch"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as reader:
    for entry in entries.split(b"\0"):
        if entry:
            check_entry(entry, reader)
if reader.returncode:
    raise SystemExit("Failed to inspect the Git index.")

print("Public source check passed.")
