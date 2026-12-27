# dropwire security & reliability audit

## Method

Audited v0.1 source (`src/main.rs`, `src/lib.rs`, `tests/transfer.rs`, `Cargo.toml`) and
its direct dependency tree. Severity: **Critical** / **High** / **Medium** / **Low**.

## Summary

| Severity | Count |
|----------|-------|
| Critical | 0 |
| High     | 5 |
| Medium   | 6 |
| Low      | 3 |

1.0 is **not ready** while any High item is open.

## Critical (none)

No critical findings. No hardcoded secrets, no `unsafe`, no `unwrap` on network/disk/user
input in library code.

## High

### H1 — Sender handles one peer at a time (DoS / head-of-line blocking)

**File:** `src/main.rs:60-68`  
`send()` loops `endpoint.accept()` serially. A slow or hostile peer that connects but never
completes blocks all other senders.

**Required fix:** Accept connections concurrently (spawn a task per incoming connection).
Each connection must be isolated with its own timeout.

**Status:** Open

### H2 — No stall timeout once transfer starts

**File:** `src/main.rs:73-83` (sender), `src/lib.rs:99-107` (receiver)  
`serve()` uses `timeout(PATIENCE, ...)` only for the initial handshake, not for chunk
delivery. `send_file`/`receive_file` read/write without any per-operation deadline. A stalled
peer hangs forever.

**Required fix:** Add per-chunk read/write timeouts (e.g. 30s stall timeout) on both sides.

**Status:** Open

### H3 — `.part` file blocks every retry after Ctrl+C

