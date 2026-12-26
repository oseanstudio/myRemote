"""Measure paired loopback reconnects through actual encrypted dry-run pointer output."""

import argparse
import asyncio
import json
from math import ceil
from pathlib import Path
import statistics
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import perf_counter

from companion_smoke import apple_integer, command, pair, protocol, receiver, touch_event


def summary(label, times):
    ordered = sorted(times)
    print(f"{label} n={len(times)} median={statistics.median(times):.3f} "
          f"p95={ordered[ceil(0.95 * len(times)) - 1]:.3f} "
          f"p99={ordered[ceil(0.99 * len(times)) - 1]:.3f} max={max(times):.3f} ms")


async def move(client, expect, dx=70):
    touch_event(client, 1, CoordinateX=250, CoordinateY=330, Nanoseconds=1_000_000)
    start = perf_counter()
    await command(client, "HIDTouch", {
        "TouchPhase": 2, "CoordinateX": 250 + dx, "CoordinateY": 345, "Nanoseconds": 17_666_667,
    })
    actual = expect(r"^Received (.*)$", timeout=2)[1]
    assert actual == f"pointer motion ({dx:.1f}, 15.0)", actual
    elapsed = perf_counter()
    touch_event(client, 3, CoordinateX=250 + dx, CoordinateY=345, Nanoseconds=34_333_333)
    return start, elapsed


