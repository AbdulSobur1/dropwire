# dropwire design

## 1. Vision

Send anything from any device to any device, even on bad networks, even with no internet.
End-to-end encrypted, no account, no upload to someone else's cloud, no size limit beyond
the disk.

Design first for people with expensive data, weak signal, power cuts and cheap Android
phones. If it works for them, it works for everyone.

## 2. What sets dropwire apart

| Goal | How |
|------|-----|
| Never lose progress | Verified chunks; resume interrupted transfers after dropped signal, Wi-Fi<->mobile switch, sleep, or restart |
| Works offline | Local Wi-Fi / phone hotspot pairing by QR, no internet, no data spent |
| Data aware | Shows direct vs relay vs mobile link; user can wait for Wi-Fi before starting |
| Anyone can use it | Short readable codes (PAKE + rendezvous), one-tap receive, clear error messages |
| Built to be built on | `dropwire-core` library with documented protocol and stable API |

## 3. Competitive position

Studied `sendme` (iroh-based), `magic-wormhole` (PAKE + mailbox + transit relay), and `croc`
(PAKE + websocket relay + TCP stapling).

| | magic-wormhole | croc | sendme | dropwire (target) |
|---|---|---|---|---|
| Code style | 2-word PGP wordlist (16-bit) | 3-word mnemonic (~32-bit) | Long blob ticket | Short readable code (PAKE + rendezvous) |
| Rendezvous | Mailbox server | WebSocket relay | iroh endpoint ticket | Rendezvous service (optional self-host) |
| Bulk data | Transit relay (TCP stapling) | WebSocket relay then TCP | iroh QUIC / iroh-blobs | iroh QUIC with verified chunks |
| Resume | No | Yes (blocks) | Yes (iroh-blobs chunks) | Yes (verified chunks) |
| Folders | Yes (zip) | Yes | Yes | Yes |
| Offline LAN | Direct TCP | UDP broadcast local relay | No (needs iroh) | Local Wi-Fi/hotspot QR pairing |
| Receiver preview | No | Yes (metadata) | No | Yes (name, size, accept/decline) |
| Data-aware | No | No | No | Yes (direct/relay/mobile indicator) |
| Library | Python | Go (CLI only) | Rust (iroh-blobs) | Rust (`dropwire-core`) |

**Honest assessment:** dropwire does not invent cryptography. It uses iroh (QUIC, TLS 1.3,
BLAKE3) like sendme, and PAKE like magic-wormhole/croc where a short code is needed. What
dropwire adds is the combination of: resume-verified chunks, data-awareness, offline LAN
pairing, and a clean library boundary designed for others to build on.

## 4. Architecture

```
dropwire-core            dropwire-cli              dropwire-desktop (Tauri)
─────────────            ───────────              ───────────────────────
• Protocol state machine • `dropwire send <file>`  • Drag & drop to send
• Connection manager     • `dropwire receive <code>` • Paste code / open link
• Chunked verified stream• --json output           • QR display
• Resume / checkpoint    • Configurable relay      • Accept screen, progress
• Security policies      • Selectable download dir • Pause/resume, history
• Threat model enforcement
```

- `dropwire-core`: all transfer logic, zero terminal or UI code. No `println!`, no
  `eprint!`, no GUI crates. Exposes async APIs and events.
- `dropwire-cli`: thin terminal wrapper around `dropwire-core`.
- `dropwire-desktop`: Tauri UI; all logic delegated to `dropwire-core` via commands.

## 5. Wire protocol (summary; full spec in `docs/protocol.md`)

Versioned, message-framed, typed errors.

### 5.1 Connection phases

1. **Rendezvous** (optional, for short codes): sender and receiver connect to a rendezvous
   service to exchange a short PAKE-encrypted introduction. Codes are short-lived and
   single-use.
2. **Direct/relay connect**: endpoints connect via iroh QUIC (NAT hole punching preferred,
   iroh relay fallback). No internet = local Wi-Fi / hotspot discovery.
3. **Manifest exchange**: sender sends `{version, files: [{name, size, chunk_hash}], total_size}`.
   Receiver replies `accept` or `decline` with reason.
4. **Chunked transfer**: files sent in 64 KiB chunks, each BLAKE3-tagged. Receiver verifies
   each chunk and sends ACKs. Checkpoint saved every N chunks for resume.
5. **Final verification**: full-file BLAKE3 compared against manifest. Receiver sends
   `confirm`; sender closes after receiving confirm.

### 5.2 Message framing

Length-prefixed CBOR or JSON envelopes (decision pending - see docs/decisions.md).
Typed errors: `code_invalid`, `code_expired`, `file_too_large`, `disk_full`,
`name_unsafe`, `transfer_interrupted`, `protocol_mismatch`, `peer_gone`.

### 5.3 Limits (all enforced on both sides)

- Max name length: 255 bytes (UTF-8), plus `.part` suffix headroom
- Max total size: configurable default 1 TiB, sender-declared before transfer
- Max files per transfer: 100,000
- Max chunk size: 64 KiB
- Stall timeout: 30 seconds with no bytes on any stream
- Handshake timeout: 15 seconds
- Code expiry: 10 minutes (configurable)
- One receiver per code by default (`--multi` to allow more)

