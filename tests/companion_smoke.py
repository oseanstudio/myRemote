"""Exercise the built receiver with pyatv 0.18.0 and a disposable identity."""

import asyncio
import base64
import json
from io import BytesIO
from unittest.mock import patch
from contextlib import contextmanager
from pathlib import Path
import plistlib
from queue import Empty, Queue
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic

from pyatv import exceptions
from pyatv.protocols.mrp import messages, protobuf
from pyatv.settings import InfoSettings
from pyatv.support import opack
from pyatv.support.variant import write_variant
from pyatv.auth.hap_srp import SRPAuthHandler
from pyatv.conf import ManualService
from pyatv.const import Protocol
from pyatv.protocols.companion.auth import CompanionPairSetupProcedure
from pyatv.protocols.companion.connection import CompanionConnection, FrameType
from pyatv.protocols.companion.plist_payloads.rti_text_operations import (
    get_rti_clear_text_payload,
    get_rti_input_text_payload,
)
from pyatv.protocols.companion.protocol import CompanionProtocol


# Apple's RTIKeyedArchiver output for inserting "rti fixture " with no UUID.
SESSION_KEYBOARD_EDIT = base64.b64decode(
    "YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb25ZJGFyY2hpdmVyVCR0b3BYJG9iamVjdHMSAAGGoF8QEFJU"
    "SUtleWVkQXJjaGl2ZXLRCAledGV4dE9wZXJhdGlvbnOAAaYLDBUZGiFVJG51bGzUDQ4PEBERExRfEBdp"
    "c0F1dG9GaWxsVGV4dE9wZXJhdGlvbl8QHGlzRXhwbGljaXRBdXRvRmlsbEludm9jYXRpb25ea2V5Ym9h"
    "cmRPdXRwdXRWJGNsYXNzCAiAAoAF0hYQFxhdaW5zZXJ0aW9uVGV4dIADgARccnRpIGZpeHR1cmUg0hsc"
    "HR5aJGNsYXNzbmFtZVgkY2xhc3Nlc18QEFRJS2V5Ym9hcmRPdXRwdXSiHyBfEBBUSUtleWJvYXJkT3V0"
    "cHV0WE5TT2JqZWN00hscIiNfEBFSVElUZXh0T3BlcmF0aW9uc6IkIF8QEVJUSVRleHRPcGVyYXRpb25z"
    "AAgAEQAaACQAKQAyADcASgBNAFwAXgBlAGsAdACOAK0AvADDAMQAxQDHAMkAzgDcAN4A4ADtAPIA/QEG"
    "ARkBHAEvATgBPQFRAVQAAAAAAAACAQAAAAAAAAAlAAAAAAAAAAAAAAAAAAABaA=="
)


# Apple RTI archives for a pending "Swipe", committing it, and appending space.
MARKED_WORD = base64.b64decode(
    "YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb25ZJGFyY2hpdmVyVCR0b3BYJG9iamVjdHMSAAGGoF8QEFJU"
    "SUtleWVkQXJjaGl2ZXLRCAledGV4dE9wZXJhdGlvbnOAAakLDBcZICorLDBVJG51bGzVDQ4PEBESEhQV"
    "Fl8QF2lzQXV0b0ZpbGxUZXh0T3BlcmF0aW9uXxAcaXNFeHBsaWNpdEF1dG9GaWxsSW52b2NhdGlvbl8Q"
    "EGludGVybWVkaWF0ZVRleHRea2V5Ym9hcmRPdXRwdXRWJGNsYXNzCAiABIACgAjRERiAA9IaGxwdWiRj"
    "bGFzc25hbWVYJGNsYXNzZXNfEBBUSUtleWJvYXJkT3V0cHV0oh4fXxAQVElLZXlib2FyZE91dHB1dFhO"
    "U09iamVjdNUhIiMkESUmJygpXxAPY2FuZGlkYXRlT2Zmc2V0W2lucHV0U3RyaW5nXWRpc3BsYXlTdHJp"
    "bmdfEBVoaWdobGlnaHRTZWdtZW50SW5kZXgTf/////////+ABYAGE3//////////gAdTc3dpVVN3aXBl"
    "0hobLS5fEBpUSUtleWJvYXJkSW50ZXJtZWRpYXRlVGV4dKIvH18QGlRJS2V5Ym9hcmRJbnRlcm1lZGlh"
    "dGVUZXh00hobMTJfEBFSVElUZXh0T3BlcmF0aW9uc6IzH18QEVJUSVRleHRPcGVyYXRpb25zAAgAEQAa"
    "ACQAKQAyADcASgBNAFwAXgBoAG4AeQCTALIAxQDUANsA3ADdAN8A4QDjAOYA6ADtAPgBAQEUARcBKgEz"
    "AT4BUAFcAWoBggGLAY0BjwGYAZoBngGkAakBxgHJAeYB6wH/AgIAAAAAAAACAQAAAAAAAAA0AAAAAAAA"
    "AAAAAAAAAAACFg=="
)

STYLED_WORD = base64.b64decode(
    "YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb25ZJGFyY2hpdmVyVCR0b3BYJG9iamVjdHMSAAGGoF8QEFJU"
    "SUtleWVkQXJjaGl2ZXLRCAledGV4dE9wZXJhdGlvbnOAAa4LDBcZICYnLTE1Oz5DR1UkbnVsbNUNDg8Q"
    "ERITEhUWXxAXaXNBdXRvRmlsbFRleHRPcGVyYXRpb25fEBZzdHlsZWRJbnRlcm1lZGlhdGVUZXh0XxAc"
    "aXNFeHBsaWNpdEF1dG9GaWxsSW52b2NhdGlvbl5rZXlib2FyZE91dHB1dFYkY2xhc3MIgAQIgAKADdER"
    "GIAD0hobHB1aJGNsYXNzbmFtZVgkY2xhc3Nlc18QEFRJS2V5Ym9hcmRPdXRwdXSiHh9fEBBUSUtleWJv"
    "YXJkT3V0cHV0WE5TT2JqZWN00xEhIiMkJVtpbnB1dFN0cmluZ18QE3N0eWxlZERpc3BsYXlTdHJpbmeA"
    "DIAFgAZTc3dp0ygRKSorLFhOU1N0cmluZ1xOU0F0dHJpYnV0ZXOAB4ALgAnSES4vMFhOUy5ieXRlc4AI"
    "RVN3aXBl0hobMjNfEA9OU011dGFibGVTdHJpbmejMjQfWE5TU3RyaW5n0zY3ETg5OldOUy5rZXlzWk5T"
    "Lm9iamVjdHOgoIAK0hobPD1cTlNEaWN0aW9uYXJ5ojwf0hobP0BfEBlOU011dGFibGVBdHRyaWJ1dGVk"
    "U3RyaW5no0FCH18QGU5TTXV0YWJsZUF0dHJpYnV0ZWRTdHJpbmdfEBJOU0F0dHJpYnV0ZWRTdHJpbmfS"
    "GhtERV8QGVJUSVN0eWxlZEludGVybWVkaWF0ZVRleHSiRh9fEBlSVElTdHlsZWRJbnRlcm1lZGlhdGVU"
    "ZXh00hobSElfEBFSVElUZXh0T3BlcmF0aW9uc6JKH18QEVJUSVRleHRPcGVyYXRpb25zAAgAEQAaACQA"
    "KQAyADcASgBNAFwAXgBtAHMAfgCYALEA0ADfAOYA5wDpAOoA7ADuAPEA8wD4AQMBDAEfASIBNQE+AUUB"
    "UQFnAWkBawFtAXEBeAGBAY4BkAGSAZQBmQGiAaQBqgGvAcEBxQHOAdUB3QHoAekB6gHsAfEB/gIBAgYC"
    "IgImAkICVwJcAngCewKXApwCsAKzAAAAAAAAAgEAAAAAAAAASwAAAAAAAAAAAAAAAAAAAsc="
)

UNMARK_WORD = base64.b64decode(
    "YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb25ZJGFyY2hpdmVyVCR0b3BYJG9iamVjdHMSAAGGoF8QEFJU"
    "SUtleWVkQXJjaGl2ZXLRCAledGV4dE9wZXJhdGlvbnOAAaULDBUZIFUkbnVsbNQNDg8QERETFF8QF2lz"
    "QXV0b0ZpbGxUZXh0T3BlcmF0aW9uXxAcaXNFeHBsaWNpdEF1dG9GaWxsSW52b2NhdGlvbl5rZXlib2Fy"
    "ZE91dHB1dFYkY2xhc3MICIACgATSFhAXGF8QEXVubWFya0lmTmVjZXNzYXJ5CYAD0hobHB1aJGNsYXNz"
    "bmFtZVgkY2xhc3Nlc18QEFRJS2V5Ym9hcmRPdXRwdXSiHh9fEBBUSUtleWJvYXJkT3V0cHV0WE5TT2Jq"
    "ZWN00hobISJfEBFSVElUZXh0T3BlcmF0aW9uc6IjH18QEVJUSVRleHRPcGVyYXRpb25zAAgAEQAaACQA"
    "KQAyADcASgBNAFwAXgBkAGoAcwCNAKwAuwDCAMMAxADGAMgAzQDhAOIA5ADpAPQA/QEQARMBJgEvATQB"
    "SAFLAAAAAAAAAgEAAAAAAAAAJAAAAAAAAAAAAAAAAAAAAV8="
)

