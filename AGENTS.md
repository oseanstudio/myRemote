# Working on myRemote

- Keep the installed receiver and its pairing directory intact. Use a unique temporary `--state-dir` with `--dry-run` and `--ip 127.0.0.1` for local experiments. Never put identities, keys, PINs, device addresses, input, or raw captures in commits.
- On macOS, run `/Applications/myRemote.app/Contents/MacOS/myremote --connection-report` as the app user while the problem is happening. Read the [stage guide](docs/setup.md#connection-reports). A verified background connection can be healthy before Remote opens.
- Preserve authenticated Companion framing, positive Apple port and session widths, incoming transaction bits, per-phone ownership and warm encrypted connections. Keep direct LAN and Nearby discovery separate. Preserve the empty Up Next reply and the opt-in safety rules for media controls.
- Run `cargo fmt --all -- --check`, `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings`. For protocol or input changes, also run the [independent client and reconnect tests](docs/setup.md#build-and-test). Use separate Cargo target directories for different source trees or instrumented builds.
- On a release change run `python3 tests/release_version.py` and `bash tests/release_publish.sh`. After staging, run `python3 tests/check_public_source.py` and `git diff --cached --check`.
- Every push to `main` needs a stable release. Check the workflow, latest tag, matching commit and all four asset digests. Exercise manual Update using `tests/macos_update.py` on a disposable copy. Keep Update user-initiated.

See the [engineering notes](docs/receiver-audit.md) for historical regression cases, benchmark boundaries and remaining device checks.
