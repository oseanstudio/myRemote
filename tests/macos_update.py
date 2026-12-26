"""Exercise a previous release's manual Update in a disposable Mac bundle.

Requires the matching trusted local tag and pyatv. Build the updater from
that tag with a headless entry point, an isolated destination and a CLI
relaunch check. Never launch the menu app or use the installed app's state.
"""
import argparse
import asyncio
import hashlib
import io
import json
import os
import plistlib
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

from companion_smoke import pair, protocol, receiver, start_remote
from reconnect import move


def output(*args):
    return subprocess.check_output(args, text=True, timeout=10).strip()


def replace_once(path, old, new):
    source = path.read_text()
    if source.count(old) != 1:
        raise RuntimeError(f"Incompatible updater source in {path.name}")
    path.write_text(source.replace(old, new))


def build_driver(root, version):
    archive = subprocess.check_output(["git", "archive", f"refs/tags/v{version}", "src", "Cargo.toml", "Cargo.lock"])
    source = root / "source"
    with tarfile.open(fileobj=io.BytesIO(archive)) as files:
        files.extractall(source, filter="data")
    # Main builds can stamp a patch version newer than the tagged manifest.
    subprocess.run([sys.executable, Path("packaging/release_version.py").resolve(), "stamp", version],
                   cwd=source, check=True)
    # Keep the original check, download, validation, helper, lock and exchange.
    entry = 'fn launch(options: Options) -> Result<(), Box<dyn std::error::Error>> {'
    replace_once(source / "src/main.rs", entry, entry + r'''
    if env::var_os("MYREMOTE_TEST_UPDATE").is_some() {
        let mut updater = update::Updater::new(&options);
        updater.update_now();
        let start = std::time::Instant::now();
        while !updater.poll() {
            let status = updater.status();
            if start.elapsed().as_secs() > 235 || status.starts_with("Could not")
                || status == "No update found" || status == "Update interrupted" {
                return Err(format!("Manual update did not finish ({status})").into());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        return Ok(());
    }
''')
    install = source / "src/update/install.rs"
    replace_once(install, "pub fn launch(ready: Ready) -> Result<()> {", r'''
pub fn launch(mut ready: Ready) -> Result<()> {
    // The driver and the unmodified copy live in the same temporary folder.
    let root = std::path::PathBuf::from(env::var_os("MYREMOTE_TEST_UPDATE").unwrap());
    assert_eq!(ready.target, root.join("Driver.app"));
    ready.target = root.join("Base.app");
''')
    replace_once(install, "    relaunch_mac(target, arguments, None)", r'''
    let _ = arguments;
    let version = Command::new(target.join("Contents/MacOS/myremote")).arg("--version").output()?;
    assert!(version.status.success());
    if env::var_os("MYREMOTE_TEST_ROLLBACK").is_some()
        && String::from_utf8_lossy(&version.stdout).trim() != format!("myRemote {}", crate::VERSION) {
        fs::write(target.with_file_name("before-rollback.txt"), version.stdout)?;
        return Err("simulated relaunch failure".into());
    }
    fs::write(target.with_file_name("relaunch.txt"), version.stdout)?;
    Ok(())''')
    build = Path("target/update-smoke").resolve()
    subprocess.run(["cargo", "build", "--quiet", "--locked", "--target-dir", build,
                    "--manifest-path", source / "Cargo.toml"], check=True)
    driver = root / "Driver.app/Contents/MacOS/myremote"
    driver.parent.mkdir(parents=True)
    shutil.copy2(build / "debug/myremote", driver)
    assert output(driver, "--version") == f"myRemote {version}"
    return driver


async def verify(binary, state, previous=None):
    with receiver(binary, state, *([] if previous else ["--pair"])) as (port, expect):
        if previous:
            credentials, old_identity = previous
        else:
            pin = int(expect(r"Pairing code (\d{4})")[1])
            credentials = await pair(port, pin, allowed=True)
        client = protocol(port, credentials)
        try:
            await asyncio.wait_for(client.start(), 5)
            identity, _ = await start_remote(client)
            await move(client, expect)
            if previous:
                assert identity == old_identity
                if "--connection-report" in output(binary, "--help"):
                    report = output(binary, "--state-dir", state, "--connection-report")
                    assert "Right edge 25%" in report
            return credentials, identity
        finally:
            client.stop()