COMMIT_WITH_SPACE = base64.b64decode(
    "YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb25ZJGFyY2hpdmVyVCR0b3BYJG9iamVjdHMSAAGGoF8QEFJU"
    "SUtleWVkQXJjaGl2ZXLRCAledGV4dE9wZXJhdGlvbnOAAacLDBUbHB0kVSRudWxs1A0ODxARERMUXxAX"
    "aXNBdXRvRmlsbFRleHRPcGVyYXRpb25fEBxpc0V4cGxpY2l0QXV0b0ZpbGxJbnZvY2F0aW9uXmtleWJv"
    "YXJkT3V0cHV0ViRjbGFzcwgIgAKABtMQFhcYGRpdaW5zZXJ0aW9uVGV4dFx0ZXh0VG9Db21taXSABYAE"
    "gANVU3dpcGVRINIeHyAhWiRjbGFzc25hbWVYJGNsYXNzZXNfEBBUSUtleWJvYXJkT3V0cHV0oiIjXxAQ"
    "VElLZXlib2FyZE91dHB1dFhOU09iamVjdNIeHyUmXxARUlRJVGV4dE9wZXJhdGlvbnOiJyNfEBFSVElU"
    "ZXh0T3BlcmF0aW9ucwAIABEAGgAkACkAMgA3AEoATQBcAF4AZgBsAHUAjwCuAL0AxADFAMYAyADKANEA"
    "3wDsAO4A8ADyAPgA+gD/AQoBEwEmASkBPAFFAUoBXgFhAAAAAAAAAgEAAAAAAAAAKAAAAAAAAAAAAAAA"
    "AAAAAXU="
)


# Apple RTI output for selecting a candidate without an insertion string.
ACCEPTED_WORD = base64.b64decode(
    "YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb25ZJGFyY2hpdmVyVCR0b3BYJG9iamVjdHMSAAGGoF8QEFJU"
    "SUtleWVkQXJjaGl2ZXLRCAledGV4dE9wZXJhdGlvbnOAAa0LDBUZN0IvQ0RFRk5SVSRudWxs1A0ODxAR"
    "ERMUXxAXaXNBdXRvRmlsbFRleHRPcGVyYXRpb25fEBxpc0V4cGxpY2l0QXV0b0ZpbGxJbnZvY2F0aW9u"
    "XmtleWJvYXJkT3V0cHV0ViRjbGFzcwgIgAKADNIQFhcYXxARYWNjZXB0ZWRDYW5kaWRhdGWAC4AD3xAV"
    "GhscHR4fECAhIiMkJSYnKCkqKywtLi8wMDIzNDU2NzczETMRMzMREUAzXxAWc3VwcGxlbWVudGFsSXRl"
    "bVByZWZpeF8QEWNhbmRpZGF0ZVByb3BlcnR5XxATYXBwbGljYXRpb25CdW5kbGVJZF5hcHBsaWNhdGlv"
    "bktleVljYW5kaWRhdGVWc2xvdElEXxATY2FuZGlkYXRlQ29uZmlkZW5jZVVpbnB1dFpzb3VyY2VNYXNr"
    "XmN1cnNvck1vdmVtZW50XmN1c3RvbUluZm9UeXBlXxAcaXNTZWN1cmVDYW5kaWRhdGVEb3VibGVMaW5l"
    "c18QEWxlYXJuaW5nRmxhZ3NNYXNrXxAUcmVzcG9uc2VLaXRDYW5kaWRhdGVcdHlwaW5nRW5naW5lXxAT"
    "c2VjdXJlQ2FuZGlkYXRlSGFzaF8QEmV4dGVuc2lvbkNhbmRpZGF0ZV8QJ2lzT25lVGltZUNvZGVUaGF0"
    "UmVxdWlyZXNBdXRoZW50aWNhdGlvbl8QFHNlY3VyZUNhbmRpZGF0ZVdpZHRoXxAPaW5kZXhGb3JNZXRy"
    "aWNzgAYQAIAIgAiAB4AEgAoQA4AJEACABAiABAiABIAECAiABYAEIwAAAAAAAAAAVVN3aXBlUFNzd2nS"
    "R0hJSlokY2xhc3NuYW1lWCRjbGFzc2VzXxAZVElLZXlib2FyZENhbmRpZGF0ZVNpbmdsZaNLTE1fEBlU"
    "SUtleWJvYXJkQ2FuZGlkYXRlU2luZ2xlXxATVElLZXlib2FyZENhbmRpZGF0ZVhOU09iamVjdNJHSE9Q"
    "XxAQVElLZXlib2FyZE91dHB1dKJRTV8QEFRJS2V5Ym9hcmRPdXRwdXTSR0hTVF8QEVJUSVRleHRPcGVy"
    "YXRpb25zolVNXxARUlRJVGV4dE9wZXJhdGlvbnMACAARABoAJAApADIANwBKAE0AXABeAGwAcgB7AJUA"
    "tADDAMoAywDMAM4A0ADVAOkA6wDtARoBMwFHAV0BbAF2AX0BkwGZAaQBswHCAeEB9QIMAhkCLwJEAm4C"
    "hQKXApkCmwKdAp8CoQKjAqUCpwKpAqsCrQKuArACsQKzArUCtgK3ArkCuwLEAsoCywLPAtQC3wLoAwQD"
    "CAMkAzoDQwNIA1sDXgNxA3YDigONAAAAAAAAAgEAAAAAAAAAVgAAAAAAAAAAAAAAAAAAA6E="
)


@contextmanager
def receiver(binary, state, *options, nearby=False, default_network=False):
    network = []
    if nearby:
        network = ["--nearby"]
    elif not default_network:
        network = ["--ip", "127.0.0.1"]
    process = subprocess.Popen(
        [binary, "--dry-run", "--verbose", *network,
         "--name", "myRemote smoke test", "--state-dir", state, *options],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, encoding="utf-8",
    )
    output = Queue()

    def collect():
        for line in process.stdout:
            output.put(line.strip())
        output.put(None)

    def expect(pattern, timeout=10):
        deadline = monotonic() + timeout
        while True:
            try:
                line = output.get(timeout=max(0, deadline - monotonic()))
            except Empty as error:
                raise AssertionError(f"No output matching {pattern}") from error
            assert line is not None, f"Receiver exited before output matching {pattern}"
            if match := re.search(pattern, line):
                return match

    Thread(target=collect, daemon=True).start()
    try:
        pattern = r"^Nearby ports.*companion (\d+)" if nearby else r"^TCP ports.*companion (\d+)"
        match = expect(pattern)
        port = int(match[1])
        expect.ports = match.string
        expect.pid = process.pid
        yield port, expect
    finally:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise
        finally:
            process.stdout.close()


def protocol(port, credentials=None, host="127.0.0.1"):
    connection = CompanionConnection(asyncio.get_running_loop(), host, port)
    service = ManualService(None, Protocol.Companion, port, {}, credentials=credentials)
    return CompanionProtocol(connection, SRPAuthHandler(), service)


async def pair(port, pin, *, allowed):
    client = protocol(port)
    pairing = CompanionPairSetupProcedure(client, client.srp)
    try:
        await pairing.start_pairing()
        credentials = await pairing.finish_pairing("Pair-Setup", pin, "myRemote smoke test")
    except exceptions.AuthenticationError:
        assert not allowed, "Valid PIN was rejected"
        return None
    finally:
        client.stop()
    assert allowed, "Pair setup succeeded with an invalid PIN or closed pairing window"
    return str(credentials)


async def command(client, name, values, frame=FrameType.E_OPACK):
    return await client.exchange_opack(frame, {"_i": name, "_t": 2, "_c": values}, timeout=2.0)


def apple_integer(value):
    # pyatv exposes unsigned bits and the original field width. Apple
    # sign-extends the field, so an unsigned equality check can miss stalls.
    width = getattr(value, "size", None)
    if not width:
        return int(value)
    return int.from_bytes(value.to_bytes(width, "little"), "little", signed=True)