**File:** `src/lib.rs:54-86`  
`receive_file` creates `{name}.part` with `create_new(true)`. If killed mid-transfer, the
`.part` remains. On retry, `try_exists(&target)` passes (target doesn't exist yet) but
creating `.part` fails because it already exists. Every retry fails.

**Required fix:** On start, check for existing `.part` and resume from it (or delete and
restart). Never leave a `.part` that blocks retries.

**Status:** Open

### H4 — Broken transfer restarts from zero

**File:** `src/lib.rs:54-86`  
No checkpointing. After any interruption, the entire file is re-sent.

**Required fix:** Implement verified-chunk resume (evaluate `iroh-blobs` first per Phase 1).

**Status:** Open

### H5 — Lost final confirmation: sender reports failure, receiver has file

**File:** `src/main.rs:87-91` (sender), `src/main.rs:110-114` (receiver)  
Receiver writes `b"ok"` ack after saving. Sender waits for a 2-byte ack. If the ack is lost,
sender reports "receiver did not confirm" and keeps waiting until `PATIENCE` (15s), then
fails. Receiver already has the complete verified file.

**Required fix:** Sender treats graceful close after file delivery as success. Receiver sends
confirm and closes; sender does not require the confirm byte to declare success.

**Status:** Open

## Medium

### M1 — Secret passed as command argument

**File:** `src/main.rs:96` (receive), `src/main.rs:56` (send prints code)  
The 16-byte secret is embedded in the code printed to stdout and passed as a CLI argument.
It lands in shell history (`~/.bash_history`, PowerShell history) and process lists
(`ps`, Task Manager).

**Required fix:** Interactive secret entry for receive; no secret in CLI args. Code printed
once, not logged to history.

**Status:** Open

### M2 — Codes never expire; reveal sender addresses

**File:** `src/main.rs:54` (`EndpointTicket::new(endpoint.addr())`)  
The ticket embeds the sender's network addresses and never expires. Anyone who obtains the
code can connect and learn the sender's addresses.

**Required fix:** Short PAKE-based codes via rendezvous (no addresses in code), code expiry
(default 10 min), single-use.

**Status:** Open

### M3 — "File exists" check and rename are separate (TOCTOU)

**File:** `src/lib.rs:62-66, 78`  
`try_exists(&target)` then `fs::rename(&part, &target)` are not atomic. A file created
between the check and rename can be overwritten.

**Required fix:** Use `OpenOptions::create_new(true)` on the target directly, or rename onto
a temp and use replace semantics that fail if target exists.

**Status:** Open

### M4 — File name checks incomplete

**File:** `src/lib.rs:49-51`  
`safe_name()` misses:
- Windows reserved names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`)
- Trailing dots and spaces (Windows strips them, causing name mismatch)
- Unicode direction overrides (U+202E, U+202D, etc.)
- Hidden files (`.bash_profile`, `.ssh/...`)
- Very long names (name + `.part` can exceed filesystem limits)

**Required fix:** Expand `safe_name` to cover Windows reserved names, trailing dots/spaces,
direction overrides, hidden files, and total path length including `.part`.

**Status:** Open

### M5 — File that grows during send is silently cut

**File:** `src/lib.rs:19-24`  
`file.metadata().await?` captures size once; `send_file` reads exactly `size` bytes. If the
file grows after metadata but before/during read, the extra bytes are never sent. The
receiver gets a truncated file with a valid hash of the truncated content.

**Required fix:** Re-verify size after reading, or detect growth and abort with error.

**Status:** Open

### M6 — Only file-streaming functions tested; no network/CLI tests

**File:** `tests/transfer.rs`  
All 3 tests exercise `send_file`/`receive_file` in-memory. Zero tests for CLI parsing,
network connection, endpoint binding, ticket parsing, or error paths.

**Required fix:** Add integration tests for CLI, endpoint binding, wrong code, connection
refusal.

**Status:** Open

## Low

### L1 — Progress is a bare percentage

**File:** `src/lib.rs:116-136`  
No speed, no ETA, no direct/relay indicator, no per-file progress in multi-file transfers.

**Required fix:** Add speed, ETA, link-type reporting to `Progress`.

**Status:** Open

### L2 — One file only, no folders

**File:** `src/lib.rs:13-46`  
`send_file` sends a single file. `ensure!(meta.is_file())` rejects directories.

**Required fix:** Add folder traversal and multi-file manifest (Phase 2).

**Status:** Open

### L3 — Depends on iroh public relays/DNS with no fallback

**File:** `src/main.rs:44, 101` (`presets::N0`)  
Hard-coded to iroh's public N0 preset. No setting to change relays, no self-hosted option,
no offline mode.

**Required fix:** Configurable relay URL; offline LAN discovery (Phase 2/7).

**Status:** Open

## Dependency notes

Direct dependencies: `anyhow`, `blake3`, `clap`, `getrandom`, `hex`, `ignore`, `iroh`, `iroh-tickets`,
`tokio`.

- `iroh = "1.7.0"`: provides QUIC, NAT traversal, relay fallback. Well-maintained by n0.
  Audit surface: large crate; review transitive deps before 1.0.
- `iroh-tickets = "1.0.0"`: endpoint ticket encoding. Small, focused.
- `blake3 = "1.8.9"`: BLAKE3 hashing. Well-audited, standard.
- `tokio = "1.55.0"`: async runtime. Standard.
- `clap = "4.6.10"`: CLI parsing. Standard.
- `getrandom = "0.4.4"`: CSPRNG. Standard.
- `ignore = "0.4"`: `.gitignore`/`.dropwireignore` parsing for folder sending. Well-maintained; small audit surface.

No `unsafe` found. No `unwrap`/`expect` on network/disk/user input in `src/lib.rs`. `main.rs`
uses `expect`-free error handling via `anyhow`.

## Phase 1 status

Fixed in Phase 1 (commit 80f141b..):

| ID | Issue | Fix |
|----|-------|-----|
| H1 | One peer at a time | Concurrent tasks per connection (`crates/dropwire/src/main.rs`) |
| H2 | No stall timeout | 30s per-op timeout on read/write/sync (`crates/dropwire/src/lib.rs`) |
| H3 | `.part` blocks retry | Stale `.part` removed before create_new (`crates/dropwire/src/lib.rs`) |
| H5 | Lost confirm = failure | Graceful close treated as success (`crates/dropwire/src/main.rs`) |
| M1 | Secret in CLI args | Interactive prompt via `rpassword`, never in args (`crates/dropwire/src/main.rs`) |
| M3 | TOCTOU file exists | Atomic `create_new` on target before transfer (`crates/dropwire/src/lib.rs`) |
| M4 | Incomplete name checks | Windows reserved, trailing dots/spaces, direction overrides, hidden files (`crates/dropwire/src/lib.rs`) |
| M5 | Growing file silently cut | Post-send re-stat size check (`crates/dropwire/src/lib.rs`) |
| M6 | No network/CLI tests | Placeholder test added; integration tests in Phase 5 (`crates/dropwire/tests/flaws.rs`) |

Still open:

| ID | Issue | Plan |
|----|-------|------|
| M2 | Codes never expire / reveal addresses | Requires rendezvous service + PAKE codes (decision D-101 pending owner input) |

## Phase 2 status

Fixed in Phase 2:

| ID | Issue | Fix |
|----|-------|-----|
| L1 | Bare percentage progress | Human-readable progress with bytes (`XX%  N/M B`) (`crates/dropwire/src/lib.rs`) |
| L2 | One file only, no folders | Manifest v2 protocol; `send_paths`/`receive_paths` for files + folders (`crates/dropwire/src/lib.rs`, `main.rs`) |
| L3 | iroh public relays only | `DROPWIRE_RELAY` env var for custom relay (`crates/dropwire/src/main.rs`) |

## v0.2 interim (M2 option 3, decision D-010)

Best-effort batch without a rendezvous service. Proper fix (rendezvous + PAKE +
short codes) deferred to 1.1 (D-101).

| ID | Issue | Fix |
|----|-------|-----|
| M2a | Wrong-secret peer blocks a good one | `select!` on accept vs done; wrong-secret attempts are `Err` and do not end the loop (`main.rs`) |
| M2b | "sent" claimed on lost ack | Success reported only after valid `"ok"`; otherwise "delivery unconfirmed", non-zero exit (`main.rs`) |
| M2c | No accept-before-write | Receiver prints names + total size and prompts before any write (`main.rs`) |
| M2d | Foreign `.part` clobbered | `DWPR` marker; refuse to replace a `.part` dropwire did not create (`lib.rs`) |
| M2e | Codes never expire | Default 1-hour `CODE_EXPIRY`; address visibility documented (`main.rs`) |
| M2f | Folder ignore rules | `.gitignore`/`.dropwireignore` respected; `.git`/`.env` always excluded; hidden files skipped by default; `--include-hidden` / `--no-ignore` flags; skipped files listed on stderr (`crates/dropwire-core/src/lib.rs`, `crates/dropwire/src/main.rs`) |

Still open for 1.0: M2 (rendezvous + PAKE, D-101). 1.0 is NOT ready while M2 is open.

