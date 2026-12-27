# dropwire engineering decisions

## D-001: Linker (resolved)

**Problem:** `cargo build` fails on Windows with `linking with link.exe failed: exit code: 1`.
**Decision:** Use `rust-lld.exe` (bundled with the Rust toolchain) as the linker for
`x86_64-pc-windows-msvc` via `.cargo/config.toml`.
**Rationale:** `rust-lld` is shipped with the toolchain and does not require a separate
Visual C++ installation. Verified with a minimal `fn main() {}` compile and full project
build/test/clippy/fmt.
**File:** `.cargo/config.toml`

## D-002: Crate structure (resolved)

**Decision:** Set up a Cargo workspace in Phase 0: `crates/dropwire` (CLI),
`crates/dropwire-core` (placeholder), `crates/dropwire-desktop` (placeholder).
**Rationale:** The library/function boundary already separates logic from CLI. The workspace
roots let Phase 1 move logic into `dropwire-core` without breaking consumers.
**File:** `Cargo.toml` (workspace root)

## D-003: safe_name made pub (resolved)

**Problem:** `safe_name()` was private, untestable.
**Decision:** Changed `fn safe_name` to `pub fn safe_name` so the flaws test suite can
cover it directly.
**File:** `crates/dropwire/src/lib.rs:53`

## D-004: Flaw confirmation tests (resolved)

**Decision:** Added `tests/flaws.rs` with 9 tests; 6 fail against v0.1 code, confirming
the known flaws (M4 ×4, H3, M5). All 9 now pass after Phase 1 fixes.
**File:** `crates/dropwire/tests/flaws.rs`

## D-005: vs_BuildTools.exe excluded (resolved)

**Decision:** `vs_BuildTools.exe` (4.4 MB downloaded build tool) is gitignored and not
committed.
**File:** `.gitignore`

## D-006: Parallel connection handling (resolved)

**Problem:** H1 - sender handles one peer at a time.
**Decision:** Spawn an async task per incoming connection; track first success via
`mpsc::unbounded_channel`; one-receiver default (exit after first success).
**Rationale:** Isolates bad peers from good ones. One-receiver default matches the
design (Phase 1); `--multi` for many receivers is Phase 2.
**File:** `crates/dropwire/src/main.rs`

## D-007: Stall timeout (resolved)

**Problem:** H2 - no stall timeout on chunk transfer.
**Decision:** 30-second per-operation timeout on read/write/sync in `send_file` and
`write_verified`; maps to "transfer stalled" error.
**Rationale:** Simple, tunable constant. Too long risks hung transfers; too short risks
false positives on slow links.
**File:** `crates/dropwire/src/lib.rs:11`

## D-008: Secret handling (resolved)

**Problem:** M1 - secret passed as command argument (shell history, process list).
**Decision:** Sender prints ticket and secret separately; receiver prompts for secret
interactively via `rpassword` (not echoed to terminal). Never passed as a CLI arg.
**Rationale:** Eliminates shell history and process list exposure while keeping the
secret in the human's hand.
**File:** `crates/dropwire/src/main.rs`, `crates/dropwire/Cargo.toml` (rpassword dep)

## D-009: Code expiry (interim in v0.2; full fix deferred to D-101)

**Problem:** M2 - codes never expire; iroh tickets reveal sender addresses.
**Decision:** Interim (v0.2): default 1-hour code expiry (`CODE_EXPIRY`), documented
address visibility. Full fix (rendezvous + PAKE, short codes) deferred to 1.1 (D-101).
**Rationale:** Keeps the v0.2 batch scoped while honestly documenting the limitation.
**File:** `crates/dropwire/src/main.rs` (`CODE_EXPIRY`)

## Pending decisions (Phase 2+)

- Code format: short PAKE-based codes vs long iroh tickets (D-101)
- Message framing: CBOR vs JSON (D-102)
- Resume implementation: iroh-blobs vs custom chunked (D-103)
- Rendezvous service: self-hosted vs public default (D-104)
- Desktop framework: Tauri vs other (D-105)

## D-010: v0.2 interim M2 fixes (option 3) (resolved)

**Problem:** M2 - iroh tickets reveal sender addresses and never expire; no rendezvous/PAKE.
**Decision:** Ship a best-effort v0.2 batch without a rendezvous service: (1) keep
accepting after a failed/wrong-secret attempt so a bad peer cannot block a good one;
(2) report success only after a valid `"ok"` acknowledgement, otherwise "delivery
unconfirmed" with a non-zero exit; (3) receiver inspects file names + total size and
must accept before anything is written; (4) never delete/overwrite a `.part` file
dropwire did not create (4-byte `DWPR` marker); (5) code expiry default 1 hour
(`CODE_EXPIRY`), documented address visibility. Proper fix (rendezvous + PAKE + short
codes) deferred to 1.1 (D-101).
**Rationale:** Unblocks real-world use now without the larger architectural change;
no security claim beyond "tickets still reveal addresses, 1h expiry".
**Files:** `crates/dropwire/src/main.rs`, `crates/dropwire/src/lib.rs`

## D-101: Rendezvous service with PAKE short codes (deferred to 1.1)

**Problem:** iroh tickets expose the sender's network address and never expire.
**Decision (planned):** A rendezvous service that hands out short PAKE-based codes;
sender and receiver authenticate via PAKE, then exchange the iroh ticket out of band
of the rendezvous. Full implementation is a larger architectural change and is
deliberately deferred from v0.2 to keep the interim release scoped.
**Rationale:** Building a rendezvous service is out of scope for the v0.2 batch;
1.0 readiness is blocked on this (per audit H/M gate).
