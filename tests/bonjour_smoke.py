"""Verify that Apple's Bonjour resolves the receiver's native advertisements."""

import asyncio
from pathlib import Path
import re
import plistlib
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from uuid import uuid4


async def stop(process):
    if process.returncode is None:
        process.terminate()
        try:
            await asyncio.wait_for(process.wait(), 3)
        except TimeoutError:
            process.kill()
            await process.wait()


async def find(process, pattern):
    while line := await process.stdout.readline():
        if match := re.search(pattern, line.decode(errors="replace")):
            return match
    raise AssertionError(f"Process ended before printing {pattern}")


async def lookup(name, service, expected_port, txt_pattern=None, interface=None):
    browser = await asyncio.create_subprocess_exec(
        "/usr/bin/dns-sd", *(["-i", str(interface)] if interface else []),
        "-L", name, service, "local.",
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT,
    )
    try:
        result = await asyncio.wait_for(find(browser, r"can be reached at [^\s]+:(\d+)"), 15)
        assert int(result[1]) == expected_port, (service, result[1], expected_port)
        if txt_pattern and not re.search(txt_pattern, result.string):
            await asyncio.wait_for(find(browser, txt_pattern), 5)
    finally:
        await stop(browser)


async def browse_peer_airplay(name):
    browser = await asyncio.create_subprocess_exec(
        "/usr/bin/dns-sd", "-B", "_airplay-p2p._tcp", "local.",
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT,
    )
    try:
        match = await asyncio.wait_for(
            find(browser, rf"\bAdd\b.*?([0-9A-F]{{12}}@{re.escape(name)} · Nearby)\s*$"), 15,
        )
        return match[1]
    finally:
        await stop(browser)


def active_awdl():
    index = {name: i for i, name in socket.if_nameindex()}.get("awdl0")
    if index is not None:
        info = subprocess.check_output(["/sbin/ifconfig", "awdl0"], text=True, timeout=5)
        if "RUNNING" in info and re.search(r"(?m)^\s*inet6?\s", info):
            return index
    print("Skipping interface-specific lookup. AWDL is absent or has no running IP interface.")
    return None


async def smoke(binary, directory, use_nearby):
    name = f"myRemote-Bonjour-{uuid4().hex[:8]}"
    server = await asyncio.create_subprocess_exec(
        str(binary), "--name", name, "--dry-run", "--verbose", "--state-dir", directory,
        *(["--nearby"] if use_nearby else []),
        stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT,
    )
    try:
        endpoints = r".*discovery (\d+)\s+companion (\d+)\s+AirPlay discovery (\d+)"
        nearby = await asyncio.wait_for(
            find(server, r"^Nearby ports" + endpoints + r"\s+AirPlay peer discovery (\d+)"), 12,
        ) if use_nearby else None
        ports = await asyncio.wait_for(find(server, r"^TCP ports" + endpoints), 10)
        # Resolve both scopes under the very same name. A default lookup must
        # return the direct ports even while all Nearby listeners are ready.
        awdl = active_awdl() if nearby else None
        for i, service in enumerate(
            ["_mediaremotetv._tcp", "_companion-link._tcp", "_airplay._tcp"], 1
        ):
            await lookup(name, service, int(ports[i]), r"(?i)\brpFl=0x36782\b" if i == 2 else None)
            if nearby and awdl:
                await lookup(name, service, int(nearby[i]),
                             r"(?i)\brpFl=0x36F82\b" if i == 2 else None, awdl)
        if not nearby:
            return
        # Cached browse results include all active interfaces. A second
        # Companion name for this pairing can leave the picker on a stale route.
        browser = await asyncio.create_subprocess_exec(
            "/usr/bin/dns-sd", "-B", "_companion-link._tcp", "local.",
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT,
        )
        try:
            first = await asyncio.wait_for(find(browser, rf"\bAdd\b.*{re.escape(name)}(.*)$"), 5)
            assert not first[1].strip(), first.string
            try:
                duplicate = await asyncio.wait_for(
                    find(browser, rf"\bAdd\b.*{re.escape(name)}\s+· Nearby"), 0.5,
                )
            except asyncio.TimeoutError:
                pass
            else:
                raise AssertionError(duplicate.string)
        finally:
            await stop(browser)
        peer_port = int(nearby[4])
        await lookup(await browse_peer_airplay(name), "_airplay-p2p._tcp", peer_port)
        reader, writer = await asyncio.open_connection("127.0.0.1", peer_port)
        try:
            writer.write(b"GET /info HTTP/1.1\r\nHost: localhost\r\n\r\n")
            await writer.drain()
            headers = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 5)
            assert headers.startswith(b"HTTP/1.1 200 OK\r\n")
            size = int(re.search(rb"Content-Length: (\d+)", headers)[1])
            info = plistlib.loads(await asyncio.wait_for(reader.readexactly(size), 5))
            assert info["name"] == name
        finally:
            writer.close()
            await writer.wait_closed()
        for address in ["127.0.0.1", "::1"]:
            _, writer = await asyncio.open_connection(address, int(ports[2]))
            writer.close()
            await writer.wait_closed()
    finally:
        await stop(server)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions to run this test")
    with TemporaryDirectory(prefix="myremote-bonjour-") as directory:
        for use_nearby in [False, True]:
            asyncio.run(smoke(Path(sys.argv[1]).resolve(strict=True), directory, use_nearby))
    print("Apple Bonjour resolved direct LAN ports with Nearby off and on, and checked AWDL where available.")