def check_update(driver, old_app, version, expected, rollback=False):
    root = driver.parents[3]
    target = root / "Base.app"
    subprocess.run(["ditto", old_app, target], check=True)
    subprocess.run(["codesign", "--verify", "--strict", target], check=True)
    binary = target / "Contents/MacOS/myremote"
    assert output(binary, "--version") == f"myRemote {version}"
    state = root / "state"
    state.mkdir(mode=0o700)
    settings = state / "remote-controls.json"
    settings.write_text(json.dumps({"pointer_acceleration": "Off", "scroll_percent": 25,
                                    "jellyfin": {"guide_layout": True}}))
    previous = asyncio.run(verify(binary, state))
    protected = [settings, state / "identity.key", *state.glob("phone-*.pub")]
    assert len(protected) == 3
    digests = [hashlib.sha256(path.read_bytes()).digest() for path in protected]
    env = dict(os.environ, HOME=str(root), TMPDIR=str(root), MYREMOTE_TEST_UPDATE=str(root))
    env.pop("MYREMOTE_TEST_ROLLBACK", None)
    if rollback:
        env["MYREMOTE_TEST_ROLLBACK"] = "1"
    subprocess.run([driver, "--dry-run", "--ip", "127.0.0.1", "--state-dir", state],
                   env=env, check=True, timeout=245)
    assert json.loads((state / "updates.json").read_text())["available_version"] == expected
    marker = root / "relaunch.txt"
    end = time.monotonic() + 20
    while not marker.exists() or list(root.glob("myremote-helper-*")):
        if time.monotonic() >= end:
            raise RuntimeError("The update helper did not finish")
        time.sleep(0.05)
    actual = f"myRemote {version if rollback else expected}"
    assert marker.read_text().strip() == output(binary, "--version") == actual
    failed = root / "Library/Application Support/myRemote/update-error.txt"
    if rollback:
        assert (root / "before-rollback.txt").read_text().strip() == f"myRemote {expected}"
        assert "simulated relaunch failure" in failed.read_text()
    else:
        assert not failed.exists() and not list(root.glob(".myremote-update-*"))
    assert set(output("lipo", "-archs", binary).split()) == {"x86_64", "arm64"}
    subprocess.run(["codesign", "--verify", "--strict", target], check=True)
    asyncio.run(verify(binary, state, previous))
    assert digests == [hashlib.sha256(path.read_bytes()).digest() for path in protected]
    print(f"{version} offered {expected}. {'Rollback' if rollback else 'Update'} verified. "
          "Pairing, identity, settings and dry-run pointer output survived.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous_app", type=Path)
    parser.add_argument("expected")
    parser.add_argument("--rollback", action="store_true", help="also simulate relaunch failure")
    args = parser.parse_args()
    if sys.platform != "darwin" or not __debug__:
        parser.error("Run on macOS with Python assertions enabled")
    app = args.previous_app.resolve(strict=True)
    subprocess.run(["codesign", "--verify", "--strict", app], check=True)
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    assert info["CFBundleIdentifier"] == "com.oseanstudio.myremote"
    previous_version = info["CFBundleShortVersionString"]
    if not all(re.fullmatch(r"\d+\.\d+\.\d+", v) for v in (previous_version, args.expected)):
        parser.error("Expected stable versions")
    with tempfile.TemporaryDirectory(dir="/tmp") as folder:
        sandbox = Path(folder).resolve()
        driver = build_driver(sandbox, previous_version)
        check_update(driver, app, previous_version, args.expected)
        if args.rollback:
            with tempfile.TemporaryDirectory(dir="/tmp") as other:
                other_driver = Path(other).resolve() / driver.relative_to(sandbox)
                other_driver.parent.mkdir(parents=True)
                shutil.copy2(driver, other_driver)
                check_update(other_driver, app, previous_version, args.expected, rollback=True)