async def cycles(port, expect, credentials, count, host="127.0.0.1"):
    timings = {name: [] for name in ("verify", "fresh", "warm", "motion")}
    for i in range(count):
        client = protocol(port, credentials, host)
        try:
            start = perf_counter()
            await asyncio.wait_for(client.start(), 5)
            timings["verify"].append(1000 * (perf_counter() - start))
            info = await command(client, "_systemInfo", {"_clFl": 128})
            assert apple_integer(info["_c"]["_lP"]) == port
            session = await command(client, "_sessionStart", {
                "_srvT": "com.apple.tvremoteservices", "_sid": i + 1,
            })
            assert 0 < apple_integer(session["_c"]["_sid"]) <= 0xFFFFFFFF
            for kind in ("fresh", "warm"):
                if kind == "warm":
                    start = perf_counter()
                ready = await command(client, "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
                assert ready["_c"]["ProtocolVersionKey"] == "1.2"
                motion, elapsed = await move(client, expect, 70 if kind == "fresh" else -70)
                timings[kind].append(1000 * (elapsed - start))
                timings["motion"].append(1000 * (elapsed - motion))
                await command(client, "TVRCSessionStop", {})
        finally:
            client.stop()
    for label, values in timings.items():
        summary(label, values)


async def switch_paths(direct, nearby, expect, credentials, count):
    """Use the two real listeners over loopback, with no physical radio claims."""
    ports = (direct, nearby)
    clients = [protocol(port, credentials) for port in ports]
    elapsed = []
    dropped = None
    recovered = 0
    try:
        for client in clients:
            await asyncio.wait_for(client.start(), 5)
        for i in range(count):
            path = i % 2
            client, stale = clients[path], clients[1 - path]
            start = perf_counter()
            response = await command(client, "_systemInfo", {"_clFl": 128})
            assert apple_integer(response["_c"]["_lP"]) == ports[path]
            await command(client, "_sessionStart", {"_sid": i + 1})
            await command(client, "TVRCSessionStart", {})
            if i and stale is not dropped:
                assert stale.connection.connected, f"unexpected disconnect on switch {i}"
                await command(stale, "HIDCommand", {"HIDCommand": 1, "HIDButtonState": 2})
                await command(stale, "TVRCSessionStop", {})
            _, end = await move(client, expect, 70 if path else -70)
            elapsed.append(1000 * (end - start))
            if dropped is not None:
                assert stale is dropped
                clients[1 - path] = protocol(ports[1 - path], credentials)
                await asyncio.wait_for(clients[1 - path].start(), 5)
                dropped = None
                recovered += 1
            # Abort the live transport. The next turn must use the surviving
            # encrypted path through first input before repairing this one.
            if i % 25 == 24 and i + 1 < count:
                client.connection.transport.abort()
                client.stop()
                dropped = client
        assert recovered == (count - 1) // 25
    finally:
        for client in clients:
            client.stop()
    summary("switch with late input and stop", elapsed)


def snapshot(sampler, pid, label, start=None):
    counters = json.loads(subprocess.check_output([sampler, str(pid)], timeout=5))
    now = perf_counter()
    keys = ("cpu_ms", "instructions", "interrupt_wakeups", "package_wakeups")
    current = {key: value for key, value in counters.items() if key not in keys}
    if start is None:
        print(label, "start", current, flush=True)
    else:
        then, previous = start
        delta = {key: round(counters[key] - previous[key], 3) for key in keys}
        print(label, f"elapsed={now - then:.3f}s", "delta", delta, "end", current, flush=True)
    return now, counters


async def sample_idle(sampler, seconds, port, expect, credentials, host):
    async def sample(label):
        await asyncio.sleep(1)
        start = snapshot(sampler, expect.pid, label)
        await asyncio.sleep(seconds)
        snapshot(sampler, expect.pid, f"{label} ({seconds}s)", start)

    await sample("Disconnected")
    client = protocol(port, credentials, host)
    try:
        await asyncio.wait_for(client.start(), 5)
        await command(client, "_systemInfo", {"_clFl": 128})
        await command(client, "_sessionStart", {"_sid": 123})
        await command(client, "TVRCSessionStart", {})
        await command(client, "_tiStart", {})
        await move(client, expect)
        await sample("Active with keyboard subscribed")
        await move(client, expect)
        await command(client, "TVRCSessionStop", {})
        await sample("Parked")
        await command(client, "TVRCSessionStart", {})
        await move(client, expect)
    finally:
        client.stop()


async def soak(port, expect, credentials, host):
    """Cross the real one-hour idle deadline with two encrypted connections."""
    waiting = protocol(port, credentials, host)
    warm = protocol(port, credentials, host)
    try:
        for client in (waiting, warm):
            await asyncio.wait_for(client.start(), 5)
            await command(client, "_systemInfo", {"_clFl": 128})
        await command(warm, "TVRCSessionStart", {})
        await move(warm, expect)
        await command(warm, "TVRCSessionStop", {})
        print("Leaving one preflight and one parked connection idle for 59 minutes.", flush=True)
        await asyncio.sleep(59 * 60)
        assert waiting.connection.connected and warm.connection.connected
        await command(warm, "TVRCSessionStart", {})
        await move(warm, expect)
        print("Reopened the parked transport. Checking independent preflight expiry.", flush=True)
        await asyncio.sleep(70)
        assert not waiting.connection.connected, "preflight outlived the idle deadline"
        await move(warm, expect)
        await cycles(port, expect, credentials, 1, host)
        print("The inactive socket expired and both warm and fresh input worked.")
    finally:
        waiting.stop()
        warm.stop()


async def run(binary, state, args):
    if args.sample:
        sampler = Path(state) / "usage"
        subprocess.run(["xcrun", "swiftc", Path(__file__).with_name("mac_usage.swift"),
                        "-o", sampler], check=True)
    with receiver(binary, state, "--pair", nearby=args.nearby,
                  default_network=args.ipv6) as (port, expect):
        if args.nearby:
            direct = int(expect(r"^TCP ports.*companion (\d+)")[1])
            assert direct != port
        pin = int(expect(r"Pairing code (\d{4})")[1])
        credentials = await pair(port, pin, allowed=True)
        host = "::1" if args.ipv6 else "127.0.0.1"
        if args.sample:
            await sample_idle(sampler, args.sample, port, expect, credentials, host)
            await asyncio.sleep(1)
            before = snapshot(sampler, expect.pid, "Before cycles")
        await cycles(port, expect, credentials, args.cycles, host)
        if args.sample:
            snapshot(sampler, expect.pid, "Reconnect workload", before)
            await asyncio.sleep(15)
            snapshot(sampler, expect.pid, "Including 15s to settle", before)
        if args.soak:
            await soak(port, expect, credentials, host)
        if args.nearby:
            await switch_paths(direct, port, expect, credentials, args.cycles)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--cycles", type=int, default=1000)
    parser.add_argument("--sample", type=int, metavar="SECONDS",
                        help="sample three idle states and reconnect resources on macOS")
    parser.add_argument("--soak", action="store_true", help="also verify a real hour of idle time")
    path = parser.add_mutually_exclusive_group()
    path.add_argument("--nearby", action="store_true", help="macOS Nearby port over loopback")
    path.add_argument("--ipv6", action="store_true", help="macOS dual-stack listener over ::1")
    args = parser.parse_args()
    if args.cycles < 1:
        parser.error("--cycles must be positive")
    if args.sample is not None and not 1 <= args.sample <= 3500:
        parser.error("--sample must be between 1 and 3500 seconds per state")
    if (args.nearby or args.ipv6 or args.sample) and sys.platform != "darwin":
        parser.error("Nearby, dual-stack and resource checks require macOS")
    if not __debug__:
        parser.error("Enable Python assertions to run this test")
    print("Loopback only. Fresh and warm include first pointer output. Pair setup excluded.")
    with TemporaryDirectory(dir="/tmp" if sys.platform == "darwin" else None) as directory:
        asyncio.run(run(args.binary.resolve(strict=True), directory, args))