async def check_return_handshake(port, credentials):
    # A fresh connection after a working Remote closes. Only start the next
    # session if device info matches the request as decoded by Apple.
    for encoded in ("330310008000000000", "3203100080", "32a0bf0000", "310080", "318000"):
        client = protocol(port, credentials)
        try:
            await client.start()
            xid, _ = opack.unpack(bytes.fromhex(encoded))
            client._xid = xid
            reply = await command(client, "_systemInfo", {"_clFl": 128})
            assert apple_integer(reply["_x"]) == apple_integer(xid)
            assert apple_integer(reply["_c"]["_lP"]) == port
            client._xid = xid
            started = await command(
                client, "_sessionStart", {"_srvT": "com.apple.tvremoteservices", "_sid": 456}
            )
            assert apple_integer(started["_x"]) == apple_integer(xid)
            assert 0 < apple_integer(started["_c"]["_sid"]) <= 0xFFFFFFFF
            await command(client, "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
            await command(client, "TVRCSessionStop", {})
        finally:
            client.stop()


async def start_remote(client, name="myRemote smoke test"):
    reply = await client.exchange_opack(
        FrameType.E_OPACK,
        {
            "model": "_systemInfo",
            "_i": None,
            "_t": 2,
            "_c": {"model": "iPhone17,1", "name": "Test phone", "_clFl": 128},
        },
        timeout=2.0,
    )
    assert set(reply) == {"_t", "_x", "_c"}
    assert reply["_c"]["_stA"] == ["com.apple.tvremoteservices"]
    assert reply["_c"]["model"] == "AppleTV14,1"
    assert reply["_c"]["name"] == name
    assert reply["_c"]["_lP"] == client.connection.port
    device = reply["_c"]

    # Extra frames and keepalives can arrive after verification. Nonempty encrypted
    # frames consume a nonce even when their contents are unused by the Remote.
    client.connection.send(FrameType.NoOp, b"")
    client.connection.send(FrameType.SessionData, b"optional session data")
    client.connection.send(FrameType.E_OPACK, b"\xff")
    reply = await command(
        client, "_sessionStart", {"_srvT": "com.apple.tvremoteservices", "_sid": 456}
    )
    assert set(reply) == {"_t", "_x", "_c"}
    session_id = reply["_c"]["_sid"]
    assert 0 < session_id <= 0xFFFFFFFF
    return (device["_pubID"], device["_spID"], device.get("_mrID")), session_id


def touch_event(client, phase, **coordinates):
    client.send_opack(
        FrameType.E_OPACK,
        {
            "_i": "HIDTouch",
            "_t": 1,
            "_c": {"TouchPhase": phase, "TouchFinger": 1, **coordinates},
        },
    )


async def exercise_tv_remote(client, expect):
    start = await command(client, "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
    assert start["_c"]["ProtocolVersionKey"] == "1.2" and start["_rT"] == 0
    apps = await command(client, "FetchLaunchableApplicationsEvent", {})
    assert apps["_c"] == {"AppCountKey": 0, "AppInfos": {}} and apps["_rT"] == 2
    for name in ("_systemInfo", "SystemInfo"):
        assert "_rT" not in await command(client, name, {})
    for name in ("FetchAttentionState", "UnknownRequest", "FetchUpNextInfoEvent"):
        assert (await command(client, name, {}))["_rT"] == 0
    start_touch = await command(
        client, "HIDTouchStart", {"Width": 1000, "Height": 1000, "TouchFlags": 0}
    )
    assert start_touch["_c"]["Identifier"] == 1

    for phase, x, y in [(1, 350, 340), (2, 394, 355), (3, 433, 380)]:
        touch_event(client, phase, CoordinateX=x, CoordinateY=y)
    await command(client, "FetchAttentionState", {})
    # An earlier unauthorized input must not have produced any output.
    assert expect(r"^Received (.*)$")[1] == "pointer motion (44.0, 15.0)"
    assert expect(r"^Received (.*)$")[1] == "pointer motion (39.0, 25.0)"

    touch_event(client, 1, CoordinateX=120, CoordinateY=120)
    touch_event(client, 4)
    touch_event(client, 3, CoordinateX=120, CoordinateY=120)
    for state in [1, 2]:
        await command(client, "HIDCommand", {"HIDCommand": 5, "HIDButtonState": state})
    assert expect(r"^Received (.*)$")[1] == "button menu"

    touch_event(client, 1, CoordinateX=125, CoordinateY=120)
    touch_event(client, 3, CoordinateX=125, CoordinateY=120)
    await command(client, "HIDTouchStop", {})
    assert expect(r"^Received (.*)$")[1] == "click"
    await command(
        client, "MediaControlCommand", {"MediaControlCommand": 6, "MessageKeyVolume": 0.25}
    )
    volume = await command(client, "MediaControlCommand", {"MediaControlCommand": 5})
    assert volume["_c"]["MessageKeyVolume"] == 0.25 and volume["_rT"] == 0
    legacy = await command(client, "_mcc", {"_mcc": 5})
    assert legacy["_c"]["_vol"] == 0.25


async def exercise_scroll_strip(client, expect):
    await command(client, "HIDTouchStart", {"Width": 400, "Height": 500, "TouchFlags": 0})
    touch_event(client, 1, CoordinateX=360, CoordinateY=250)
    # Resting a finger in the strip must not start a right-click or drag.
    await asyncio.sleep(0.55)
    touch_event(client, 2, CoordinateX=356, CoordinateY=225)
    touch_event(client, 3, CoordinateX=357, CoordinateY=200)
    await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})

    # Starting just outside the strip keeps the swipe as pointer movement,
    # even after crossing the strip's boundary.
    touch_event(client, 1, CoordinateX=319, CoordinateY=200)
    touch_event(client, 2, CoordinateX=339, CoordinateY=245)
    touch_event(client, 3, CoordinateX=359, CoordinateY=270)

    # Renegotiating the surface restores the standard-size strip. Missing
    # lift coordinates must not repeat the last scroll delta.
    await command(client, "HIDTouchStart", {"Width": 1000, "Height": 1000, "TouchFlags": 0})
    touch_event(client, 1, CoordinateX=870, CoordinateY=500)
    touch_event(client, 2, CoordinateX=877, CoordinateY=530)
    touch_event(client, 3)
    touch_event(client, 1, CoordinateX=900, CoordinateY=500)
    touch_event(client, 4)
    touch_event(client, 2, CoordinateX=910, CoordinateY=550)

    # An initial wobble, a leftward swipe, then vertical motion back inside
    # the strip must move the mouse, with no lost distance or click on lift.
    touch_event(client, 1, CoordinateX=980, CoordinateY=500)
    touch_event(client, 2, CoordinateX=979, CoordinateY=508)
    touch_event(client, 2, CoordinateX=910, CoordinateY=515)
    touch_event(client, 2, CoordinateX=912, CoordinateY=595)
    touch_event(client, 3)
    # Diagonal motion favors the pointer. A committed scroll stays locked on exit.
    touch_event(client, 1, CoordinateX=990, CoordinateY=400)
    touch_event(client, 3, CoordinateX=960, CoordinateY=438)
    touch_event(client, 1, CoordinateX=920, CoordinateY=400)
    touch_event(client, 2, CoordinateX=924, CoordinateY=440)
    touch_event(client, 2, CoordinateX=210, CoordinateY=440)
    touch_event(client, 2, CoordinateX=724, CoordinateY=450)
    touch_event(client, 3, CoordinateX=724, CoordinateY=430)
    touch_event(client, 1, CoordinateX=980, CoordinateY=200)
    touch_event(client, 2, CoordinateX=979, CoordinateY=235)
    touch_event(client, 3, CoordinateX=905, CoordinateY=231)
    for hid in [15, 16]:
        await command(client, "HIDCommand", {"HIDCommand": hid, "HIDButtonState": 2})
    await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})

    for received in ("vertical scroll (-50.0)", "vertical scroll (-50.0)",
                     "pointer motion (20.0, 45.0)", "pointer motion (20.0, 25.0)",
                     "vertical scroll (30.0)", "pointer motion (-70.0, 15.0)",
                     "pointer motion (2.0, 80.0)", "pointer motion (-30.0, 38.0)",
                     "vertical scroll (40.0)", "vertical scroll (10.0)",
                     "vertical scroll (-20.0)", "vertical scroll (35.0)",
                     "vertical scroll (-4.0)", "button right"):
        assert expect(r"^Received (.*)$")[1] == received


class RemoteEvents:
    def __init__(self, client, *names):
        self.events = asyncio.Queue()
        self.names = set(names)
        client.listener = self

    def event_received(self, name, content):
        if name in self.names:
            self.events.put_nowait((name, content))

    async def expect(self, name):
        event, content = await asyncio.wait_for(self.events.get(), timeout=5)
        assert event == name, (event, content)
        return content


def keyboard_id(content):
    assert content["_tiV"] == 1
    archive = plistlib.loads(content["_tiD"])
    objects = archive["$objects"]
    top = archive["$top"]
    document = objects[top["documentState"].data]
    context = objects[document["docSt"].data]
    for key in ("contextBeforeInput", "contextAfterInput", "selectedText"):
        assert objects[context[key].data] == ""
    # Apple's RTIInputSystemDataPayload decodes the top-level UUID as raw
    # bytes. RTITextOperations wraps its target in an NSUUID object instead.
    identifier = objects[top["sessionUUID"].data]
    assert isinstance(identifier, bytes) and len(identifier) == 16
    return identifier


def keyboard_edit(client, payload):
    client.send_opack(
        FrameType.E_OPACK,
        {"_i": "_tiC", "_t": 1, "_c": {"_tiV": 1, "_tiD": payload}},
    )


