# dropwire engineering decisions

## D-001: Linker (resolved)

**Problem:** `cargo build` fails on Windows with `linking with link.exe failed: exit code: 1`.
**Decision:** Use `rust-lld.exe` (bundled with the Rust toolchain) as the linker for
`x86_64-pc-windows-msvc` via `.cargo/config.toml`.
**Rationale:** `rust-lld` is shipped with the toolchain and does not require a separate
Visual C++ installation. Verified with a minimal `fn main() {}` compile and full project
build/test/clippy/fmt.
**File:** `.cargo/config.toml`

## D-002: Crate structure (pending Phase 1)

**Decision:** Keep the current single-crate layout (`dropwire` with `src/lib.rs` +
`src/main.rs`) for Phase 0. Restructure into a Cargo workspace
(`dropwire-core`, `dropwire-cli`, `dropwire-desktop`) in Phase 1.
**Rationale:** Phase 0 is planning; moving code before the design is final risks churn.
The library/function boundary in `src/lib.rs` already separates logic from CLI.

## D-003: safe_name made pub (resolved)

**Problem:** `safe_name()` was private, untestable.
**Decision:** Changed `fn safe_name` to `pub fn safe_name` so the flaws test suite can
cover it directly.
**File:** `src/lib.rs:49`

## D-004: Flaw confirmation tests (resolved)

**Decision:** Added `tests/flaws.rs` with 9 tests; 6 fail against v0.1 code, confirming
the known flaws (M4 ×4, H3, M5). These tests are kept and must pass after Phase 1 fixes.
**File:** `tests/flaws.rs`

## D-005: vs_BuildTools.exe excluded (resolved)

**Decision:** `vs_BuildTools.exe` (4.4 MB downloaded build tool) is gitignored and not
committed.
**File:** `.gitignore`

## Pending decisions (Phase 1+)

- Code format: short PAKE-based codes vs long iroh tickets (D-101)
- Message framing: CBOR vs JSON (D-102)
- Resume implementation: iroh-blobs vs custom chunked (D-103)
- Rendezvous service: self-hosted vs public default (D-104)
- Desktop framework: Tauri vs other (D-105)