## 6. Threat model

### 6.1 Trust assumptions

- The sender and receiver are the two intended parties; the code/secret is shared out of
  band (verbally, in a message, QR, etc.).
- The rendezvous service (if used) is trusted for availability, not confidentiality. It
  learns only timing and metadata, not content or code.
- iroh relays are trusted for relaying, not confidentiality. Traffic is end-to-end encrypted.
- The local machine is not compromised (no malware reading screen/clipboard/process list).

### 6.2 Threats and mitigations

| Threat | Mitigation |
|--------|------------|
| Code guessed / brute forced | Short codes are single-use, expiry-enforced, rate-limited at rendezvous; PAKE makes offline guessing impossible without active MITM per guess |
| MITM on rendezvous | PAKE verifies both sides know the same code; wrong code = loud error, no data sent |
| Relay logs traffic | End-to-end encryption; relay sees only encrypted blobs and metadata it cannot read |
| Path traversal / symlink escape | Name validation rejects `..`, `/`, `\`, reserved Windows names, control chars, hidden dotfiles |
| File exists overwrite | Atomic `.part` + rename; `O_CREATE_NEW`; re-check immediately before rename |
| Disk exhaustion | Pre-check free space; size limit enforced before accepting |
| File grows during send | Sender reads metadata once at start; size mismatch aborts |
| Secret in shell history / process list | Interactive secret entry (no CLI arg for secret); `CLI_SECRET` env var for scripts; codes expire |
| Code reveals addresses | Short codes (PAKE) carry no addresses; tickets (if used) are short-lived |
| Receiver saves without asking | Manifest shown before accept; name, size, type preview |
| Corrupted/cut-off transfer | Per-chunk BLAKE3 + `.part` staging; nothing visible until fully verified |
| Sender lies about size | Size in manifest verified against actual bytes sent |

### 6.3 What we do NOT protect against

- Compromised sender or receiver machine
- Shoulder-surfing of short code
- Coercion / social engineering to share code
- Denial of service on the rendezvous or relay

## 7. Non-goals (explicitly out of scope for 1.0)

- Accounts, user profiles, sign-in
- Cloud file storage or persistent server-side storage
- Chat, messaging, presence
- File search across devices
- Public file sharing / links anyone can fetch
- End-to-end encryption key backup or recovery
- Sending while sender is offline (sender must be online until transfer completes)

## 8. Data awareness

Every transfer reports:
- `link`: `direct`, `relay`, or `local` (same Wi-Fi/hotspot)
- `metered`: whether the link is known to be mobile/cellular
- `bytes_sent`, `bytes_total`, `speed_bps`, `eta_seconds`

The receiver can decline before any bytes move. The sender can pause and wait for Wi-Fi.
On metered connections, a confirmation prompt is required before starting.

## 9. Failure modes and UX

- **Wrong code**: "The code doesn't match. Check it with the sender and try again." (not "unexpected end of file")
- **Code expired**: "This code expired. Ask the sender for a new one."
- **File exists**: "File `name` already exists. Choose a different folder or rename."
- **Unsafe name**: "The sender's file name is not safe to save."
- **Disk full**: "Not enough free space. Need X MB, have Y MB."
- **Connection lost mid-transfer**: "Transfer paused. Resume when you're ready."
- **Confirm lost**: Receiver has file; sender reports "sent" after a grace period instead of failure.

## 10. Pipe mode (`dropwire send -` / `dropwire receive <code> --stdout`)

- `dropwire send -` reads bytes from stdin and streams them to the receiver.
- `dropwire receive <code> --stdout` writes verified bytes to stdout.
- Data flows only on stdout; prompts, progress, and the ticket/secret go to stderr
  (or to stdout only when `--json` is used, which emits a single JSON object).
- Total size is unknown for pipes; there is no manifest preview or accept prompt.
  The consumer controls flow by keeping or closing the stream.
- Every chunk is verified with BLAKE3 before being written to stdout. If a chunk is
  corrupt or the stream is cut off, `dropwire receive` exits non-zero.
- Because chunks are written as they are verified, a consumer may have already
  consumed partial data when the stream fails. Use shell safeguards:
  - `set -o pipefail` so a failing `dropwire receive` fails the whole pipeline.
  - Wrap database restores in a transaction so a partial stream is rolled back:
    `dropwire receive <code> --stdout | psql -v ON_ERROR_STOP=1 mydb`
    (or begin/commit around the pipe).

Exit codes: 0 success, 1 transfer/I/O error, 2 usage error, 3 declined, 4 size limit.

## 11. Folder sending and ignore rules

- `dropwire send <folder>` walks the folder recursively and sends every file.
- `.gitignore` and `.dropwireignore` in the folder root are respected by default.
- `.git` and `.env` are always excluded, even without ignore files.
- Hidden files/dirs (names starting with `.`) are skipped by default; use `--include-hidden`
  to include them (receiver must approve).
- `--no-ignore` disables all ignore rules (except `.git`/`.env`).
- Skipped files are listed on stderr so the sender knows what was omitted.
