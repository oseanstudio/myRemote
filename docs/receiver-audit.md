# Receiver engineering notes for 2.24

These measurements compare [2.23.0](https://github.com/oseanstudio/myRemote/tree/v2.23.0) with the 2.24 release candidate on one Apple silicon Mac. Use the [test commands](setup.md#build-and-test) and [connection report](setup.md#connection-reports) for a new investigation. Pair with a **temporary** identity for any replay. Never commit a phone identity, signed handshake, raw input, network address or pairing directory.

## Where a reconnect can fail

The picker first needs a usable route. Then the phone opens TCP, verifies the pairing, receives device information, starts a Remote session and sends input. A phone can also verify earlier and skip the first stages on return. A slow or absent first socket and a delay after verification have different causes. The receiver has no clock for the user's tap in Control Center.

| Priority | Failure and evidence | Regression check |
| --- | --- | --- |
| 1 | A Nearby alias, an unreachable cached route or the wrong port could leave the phone waiting before the receiver saw a socket. Past repairs separated scopes and retained a single picker name. A failed peer listener should leave every healthy registration alone. | `bonjour_smoke.py` checks direct service ports and TXT with Nearby off and on, plus the peer records on an active AWDL interface. The Rust repair test follows changed ports, endpoints and TXT. A running radio still needs a phone test. |
| 1 | A preverified socket can become the next foreground Remote. Previous implementations retired it or treated a high transaction ID as a lifecycle signal. Historical reports included waits over 30 seconds after sending device info. An independent client accepted integers Apple's decoder treated as negative. | Keep transaction bits intact, send positive ports and session IDs with room for the sign bit, retain four verified sockets per phone and protect the active one. Exercise signed boundary vectors and reopen an older encrypted socket without another verification. |
| 1 | A partial header could occupy a verified socket for up to an hour. A partial body could delay releasing a drag after ownership moved. The original receiver exceeded a seven-second partial-header test and missed a one-second drag-release check. | After the first byte, allow five seconds total for the remaining frame and handling. Preserve the absolute authentication limit. Keep the read alive across role changes and maintain each socket's cipher. Fragmented healthy frames must still work. |
| 1 | Late lift, cancellation or wake events could claim an inactive socket. A new client session on the same transport could inherit held input or a keyboard field. Queued edits and media actions could survive a handover, disconnect or fast wake. | Exercise competing phones and sockets, delayed stops, replacement session IDs, a stalled blocking pool and immediate suspend/resume. Check both sender and field owner. Revoke old roles on sleep and close. Drop a replaced media queue even if the socket is still active. |
| 1 | A previous Up Next experiment crashed Remote on an iPhone. Adding optional buttons before interaction risks another early disconnect. | Preserve the empty reply, opt-in controls, interaction gate and early-disconnect guard. Replay fresh, parked and interacting sessions, including guide, captions and skip. A parser test alone cannot demonstrate iPhone stability. |
| 2 | After ad-hoc replacement, the running process and a fresh process can see different input permissions. Repeated failed relaunch attempts can launch helpers every menu tick. | Test permission transitions, stale grants, failed relaunch and helper sequencing. A real OS approval is outside a headless run. |
| 2 | Right-edge finger drift, duplicate touch and Select events, stale drag state, autocorrect and clear-text operations changed behavior across releases. | Replay timestamped short and fast movements, horizontal starts, locked vertical scroll through lift, clicks, right-click, drag cancellation, field replacement, composition and edits. Inspect native Quartz events before posting. |
| 2 | A successful push can leave an unavailable or incorrect update if version selection, packaging or publication fails. | Test publication against a fake release service, hash downloaded artifacts and exercise the previous updater against a disposable copy, including simulated relaunch failure and retained pairing. |

The 2.23 binary failed the new late-input, replacement, partial-frame and drag scenarios. Targeted tests also failed with the queue lifetime check removed, a dropped socket left active, a late preflight registered during sleep, an OPACK alias slot skipped, or the expansion budget disabled. The tests for the release workflow failed with checksum or branch checks removed. These results establish specific receiver failure modes. They do not establish which one caused any individual iPhone delay.

## Measurement boundaries

Release binaries use the same Rust toolchain and locked dependencies. The client is pyatv 0.18.0 with srptools 1.0.1. The test pairs once. Each fresh timing starts at connection open, includes verification, device information, session start and an acknowledged motion observed at dry-run output. A warm timing starts with TVRC on the same encrypted transport after a stop. Motion includes a local round trip and output observation. Nearby uses the real Network.framework listener over loopback. These numbers exclude the picker, radio, actual display of the pointer and first-time pairing.

Two paired runs used 6,000 fresh connections, 6,000 warm opens and 12,000 motions per build per run. The second run reversed build order. The first run preceded the final teardown guards. The last buffered-body deadline check was added after both runs. Timing differences at this scale are noisy.

| Loopback measure | 2.23.0 | 2.24 candidate |
| --- | ---: | ---: |
| Fresh median, runs 1 / 2 | 0.873 / 0.938 ms | 0.862 / 0.914 ms |
| Fresh p95 | 0.924 / 1.019 ms | 0.915 / 1.128 ms |
| Warm median | 0.163 / 0.177 ms | 0.161 / 0.169 ms |
| Warm p95 | 0.180 / 0.196 ms | 0.175 / 0.212 ms |
| Motion p95 | 0.082 / 0.088 ms | 0.081 / 0.091 ms |
| Receiver CPU for the workload | 1.979 / 2.073 s | 1.813 / 1.922 s |
| Peak physical footprint | 3.50 / 3.44 MiB | 3.22 / 3.14 MiB |
| Disconnected interrupts in 60 seconds | 473 / 474 | 25 / 22 |
| Keyboard subscribed, idle interrupts in 60 seconds | 979 / 960 | 622 / 621 |
| Parked interrupts in 60 seconds | 476 / 476 | 25 / 19 |

The two runs agree on lower CPU per workload, physical footprint and idle interrupts. Healthy latency is effectively unchanged, with worse tail latency in the second run. After a 15-second settling interval both builds returned to 13 threads. The new wake socket pair costs two local descriptors, taking the settled count from 14 to 16 and all socket descriptors from 7 to 9. Settled RSS varied from 9.0 to 10.0 MiB on the candidate and was about 10.3 MiB on the baseline. Memory retained by allocators is distinct from an accumulating connection leak.

Process traffic measured with `nettop` was unchanged at zero bytes over 35 seconds of subscribed idle and 20 seconds parked, then approximately 342 kB in and 40 kB out per 1,000 gestures. The counters exclude daemon and radio costs. An earlier candidate crossed the real one-hour idle deadline with a parked connection reused at 59 minutes and an untouched preflight expiring independently. A separate harness simulated 1,000 suspend/resume transitions with active and preflight clients. All 2,000 old transports closed and all 500 connection attempts made during suspension were rejected. No computer slept during the test.

## What paid off

| Area | Before and after | Confidence and cost |
| --- | --- | --- |
| Native discovery | A 125 ms timed poll became a wake on port, route, retry or shutdown, with real registration deadlines. Median CLI shutdown in a staggered 40-launch run fell from 75.6 to 3.9 ms. Startup to listening with the default name went from 28.9 to 22.3 ms after deferring lookup and using the system hostname API. | High confidence in the wakeup reduction. Startup varied with system load. Nearby still checks the interface index every two seconds. |
| Pointer and volume | A read-only volume query took 122 ms through AppleScript. Core Audio returned the same reading in 38 ms cold and 0.18 ms warm. In a blocked fake mixer, 101 adjacent slider values became one final write. | Device-specific. Keep the fallback for unsupported outputs, preserve command order, bound helper lifetime and keep mixer work off the pointer lock. Actual volume was left unchanged. |
| Keyboard and playback | 25 short keyboard opens issued 50 initial probes, now 25. Backends with no text support no longer poll for focus. A synthetic wide accessibility tree required 200 child fetches and retained 12,800 child references, now 4 and 199 under the same search limit. | High confidence in call counts. Test real focus changes and browser accessibility trees separately. |
| OPACK | Across eight representative messages totaling 657 bytes, encoding went from 6.77 to 1.52 microseconds and 294 to 23 allocator calls. Decoding went from 3.52 to 2.87 microseconds and 148 to 90 calls. | Byte-identical encoding on 20,086 generated values. Decoder comparison included those values, truncations, mutations and 100,000 short random inputs. Keep expansion and nesting limits. |
| Nearby and responses | Single-completion callbacks and codec changes reduced Rust allocation requests for a three-frame gesture from about 13.3 to 6.3 kB. Grouping immediate replies preserved independent authenticated frames and cut system calls in a 3,000-sequence direct replay from about 48,300 to 36,300. | Allocation requests differ from RSS or network bytes. The tight reply loop slowed from 0.197 to 0.221 ms median. No batching delay is added. |
| Permissions and lifecycle | When live and fresh permission agree, fresh helper checks drop from 120 to 12 an hour by schedule. A relaunch failure simulation went from 40 to 2 attempts in ten seconds. The handoff helper enters the runtime before opening async pipes. | Keep the 30-second local check, fast checks for pending permission, notifications and manual retry. A discrepancy visible only to a fresh process may take five minutes to detect. |
| Packaging and developer checks | Identical signed app compressed from 7,358,121 to 5,011,416 bytes with ULMO, costing about two extra seconds to build. A single Git batch reader reduced the staged-source scan from 701 to 81 ms across the original 62 files. | High confidence locally. Keep debug symbols, source limits and the staged-object check. |

## Testing and releases

The original 65 Rust tests ran in about 2.55 seconds after compilation. Five runs of 91 tests passed with a similar warm median. Preserve the independent client, native lookup, OPACK, gesture, permission and rollback checks. A placeholder identity or an acknowledgment alone cannot detect unintended input. The client now checks the first output in order and refuses to run with Python assertions disabled. Skip interface-specific resolution only when AWDL lacks a running IP interface. Other Bonjour assertions stay active. Overlap negative connection checks with the idle interval on a different phone.

Among 74 historical workflow runs, 60 succeeded, eight failed and six were cancelled. Failures included build/link problems, runner or download availability, permissions, discovery, packaging and artifact delivery. The ten recent first-attempt successful main runs had a median elapsed time of 786.5 seconds. macOS was the critical job at 747 seconds median. The workflow reuses the native release build for tests on Apple silicon and Windows, prefers binary Python wheels, and caches locked dependencies on trusted main pushes. It keeps Linux native tests, both AppImages, both macOS architectures and all package checks. Version selection and publication are serialized. Check ancestry, version, asset hashes and the latest stable release on every push.

Keep a sanitized incident summary, release tag, workflow ID, runner, toolchain, timings, device/OS versions and relevant minimized regression in the repository when an incident recurs. Logs and chats can expire. Avoid retaining a phone's raw traffic. Use a single SSH session for related commands and separate build directories for instrumentation. Reuse the same dependency cache when only the app version changes.

The shared Rust core retains protocol, input state and session ownership. DNS-SD, Network.framework, AppKit, NSWorkspace, SMAppService, Core Audio and Quartz handle native integration. No new runtime dependency was needed. The cross-platform discovery library still serves the public API and non-Mac builds. Capping Tokio workers and increasing timer tolerance showed no repeatable win. Keep the distinct AppKit run-loop modes for menu tracking and normal updates.

### Remaining checks on hardware

An actual iPhone must validate picker-to-pointer times, physical LAN and peer transitions, lock and unlock, sleep and wake, and the optional media controls. Check ad-hoc permission persistence and login behavior during a real interactive upgrade. No automated run here exercised real keyboard posting, changed system audio, compared Unified Remote, measured battery watt-hours or established multi-day memory behavior.