async def exercise_two_phones(port, credentials, second_credentials, expect):
    first = protocol(port, credentials)
    second = protocol(port, second_credentials)
    try:
        await asyncio.gather(first.start(), second.start())
        (_, first_session), (_, second_session) = await asyncio.gather(
            start_remote(first), start_remote(second)
        )
        assert first_session != second_session
        first_events = RemoteEvents(first, "_tiStarted", "_tiStopped")
        second_events = RemoteEvents(second, "_tiStarted", "_tiStopped")
        for client in (first, second):
            assert (await command(client, "_tiStart", {}))["_c"] == {}

        # A dry-run click simulates an editable field getting focus.
        await command(second, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        expect(r"^Received click$")
        first_id = keyboard_id(await first_events.expect("_tiStarted"))
        second_id = keyboard_id(await second_events.expect("_tiStarted"))
        assert first_id != second_id
        assert keyboard_id((await command(second, "_tiStart", {}))["_c"]) == second_id

        keyboard_edit(first, SESSION_KEYBOARD_EDIT)
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 12 characters)"

        # Marks can arrive independently of the edit that commits the word.
        # A different phone's Space must not commit the first phone's word.
        keyboard_edit(first, MARKED_WORD)
        await command(first, "FetchAttentionState", {})
        keyboard_edit(second, get_rti_input_text_payload(second_id, " "))
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 1 characters)"
        keyboard_edit(first, get_rti_input_text_payload(first_id, " "))
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 6 characters)"

        keyboard_edit(first, MARKED_WORD)
        keyboard_edit(first, COMMIT_WITH_SPACE)
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 6 characters)"

        keyboard_edit(first, STYLED_WORD)
        keyboard_edit(first, UNMARK_WORD)
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 5 characters)"

        keyboard_edit(first, ACCEPTED_WORD)
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 5 characters)"

        # Selecting a prediction can carry the word in acceptedCandidate
        # and only a space in the explicit insertion.
        prediction = plistlib.loads(ACCEPTED_WORD)
        objects = prediction["$objects"]
        operation = objects[prediction["$top"]["textOperations"].data]
        output = objects[operation["keyboardOutput"].data]
        candidate = objects[output["acceptedCandidate"].data]
        objects[candidate["input"].data] = "hel"
        objects[candidate["candidate"].data] = "hello"
        output["insertionText"] = plistlib.UID(len(objects))
        objects.append(" ")
        keyboard_edit(first, plistlib.dumps(prediction, fmt=plistlib.FMT_BINARY))
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 6 characters)"

        # An explicit insertion already carries the edit for this candidate.
        objects[output["insertionText"].data] = "hello "
        keyboard_edit(first, plistlib.dumps(prediction, fmt=plistlib.FMT_BINARY))
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 6 characters)"

        keyboard_edit(first, b"not a plist")
        keyboard_edit(first, get_rti_input_text_payload(second_id, "wrong session"))
        invalid_target = plistlib.loads(get_rti_input_text_payload(first_id, "invalid target"))
        invalid_target["$objects"][invalid_target["$top"]["textOperations"].data][
            "targetSessionUUID"
        ] = plistlib.UID(250)
        keyboard_edit(first, plistlib.dumps(invalid_target, fmt=plistlib.FMT_BINARY))
        # An assertion for another phone's UUID must not clear this field.
        keyboard_edit(first, get_rti_clear_text_payload(second_id))
        clear = plistlib.loads(get_rti_clear_text_payload(first_id))
        objects = clear["$objects"]
        operations = objects[clear["$top"]["textOperations"].data]
        assertion = operations["textToAssert"].data
        objects[assertion] = "existing text"
        keyboard_edit(first, plistlib.dumps(clear, fmt=plistlib.FMT_BINARY))
        keyboard_edit(first, MARKED_WORD)
        keyboard_edit(first, get_rti_clear_text_payload(first_id))
        keyboard_edit(first, get_rti_input_text_payload(first_id, " "))
        keyboard_edit(first, get_rti_input_text_payload(first_id, "é🙂"))
        await command(first, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard clear"
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 1 characters)"
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 2 characters)"

        # Apple's targetless version-one format uses the armed field scope.
        objects[assertion] = ""
        del operations["targetSessionUUID"]
        keyboard_edit(first, plistlib.dumps(clear, fmt=plistlib.FMT_BINARY))
        await command(first, "FetchAttentionState", {})
        expect(r"^Received keyboard clear$")

        payload = plistlib.loads(get_rti_input_text_payload(second_id, ""))
        operations = payload["$objects"][payload["$top"]["textOperations"].data]
        keyboard_output = payload["$objects"][operations["keyboardOutput"].data]
        keyboard_output["deletionCount"] = 1
        keyboard_edit(second, plistlib.dumps(payload, fmt=plistlib.FMT_BINARY))
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (1 backspaces, 0 deletes, 0 characters)"

        # A completed swipe can arrive as a whole word, followed by a
        # correction that removes the old word and inserts the replacement.
        keyboard_edit(second, get_rti_input_text_payload(second_id, "swpie "))
        payload = plistlib.loads(get_rti_input_text_payload(second_id, "swipe "))
        operations = payload["$objects"][payload["$top"]["textOperations"].data]
        keyboard_output = payload["$objects"][operations["keyboardOutput"].data]
        keyboard_output["deletionCount"] = len("swpie ")
        keyboard_edit(second, plistlib.dumps(payload, fmt=plistlib.FMT_BINARY))
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 6 characters)"
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (6 backspaces, 0 deletes, 6 characters)"

        # Native keyboard edits can commit text through a named output field
        # and leave their default deletion count as a nil archive reference.
        keyboard_output["deletionCount"] = plistlib.UID(0)
        keyboard_output["textToCommit"] = keyboard_output.pop("insertionText")
        await command(second, "_tiC", {
            "_tiD": plistlib.dumps(payload, fmt=plistlib.FMT_BINARY),
        })
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 6 characters)"

        # A wrapped archive can carry the field UUID alongside the operations
        # and an NSDictionary with a boxed deletion count and attributed commit.
        wrapper = len(payload["$objects"])
        payload["$objects"].append({
            "textOperations": payload["$top"]["textOperations"],
            "sessionUUID": operations.pop("targetSessionUUID"),
        })
        payload["$top"] = {"inputOperation": plistlib.UID(wrapper)}
        text_value = keyboard_output["textToCommit"]
        box = len(payload["$objects"])
        payload["$objects"].extend([{"NS.intval": 6}, {"NSString": text_value}])
        keyboard_output.clear()
        keyboard_output.update({
            "NS.keys": ["deletionCount", "textToCommit"],
            "NS.objects": [plistlib.UID(box), plistlib.UID(box + 1)],
        })
        await command(second, "_tiC", {
            "_tiV": 2,
            "_tiD": plistlib.dumps(payload, fmt=plistlib.FMT_BINARY),
        })
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (6 backspaces, 0 deletes, 6 characters)"

        await command(first, "_sessionStop", {"_sid": (first_session << 32) | 456})
        await first_events.expect("_tiStopped")
        keyboard_edit(first, get_rti_input_text_payload(first_id, "closed"))
        await command(first, "FetchAttentionState", {})
        first.stop()

        keyboard_edit(second, get_rti_input_text_payload(second_id, "still connected"))
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 15 characters)"
        keyboard_edit(second, MARKED_WORD)
        await command(second, "FetchAttentionState", {})
        await asyncio.sleep(0.55)
        await command(second, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        expect(r"^Received click$")
        await second_events.expect("_tiStopped")
        replacement_id = keyboard_id(await second_events.expect("_tiStarted"))
        assert replacement_id != second_id
        # An edit without a UUID must never carry over into the new field.
        keyboard_edit(second, SESSION_KEYBOARD_EDIT)
        keyboard_edit(second, plistlib.dumps(clear, fmt=plistlib.FMT_BINARY))
        keyboard_edit(second, get_rti_clear_text_payload(second_id))
        keyboard_edit(second, get_rti_input_text_payload(second_id, "old focus"))
        keyboard_edit(second, get_rti_input_text_payload(replacement_id, "new focus"))
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 9 characters)"
        keyboard_edit(second, get_rti_input_text_payload(replacement_id, " "))
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 1 characters)"
        # A fresh subscription binds edits to this new field.
        assert keyboard_id((await command(second, "_tiStart", {}))["_c"]) == replacement_id
        keyboard_edit(second, SESSION_KEYBOARD_EDIT)
        await command(second, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 12 characters)"
        await command(second, "HIDCommand", {"HIDCommand": 5, "HIDButtonState": 2})
        expect(r"^Received button menu$")
        await second_events.expect("_tiStopped")
        keyboard_edit(second, get_rti_input_text_payload(replacement_id, "no focus"))
        await command(second, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"
    finally:
        first.stop()
        second.stop()


async def exercise_overlapping_start(port, credentials, expect):
    # The phone can reopen Remote on a socket verified before a second socket
    # opened. The previous UI does not always send a stop first.
    standby = protocol(port, credentials)
    foreground = protocol(port, credentials)
    try:
        await standby.start()
        standby._xid |= 0x80000000
        await command(standby, "_systemInfo", {"_clFl": 128})
        await foreground.start()
        await start_remote(foreground)
        await command(standby, "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
        await command(standby, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        expect(r"^Received button right$")
    finally:
        standby.stop()
        foreground.stop()


async def exercise_late_input(port, credentials, expect):
    # A parked socket may deliver tail events after its UI closes. An ACK
    # alone does not prove which socket actually delivered the next input.
    a, b = protocol(port, credentials), protocol(port, credentials)
    try:
        await a.start()
        await b.start()
        for name, payload in [
            ("HIDTouch", {"TouchPhase": 4}),
            ("HIDTouch", {"TouchPhase": 2, "CoordinateX": 330, "CoordinateY": 400}),
            ("HIDTouch", {"TouchPhase": 3}),
            ("_hidT", {"_tPh": 4, "_cx": 100, "_cy": 100}),
            ("HIDTouch", {"TouchPhase": 1, "CoordinateX": 9000, "CoordinateY": 0}),
            ("HIDCommand", {"HIDCommand": 4, "HIDButtonState": 1}),
            ("_hidC", {"_hidC": 65535, "_hBtS": 2}),
            ("HIDCommand", {"HIDCommand": 13, "HIDButtonState": 2}),
        ]:
            await command(a, "TVRCSessionStart", {})
            await command(a, "TVRCSessionStop", {})
            await command(a, name, payload)
            # A paired phone can resume with input alone. A late press on
            # the old socket must not take control back once B is active.
            await command(b, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
            await command(a, "HIDCommand", {"HIDCommand": 1, "HIDButtonState": 2})
            assert expect(r"^Received (.*)$")[1] == "button right", (name, payload)
            await command(b, "TVRCSessionStop", {})
        touch_event(b, 1, CoordinateX=300, CoordinateY=300)
        touch_event(b, 2, CoordinateX=400, CoordinateY=325)
        await command(b, "HIDTouch", {"TouchPhase": 3})
        assert expect(r"^Received (.*)$")[1] == "pointer motion (100.0, 25.0)"
    finally:
        a.stop()
        b.stop()


async def exercise_session_replacement(port, credentials, expect):
    client = protocol(port, credentials)
    try:
        await client.start()
        for sid in (11, 12):
            reply = await command(client, "_sessionStart", {"_sid": sid})
            if sid == 11:
                touch_event(client, 1, CoordinateX=200, CoordinateY=200)
        server_sid = reply["_c"]["_sid"]
        await command(client, "_sessionStop", {"_sid": (server_sid << 32) | 11})
        await asyncio.sleep(0.6)  # The old hold must not turn into a right-click.
        await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"
        touch_event(client, 1, CoordinateX=200, CoordinateY=200)
        await command(client, "_sessionStart", {"_sid": 12})  # retransmission
        await command(client, "_sessionStart", {})  # no new ID to replace 12
        for stale in [
            {"_sid": (server_sid << 32) | 11},
            {"_sid": ((server_sid ^ 0x40000000 or 1) << 32) | 12},
            {"_srvT": "unrelated.service", "_sid": (server_sid << 32) | 12},
        ]:
            assert "_rT" not in await command(client, "_sessionStop", stale)
        await command(client, "HIDTouch", {
            "TouchPhase": 2, "CoordinateX": 280, "CoordinateY": 250,
        })
        await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "pointer motion (80.0, 50.0)"
        assert expect(r"^Received (.*)$")[1] == "button right"
        await command(client, "_sessionStop", {"_sid": (server_sid << 32) | 12})
        await command(client, "TVRCSessionStart", {})  # no outer client ID
        touch_event(client, 1, CoordinateX=200, CoordinateY=200)
        foreign = ((server_sid ^ 0x40000000 or 1) << 32) | 12
        await command(client, "_sessionStop", {"_sid": foreign})
        await command(client, "HIDTouch", {
            "TouchPhase": 2, "CoordinateX": 280, "CoordinateY": 250,
        })
        await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "pointer motion (80.0, 50.0)"
        assert expect(r"^Received (.*)$")[1] == "button right"
    finally:
        client.stop()


async def exercise_keyboard_replacement(port, credentials, expect):
    client = protocol(port, credentials)
    try:
        await client.start()
        await command(client, "_sessionStart", {"_sid": 101})
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        expect(r"^Received click$")
        events = RemoteEvents(client, "_tiStarted", "_tiStopped")
        first = (await command(client, "_tiStart", {}))["_c"]
        field = keyboard_id(first or await events.expect("_tiStarted"))
        await command(client, "_sessionStart", {"_sid": 101})  # retransmission
        assert keyboard_id((await command(client, "_tiStart", {}))["_c"]) == field
        keyboard_edit(client, MARKED_WORD)
        await command(client, "_sessionStart", {"_sid": 102})
        keyboard_edit(client, get_rti_input_text_payload(field, " "))
        keyboard_edit(client, SESSION_KEYBOARD_EDIT)
        await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"
        await events.expect("_tiStopped")
        fresh = keyboard_id(await events.expect("_tiStarted"))
        assert fresh != field
        keyboard_edit(client, get_rti_input_text_payload(fresh, "new"))
        await command(client, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 3 characters)"
    finally:
        client.stop()


async def exercise_drag_handover(port, credentials, expect):
    old, new = protocol(port, credentials), protocol(port, credentials)
    try:
        await old.start()
        await new.start()
        await command(old, "TVRCSessionStart", {})
        for phase in (1, 3, 1):
            touch_event(old, phase, CoordinateX=200, CoordinateY=200)
        await command(old, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "click"
        assert expect(r"^Received (.*)$")[1] == "drag start"

        # Stall midway through a valid encrypted frame. The new UI must
        # release the old drag without waiting for the frame deadline.
        with patch.object(old.connection, "transport", BytesIO()) as buffer:
            old.connection.send(FrameType.SessionData, b"fragmented")
            frame = buffer.getvalue()
        old.connection.transport.write(frame[:6])
        await asyncio.sleep(0.05)
        await command(new, "TVRCSessionStart", {})
        assert expect(r"^Received (.*)$", timeout=1)[1] == "drag end"
        await command(new, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"

        # Both connections must still have the correct transport counters.
        old.connection.transport.write(frame[6:])
        await command(old, "TVRCSessionStart", {})
        await command(old, "HIDCommand", {"HIDCommand": 1, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button up"
    finally:
        old.stop()
        new.stop()


async def exercise_interrupted_frames(port, credentials):
    # Exercise the actual verified transport. A partial header must not
    # inherit the idle connection lifetime. A fragmented NoOp is still valid.
    clients = [protocol(port, credentials) for _ in range(4)]
    try:
        for client in clients:
            await client.start()
        for n, client in enumerate(clients[:3], 1):
            client.connection.transport.write(b"\x01\x00\x00"[:n])
        healthy = clients[-1]
        healthy.connection.transport.write(b"\x01\x00")
        await asyncio.sleep(0.05)
        healthy.connection.transport.write(b"\x00\x00")
        await command(healthy, "FetchAttentionState", {})

        async def closed():
            while any(c.connection.connected for c in clients[:3]):
                await asyncio.sleep(0.05)

        await asyncio.wait_for(closed(), 7)
        await command(healthy, "FetchAttentionState", {})
    finally:
        for client in clients:
            client.stop()


async def exercise_background_return(port, credentials, expect):
    # Alternate two previously active transports without another Pair Verify.
    # Test the abrupt background case as well as an explicit TVRC close.
    a, b = protocol(port, credentials), protocol(port, credentials)
    extras = []
    try:
        await a.start()
        await start_remote(a)
        await command(a, "TVRCSessionStop", {})
        await b.start()
        await start_remote(b)
        await command(b, "TVRCSessionStop", {})
        for client, stale in [(a, b), (b, a), (a, b)]:
            assert client.connection.connected
            await command(client, "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
            await command(stale, "HIDCommand", {"HIDCommand": 1, "HIDButtonState": 2})
            await command(stale, "TVRCSessionStop", {})
            await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
            assert expect(r"^Received (.*)$")[1] == "button right"

        # New preflights cannot exhaust the listener or evict active input.
        for n in range(6):
            standby = protocol(port, credentials)
            extras.append(standby)
            await standby.start()
            standby._xid = 100 + n
            await command(standby, "_systemInfo", {"_clFl": 128})
        async def oldest_retired():
            while b.connection.connected or extras[0].connection.connected:
                await asyncio.sleep(0.01)
        await asyncio.wait_for(oldest_retired(), 2)
        await command(a, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"
        await command(extras[-1], "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
        await command(extras[-1], "HIDCommand", {"HIDCommand": 1, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button up"
    finally:
        for client in [a, b, *extras]:
            client.stop()


async def exercise_prewarmed_connection(port, credentials, expect):
    standby = protocol(port, credentials)
    foreground = protocol(port, credentials)
    idle = []
    try:
        await standby.start()
        standby._xid |= 0x80000000
        await command(standby, "_systemInfo", {"_clFl": 128})
        await foreground.start()
        identity = await start_remote(foreground)
        await command(foreground, "_interest", {"_regEvents": ["SystemStatus"]})
        await command(foreground, "TVRCSessionStop", {})

        # A phone can promote an older, preverified socket after closing a newer UI.
        assert await start_remote(standby) == identity
        await command(standby, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        expect(r"^Received button right$")

        # Speculative opens must leave both the live remote and a fresh login usable.
        for _ in range(32):
            _, writer = await asyncio.open_connection("127.0.0.1", port)
            idle.append(writer)
        await command(standby, "FetchAttentionState", {})
        replacement = protocol(port, credentials)
        try:
            await asyncio.wait_for(replacement.start(), 2)
            assert await start_remote(replacement) == identity
            await command(replacement, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
            expect(r"^Received button right$")
        finally:
            replacement.stop()
    finally:
        for writer in idle:
            writer.close()
        standby.stop()
        foreground.stop()


async def exercise_reconnect(port, credentials, second_credentials, expect):
    original = protocol(port, credentials)
    replacement = protocol(port, credentials)
    other = protocol(port, second_credentials)
    try:
        await original.start()
        await other.start()
        _, original_id = await start_remote(original)
        await start_remote(other)
        events = RemoteEvents(original, "_tiStarted", "_tiStopped")
        await command(original, "_tiStart", {})
        await command(original, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        expect(r"^Received click$")
        field = keyboard_id(await events.expect("_tiStarted"))

        await replacement.start()
        await command(replacement, "_systemInfo", {"_clFl": 128}, FrameType.P_OPACK)
        assert original.connection.connected
        # A second socket with the same pairing has no implicit field binding.
        keyboard_edit(replacement, SESSION_KEYBOARD_EDIT)
        await command(replacement, "_tiC", {
            "_tiV": 1,
            "_tiD": get_rti_input_text_payload(field, "alternate connection"),
        }, FrameType.P_OPACK)
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 20 characters)"

        _, replacement_id = await start_remote(replacement)
        assert original_id == replacement_id

        # A handoff retires the input state without closing the encrypted
        # channel. A delayed input must not take focus back from replacement.
        assert original.connection.connected and other.connection.connected
        await command(original, "HIDCommand", {"HIDCommand": 1, "HIDButtonState": 2})
        await command(replacement, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"

        # A replaced socket's field must no longer accept edits.
        keyboard_edit(replacement, get_rti_input_text_payload(field, "expired"))
        replacement_events = RemoteEvents(replacement, "_tiStarted", "_tiStopped")
        focus = (await command(replacement, "_tiStart", {}))["_c"]
        new_field = keyboard_id(focus or await replacement_events.expect("_tiStarted"))
        assert new_field != field
        keyboard_edit(replacement, get_rti_input_text_payload(new_field, "reconnected"))
        await command(replacement, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 11 characters)"

        await command(replacement, "TVRCSessionStop", {})
        await replacement_events.expect("_tiStopped")
        await command(replacement, "TVRCSessionStart", {"ProtocolVersionKey": "1.2"})
        reopened_field = keyboard_id(await replacement_events.expect("_tiStarted"))
        assert reopened_field != new_field
        keyboard_edit(replacement, get_rti_input_text_payload(reopened_field, "warm reopen"))
        await command(replacement, "FetchAttentionState", {})
        assert expect(r"^Received (.*)$")[1] == "keyboard edit (0 backspaces, 0 deletes, 11 characters)"
        await command(other, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        expect(r"^Received button right$")
    finally:
        original.stop()
        replacement.stop()
        other.stop()


async def exercise_gestures(port, credentials, second_credentials, expect):
    client = protocol(port, credentials)
    other = protocol(port, second_credentials)

    def touch(phase, x=120, y=120):
        touch_event(client, phase, CoordinateX=x, CoordinateY=y)

    def tap():
        touch(1)
        touch(3)

    async def flush_input():
        await command(client, "FetchAttentionState", {})

    try:
        await asyncio.gather(client.start(), other.start())
        await start_remote(client)
        await start_remote(other)

        # Some versions send HID Select as well as the touch sequence.
        for _ in range(3):
            tap()
            await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "click"
        assert expect(r"^Received (.*)$")[1] == "double-click"
        assert expect(r"^Received (.*)$")[1] == "triple-click"

        # Button-only layouts still emit a native multi-click sequence.
        for _ in range(3):
            for state in (1, 2):
                await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": state})
        assert expect(r"^Received (.*)$")[1] == "click"
        assert expect(r"^Received (.*)$")[1] == "double-click"
        assert expect(r"^Received (.*)$")[1] == "triple-click"

        touch_event(client, 1, CoordinateX=120, CoordinateY=120, Nanoseconds=1_000_000_000)
        touch_event(client, 3, Nanoseconds=1_050_000_000)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "click"
        # Arrival times may be delayed or batched on Wi-Fi. Phone timestamps
        # still put these taps inside the double-click interval.
        await asyncio.sleep(0.55)
        touch_event(client, 1, CoordinateX=120, CoordinateY=120, Nanoseconds=1_300_000_000)
        touch_event(client, 3, Nanoseconds=1_350_000_000)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "double-click"

        await asyncio.sleep(0.55)
        touch(1)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "right-click"
        touch(3)
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})

        # A hold remains eligible with small drift and a continuous stream
        # of updates. Phone timestamps make the sequence deterministic.
        touch_event(client, 1, CoordinateX=120, CoordinateY=120, Nanoseconds=2_000_000_000)
        touch_event(client, 2, CoordinateX=150, CoordinateY=120, Nanoseconds=2_250_000_000)
        touch_event(client, 5, CoordinateX=150, CoordinateY=120, Nanoseconds=2_550_000_000)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "pointer motion (30.0, 0.0)"
        assert expect(r"^Received (.*)$")[1] == "right-click"
        touch(3, x=150)
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})

        # Some layouts send a held Select without starting a touch stream.
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 1})
        assert expect(r"^Received (.*)$")[1] == "right-click"
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})

        tap()
        touch(1)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "click"
        assert expect(r"^Received (.*)$")[1] == "drag start"
        touch(2, x=162, y=135)
        touch(3, x=162, y=135)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "drag motion (42.0, 15.0)"
        expect(r"^Received drag end$")

        # Movement during the second hold stays on its target until the
        # button goes down. Both deltas then become drag motion.
        tap()
        touch_event(client, 1, CoordinateX=120, CoordinateY=120, Nanoseconds=3_000_000_000)
        touch_event(client, 2, CoordinateX=151, CoordinateY=120, Nanoseconds=3_060_000_000)
        touch_event(client, 2, CoordinateX=162, CoordinateY=135, Nanoseconds=3_190_000_000)
        touch_event(client, 3, Nanoseconds=3_240_000_000)
        await flush_input()
        for received in ("click", "drag start", "drag motion (31.0, 0.0)",
                         "drag motion (11.0, 15.0)", "drag end"):
            assert expect(r"^Received (.*)$")[1] == received

        # A quick, larger swipe after a tap still produces ordinary motion.
        tap()
        touch_event(client, 1, CoordinateX=120, CoordinateY=120, Nanoseconds=4_000_000_000)
        touch_event(client, 2, CoordinateX=151, CoordinateY=120, Nanoseconds=4_040_000_000)
        touch_event(client, 2, CoordinateX=195, CoordinateY=120, Nanoseconds=4_080_000_000)
        touch_event(client, 3, Nanoseconds=4_110_000_000)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "click"
        assert expect(r"^Received (.*)$")[1] == "pointer motion (75.0, 0.0)"

        # A held Select can start the drag before touch coordinates arrive.
        tap()
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 1})
        assert expect(r"^Received (.*)$")[1] == "click"
        assert expect(r"^Received (.*)$")[1] == "drag start"
        touch(1)
        touch(2, x=162, y=135)
        await command(client, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        touch(2, x=175, y=135)
        touch(3, x=175, y=135)
        await flush_input()
        for received in ("drag motion (42.0, 15.0)", "drag motion (13.0, 0.0)", "drag end"):
            assert expect(r"^Received (.*)$")[1] == received

        tap()
        touch(1)
        await flush_input()
        assert expect(r"^Received (.*)$")[1] == "click"
        expect(r"^Received drag start$")
        client.stop()
        await command(other, "FetchAttentionState", {})
        expect(r"^Received drag end$")
        await command(other, "HIDCommand", {"HIDCommand": 6, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "click"
        for code, button in [(14, "play_pause"), (7, "home"), (5, "menu")]:
            await command(other, "HIDCommand", {"HIDCommand": code, "HIDButtonState": 2})
            assert expect(r"^Received (.*)$")[1] == f"button {button}"
    finally:
        client.stop()
        other.stop()


async def exercise_media(port, credentials, expect):
    client = protocol(port, credentials)

    def now_playing_values(content):
        archive = plistlib.loads(content["NowPlayingInfoKey"])
        assert archive["$archiver"] == "NSKeyedArchiver"
        objects = archive["$objects"]
        info = objects[archive["$top"]["root"].data]
        assert objects[info["$class"].data]["$classname"] == "TVRCNowPlayingInfo"
        values = {key: objects[info[key].data] for key in
                  ("playerIdentifier", "playbackRate", "hasValidCaptionOptions", "captionsEnabled")}
        metadata = objects[info["metadata"].data]
        if isinstance(metadata, dict):
            values["duration"] = objects[metadata["duration"].data]
        return values

    try:
        await client.start()
        await start_remote(client)
        events = RemoteEvents(client, "MediaControlStatus", "_iMC", "NowPlayingInfo", "SupportedActions")

        async def check_compatibility():
            # On connect iOS can subscribe, send one-way fetches and also
            # request the first page before the Mac detects any player.
            await command(client, "_interest", {"_regEvents": ["SupportedActions"]})
            client.send_opack(FrameType.E_OPACK, {"_i": "FetchSupportedActionsEvent", "_t": 1, "_c": {}})
            for name, params in [
                ("FetchSupportedActionsEvent", {}),
                ("FetchUpNextInfoEvent", {"PaginationTokenKey": None}),
                ("FetchUpNextInfoEvent", {"PaginationTokenKey": "next"}),
                ("PlayMediaEvent", {"IdentifierKey": "myremote.library", "KindKey": 1}),
            ]:
                assert (await command(client, name, params))["_c"] == {}
            reply = await command(client, "MediaControlCommand", {"MediaControlCommand": 12})
            assert reply["_c"] == {"_cse": False}
            # The query response is a barrier for any unsolicited events.
            assert events.events.empty(), await events.events.get()

        await check_compatibility()

        async def state(flags, expected_player, caption_options, captions_enabled):
            assert (await events.expect("MediaControlStatus"))["MediaControlFlags"] == flags
            assert (await events.expect("_iMC"))["_mcF"] == flags
            info = now_playing_values(await events.expect("NowPlayingInfo"))
            assert info["playerIdentifier"] == expected_player
            assert info["hasValidCaptionOptions"] == caption_options
            assert info["captionsEnabled"] == captions_enabled
            return info

        assert (await command(client, "FetchMediaControlStatus", {}))["_c"]["MediaControlFlags"] == 0x0100
        await command(client, "_mcc", {"_mcc": 7, "_skpS": 10.0})
        await command(client, "HIDCommand", {"HIDCommand": 14, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button play_pause"
        media = await state(0x0733, "myRemote.YouTube", True, False)
        assert media["playbackRate"] == 1.0 and media["duration"] == 600
        await check_compatibility()
        await command(client, "_mcc", {"_mcc": 3})

        await command(client, "_mcc", {"_mcc": 7, "_skpS": float("inf")})
        await command(client, "_mcc", {"_mcc": 7, "_skpS": 0.0})
        await command(client, "_mcc", {"_mcc": 7, "_skpS": 10.0})
        await command(client, "MediaControlCommand",
                      {"MediaControlCommand": 7, "MessageKeySkipSeconds": -10.0})
        assert expect(r"^Received (.*)$")[1] == "playback YouTube SkipForward"
        assert expect(r"^Received (.*)$")[1] == "playback YouTube SkipBackward"
        await command(client, "ToggleCaptions", {})
        assert expect(r"^Received (.*)$")[1] == "playback YouTube ToggleCaptions"
        await state(0x0733, "myRemote.YouTube", True, True)
        assert (await command(client, "_mcc", {"_mcc": 12}))["_c"]["_cse"] is True

        await command(client, "FetchCurrentNowPlayingInfoEvent", {})
        await state(0x0733, "myRemote.YouTube", True, True)
        await command(client, "HIDCommand", {"HIDCommand": 7, "HIDButtonState": 2})
        expect(r"^Received button home$")
        await state(0x0733, "myRemote.Jellyfin", False, "$null")
        await check_compatibility()
        await command(client, "HIDCommand", {"HIDCommand": 17, "HIDButtonState": 1})
        await command(client, "HIDCommand", {"HIDCommand": 17, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin OpenLibrary"
        await command(client, "MediaControlCommand", {"MediaControlCommand": 13, "MediaCaptionSetting": 4})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin ToggleCaptions"
        await command(client, "MediaControlCommand", {"MediaControlCommand": 3})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin SkipIntro"
        # Local-only changes must not send media updates. Request a snapshot
        # to confirm the stable flags and archive after the next player poll.
        await asyncio.sleep(1.2)
        await check_compatibility()
        await command(client, "FetchCurrentNowPlayingInfoEvent", {})
        await state(0x0733, "myRemote.Jellyfin", False, "$null")
        await command(client, "_mcc", {"_mcc": 7, "_skpS": -10.0})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin SkipBackward"

        await command(client, "HIDCommand", {"HIDCommand": 5, "HIDButtonState": 2})
        expect(r"^Received button menu$")
        assert (await command(client, "FetchMediaControlStatus", {}))["_c"]["MediaControlFlags"] == 0x0733
        await command(client, "_mcc", {"_mcc": 7, "_skpS": float("inf")})
        await command(client, "_mcc", {"_mcc": 7, "_skpS": 10.0})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin SkipForward"
        await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
        assert expect(r"^Received (.*)$")[1] == "button right"
    finally:
        client.stop()


async def exercise_optional_controls(port, credentials, expect):
    client = protocol(port, credentials)
    try:
        await client.start()
        await start_remote(client)
        events = RemoteEvents(client, "SupportedActions", "MediaControlStatus", "_iMC", "NowPlayingInfo")

        async def snapshot(flags, captions, enabled=False):
            assert (await events.expect("MediaControlStatus"))["MediaControlFlags"] == flags
            assert (await events.expect("_iMC"))["_mcF"] == flags
            info = plistlib.loads((await events.expect("NowPlayingInfo"))["NowPlayingInfoKey"])
            objects = info["$objects"]
            root = objects[info["$top"]["root"].data]
            assert objects[root["hasValidCaptionOptions"].data] == captions
            if captions:
                assert objects[root["captionsEnabled"].data] is enabled

        async def check_safe_start():
            await command(client, "_interest", {"_regEvents": ["SupportedActions"]})
            assert (await command(client, "FetchSupportedActionsEvent", {}))["_c"] == {}
            assert (await command(client, "FetchUpNextInfoEvent", {"PaginationTokenKey": None}))["_c"] == {}
            assert events.events.empty(), await events.events.get()

        await check_safe_start()
        await command(client, "HIDCommand", {"HIDCommand": 7, "HIDButtonState": 2})
        expect(r"^Received button home$")
        assert (await events.expect("SupportedActions"))["GuideSupportedKey"] is True
        await snapshot(0x0737, True)
        await command(client, "ToggleCaptions", {"CaptionsEnabled": True})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin SetCaptions(true)"
        await snapshot(0x0737, True, True)
        await command(client, "ToggleCaptions", {"CaptionsEnabled": True})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin SetCaptions(true)"
        await command(client, "MediaControlCommand", {"MediaControlCommand": 13, "MediaCaptionSetting": 4})
        assert expect(r"^Received (.*)$")[1] == "playback Jellyfin ToggleCaptions"
        await snapshot(0x0737, True)
        assert (await command(client, "FetchUpNextInfoEvent", {}))["_c"] == {}
        await command(client, "MediaControlCommand", {"MediaControlCommand": 3})
        expect(r"^Received playback Jellyfin SkipIntro$")
        await snapshot(0x0733, True)

        # A clean stop keeps preferences, but the same open player must
        # advertise just the old controls when this socket is reused.
        await command(client, "TVRCSessionStop", {})
        await start_remote(client)
        await snapshot(0x0733, False)
        await check_safe_start()
        await command(client, "HIDTouchStart", {"Width": 400, "Height": 500})
        touch_event(client, 1, CoordinateX=300, CoordinateY=200)
        touch_event(client, 2, CoordinateX=300, CoordinateY=202)
        touch_event(client, 2, CoordinateX=302, CoordinateY=230)
        touch_event(client, 2, CoordinateX=300, CoordinateY=210)
        touch_event(client, 3)
        await command(client, "FetchAttentionState", {})
        expect(r"^Received vertical scroll \(60.0\)$")
        expect(r"^Received vertical scroll \(-40.0\)$")
        assert (await events.expect("SupportedActions"))["GuideSupportedKey"] is True
        await snapshot(0x0733, True)
    finally:
        # Simulate an unexpected disconnect immediately after new controls.
        client.stop()

    await asyncio.sleep(0.2)
    client = protocol(port, credentials)
    try:
        await client.start()
        await start_remote(client)
        events = RemoteEvents(client, "SupportedActions", "MediaControlStatus", "_iMC", "NowPlayingInfo")
        await snapshot(0x0733, False)
        await check_safe_start()
        await command(client, "HIDCommand", {"HIDCommand": 7, "HIDButtonState": 2})
        expect(r"^Received button home$")
        await asyncio.sleep(1.2)
        await command(client, "FetchCurrentNowPlayingInfoEvent", {})
        await snapshot(0x0733, False)
        await check_safe_start()
    finally:
        client.stop()


async def discovery_probes(port_line, device):
    media, airplay = map(int, re.search(r"discovery (\d+).*AirPlay discovery (\d+)", port_line).groups())
    reader, writer = await asyncio.open_connection("127.0.0.1", media)
    try:
        request = messages.device_information(InfoSettings(), "test-phone")
        request.identifier = "probe-1"
        data = request.SerializeToString()
        writer.write(write_variant(len(data)) + data)
        await writer.drain()
        size = 0
        for shift in range(0, 21, 7):
            byte = (await reader.readexactly(1))[0]
            size |= (byte & 127) << shift
            if byte < 128:
                break
        assert 0 < size <= 65536
        reply = protobuf.ProtocolMessage.FromString(await reader.readexactly(size))
        assert reply.identifier == request.identifier and not reply.errorCode
        assert reply.type == protobuf.DEVICE_INFO_MESSAGE
        info = protobuf.extract_inner(reply)
        assert info.uniqueIdentifier == device[1] and info.name == "myRemote smoke test"
    finally:
        writer.close()
    reader, writer = await asyncio.open_connection("127.0.0.1", airplay)
    try:
        writer.write(b"GET /info RTSP/1.0\r\nCSeq: 9\r\n\r\n")
        await writer.drain()
        headers = await reader.readuntil(b"\r\n\r\n")
        assert headers.startswith(b"RTSP/1.0 200 OK\r\nCSeq: 9\r\n")
        size = int(re.search(rb"Content-Length: (\d+)", headers)[1])
        details = plistlib.loads(await reader.readexactly(size))
        assert details["deviceID"] == device[0] and details["pi"] == device[1]
        assert len(details["pk"]) == 32
    finally:
        writer.close()


def check_report(binary, state, listener):
    if sys.platform != "darwin":
        return
    path = Path(state) / "report.sock"
    assert path.is_socket() and path.stat().st_mode & 0o777 == 0o600
    command = [binary, "--state-dir", state, "--connection-report"]
    report = subprocess.check_output(command, text=True, timeout=5)
    assert report.startswith("myRemote ") and "Mouse control · disabled in dry run" in report
    assert f"Socket opened · {listener} listener" in report and "Remote started" in report
    assert "Sockets now · 1 active · 0 ready · 0 parked" in report
    assert re.search(r"Last socket → verified \d+ ms · Verified → Remote \d+ ms", report)
    assert "Verify rejects " in report and "Timeouts before verification " in report
    assert ("AWDL " in report) == (listener == "Nearby")
    assert "Test phone" not in report and "myRemote smoke test" not in report
    assert "Pairing code" not in report and "127.0.0.1" not in report
    assert subprocess.run(command + ["--forget-phones"], capture_output=True, timeout=5).returncode == 2


async def exercise_unauthorized(port, credentials):
    plaintext = protocol(port)
    try:
        await plaintext.start()
        try:
            await command(plaintext, "_hidC", {"_hidC": 9, "_hBtS": 2}, FrameType.U_OPACK)
        except asyncio.TimeoutError:
            pass
        else:
            raise AssertionError("Receiver accepted a plaintext input command")
    finally:
        plaintext.stop()

    unknown = credentials.split(":")
    unknown[1] = "55" * 32  # Replace controller signing key, keep its identifier.
    client = protocol(port, ":".join(unknown))
    try:
        # pyatv 0.18 enables its cipher even after a Pair Verify error reply.
        await client.start()
        try:
            await command(client, "HIDCommand", {"HIDCommand": 9, "HIDButtonState": 2})
        except (asyncio.TimeoutError, exceptions.ConnectionLostError):
            pass
        else:
            raise AssertionError("Receiver accepted an unverified input command")
    except exceptions.AuthenticationError:
        pass
    finally:
        client.stop()


async def exercise(binary, state):
    with receiver(binary, state, "--pair", default_network=True) as (port, expect):
        pin = int(expect(r"Pairing code (\d{4})")[1])
        await pair(port, (pin % 9000) + 1000, allowed=False)
        credentials = await pair(port, pin, allowed=True)
        await pair(port, pin, allowed=False)
        client = protocol(port, credentials)
        try:
            await client.start()
            identity, session_id = await start_remote(client)
            check_report(binary, state, "direct")
            await asyncio.wait_for(discovery_probes(expect.ports, identity), 2)
        finally:
            client.stop()
        await check_return_handshake(port, credentials)

    with receiver(binary, state, "--pair") as (port, expect):
        pin = int(expect(r"Pairing code (\d{4})")[1])
        second_credentials = await pair(port, pin, allowed=True)

    with receiver(binary, state) as (port, expect):
        client = protocol(port, credentials)
        try:
            await client.start()
            # A background probe is already verified. It can become the
            # foreground Remote later without another Pair Verify.
            client._xid |= 0x80000000
            probe = await command(client, "_systemInfo", {"_clFl": 128})
            assert probe["_c"]["_lP"] == port
            # Keep the probe idle past the unverified deadline while testing
            # other sockets, using a separate phone's four verified slots.
            ready_at = monotonic() + 16
            await exercise_unauthorized(port, credentials)
            await exercise_interrupted_frames(port, second_credentials)
            await asyncio.sleep(max(0, ready_at - monotonic()))
            assert await start_remote(client) == (identity, session_id)
            assert identity[1] == identity[2]
            await exercise_tv_remote(client, expect)
            await exercise_scroll_strip(client, expect)
            await command(client, "TVRCSessionStop", {})
            assert await start_remote(client) == (identity, session_id)
            await command(client, "_sessionStop", {"_sid": (session_id << 32) | 456})
            assert await start_remote(client) == (identity, session_id)
            await command(client, "HIDCommand", {"HIDCommand": 4, "HIDButtonState": 2})
            expect(r"^Received button right$")
        finally:
            client.stop()

        client = protocol(port, credentials)
        try:
            await client.start()
            await command(client, "_sessionStart", {"_sid": 123})
            await command(client, "_hidC", {"_hidC": 1, "_hBtS": 2})
            expect(r"^Received button up$")
            for phase, x, y in [(1, 100, 100), (2, 140, 115), (4, 210, 130)]:
                await command(client, "_hidT", {"_tPh": phase, "_cx": x, "_cy": y})
            expect(r"^Received pointer motion \(40.0, 15.0\)$")
            expect(r"^Received pointer motion \(70.0, 15.0\)$")
            await command(client, "_hidC", {"_hidC": 6, "_hBtS": 2})
            expect(r"^Received click$")
            await command(client, "_touchStart", {"_width": 500.0, "_height": 500.0})
            for phase, x, y in [(1, 450, 300), (3, 444, 320), (3, 180, 320), (4, 200, 290)]:
                await command(client, "_hidT", {"_tPh": phase, "_cx": x, "_cy": y})
            assert expect(r"^Received (.*)$")[1] == "vertical scroll (40.0)"
            assert expect(r"^Received (.*)$")[1] == "vertical scroll (-60.0)"
            for phase, x, y in [(1, 480, 300), (3, 430, 305), (4, 340, 300)]:
                await command(client, "_hidT", {"_tPh": phase, "_cx": x, "_cy": y})
            assert expect(r"^Received (.*)$")[1] == "pointer motion (-50.0, 5.0)"
            assert expect(r"^Received (.*)$")[1] == "pointer motion (-90.0, -5.0)"
        finally:
            client.stop()

    with receiver(binary, state) as (port, expect):
        await exercise_two_phones(port, credentials, second_credentials, expect)

    with receiver(binary, state, default_network=True) as (port, expect):
        await exercise_reconnect(port, credentials, second_credentials, expect)
        await exercise_late_input(port, credentials, expect)
        await exercise_session_replacement(port, credentials, expect)
        await exercise_drag_handover(port, credentials, expect)
        await exercise_keyboard_replacement(port, credentials, expect)
        await exercise_prewarmed_connection(port, credentials, expect)
        await exercise_overlapping_start(port, credentials, expect)
        await exercise_background_return(port, credentials, expect)

    with receiver(binary, state) as (port, expect):
        await exercise_gestures(port, credentials, second_credentials, expect)

    with receiver(binary, state) as (port, expect):
        await exercise_media(port, credentials, expect)

    (Path(state) / "remote-controls.json").write_text(json.dumps({
        "scroll_percent": 25,
        "jellyfin": {"guide_layout": True, "subtitles": True, "skip_intro": True},
    }))
    with receiver(binary, state) as (port, expect):
        await exercise_optional_controls(port, credentials, expect)


async def exercise_nearby(binary, state):
    with receiver(binary, state, "--pair", nearby=True) as (port, expect):
        pin = int(expect(r"Pairing code (\d{4})")[1])
        credentials = await pair(port, pin, allowed=True)
        client = protocol(port, credentials)
        try:
            await client.start()
            identity, _ = await start_remote(client)
            check_report(binary, state, "Nearby")
            await asyncio.wait_for(discovery_probes(expect.ports, identity), 2)
            await command(client, "_hidC", {"_hidC": 1, "_hBtS": 2})
            expect(r"^Received button up$")
        finally:
            client.stop()
        await check_return_handshake(port, credentials)
        await exercise_overlapping_start(port, credentials, expect)
        await exercise_background_return(port, credentials, expect)
        await exercise_prewarmed_connection(port, credentials, expect)
    with receiver(binary, state) as (port, _):
        client = protocol(port, credentials)
        try:
            await client.start()
            lan_identity, _ = await start_remote(client)
            assert lan_identity == identity
        finally:
            client.stop()


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions to run this test")
    executable = Path(sys.argv[1]).resolve(strict=True)
    # Resolve the executable before creating a short-lived pairing directory.
    # macOS Unix socket paths are bounded, including for deeply nested builds.
    parent = "/tmp" if sys.platform == "darwin" else executable.parent
    with TemporaryDirectory(prefix="myremote-smoke-", dir=parent) as directory:
        if sys.argv[2:] == ["--nearby"]:
            asyncio.run(exercise_nearby(executable, directory))
            print("Nearby Companion pairing, verified input, and shared LAN identity passed.")
        else:
            asyncio.run(exercise(executable, directory))
            print("Companion pairing, reconnect, simultaneous controllers, keyboard, gestures, and media passed.")
        if sys.platform == "darwin":
            assert not (Path(directory) / "report.sock").exists()
            stopped = subprocess.run(
                [executable, "--state-dir", directory, "--connection-report"],
                capture_output=True, timeout=5,
            )
            assert stopped.returncode == 1 and not stopped.stdout
            print("Live connection report and clean shutdown passed.")
