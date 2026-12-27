//! Wire format (manifest, version 2):
//! ```text
//! magic   "DW2" (3 bytes)
//! count   u32
//! total   u64            (sum of file sizes)
//! per file:
//!   name_len u16
//!   name     name_len bytes (UTF-8, '/' separated relative path)
//!   size     u64
//!   data     size bytes
//!   hash     32 bytes BLAKE3 of the file data
//! ```
//! All metadata is sent before any data so the receiver can inspect names
//! and total size and accept before anything is written to disk.

use anyhow::{Context, Result, ensure};
use ignore::gitignore::Gitignore;
use iroh::Endpoint;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh_tickets::endpoint::EndpointTicket;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::{
    fs,
    io::{self, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const MANIFEST_MAGIC: &[u8; 3] = b"DW2";
/// Marker written at the start of every `.part` file we create, so we never
/// delete a `.part` file we did not create.
const PART_MARKER: &[u8; 4] = b"DWPR";
const CHUNK: usize = 64 * 1024;
/// Maximum silence on a stream before the transfer is aborted.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FILES: u32 = 10_000;
/// Sanity cap so a corrupt size field cannot ask us to write endlessly.
const MAX_TOTAL: u64 = 1 << 40; // 1 TiB

/// Application-layer protocol identifier.
pub const ALPN: &[u8] = b"dropwire/1";

/// One manifest entry: a relative name (`/` separated) and its size.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: u64,
}

/// An opened file ready to be sent.
pub struct OpenFile {
    file: fs::File,
    path: PathBuf,
    name: String,
    size: u64,
}

/// Streams a single file into `out` as a one-entry manifest (metadata then
/// data, no accept step — for tests and simple use). Directories are rejected.
pub async fn send_file<W: AsyncWrite + Unpin>(path: &Path, out: &mut W) -> Result<()> {
    let meta = fs::metadata(path).await?;
    ensure!(meta.is_file(), "{} is not a file", path.display());
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("file needs a readable name")?
        .to_string();
    let mut opened = open_files(&[(path.to_path_buf(), name)]).await?;
    write_manifest_header(&opened, out).await?;
    write_file_data(&mut opened, out).await?;
    Ok(())
}

/// Streams every file under `paths` (files and folders, folders recursively)
/// as a manifest. Fails if nothing would be sent or if two entries share a name.
pub async fn send_paths<W, P>(paths: &[P], out: &mut W) -> Result<()>
where
    W: AsyncWrite + Unpin,
    P: AsRef<Path>,
{
    let mut entries: Vec<(PathBuf, String)> = Vec::new();
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let rules = IgnoreRules::load(&root, false).ok();
    for p in paths {
        let p = p.as_ref();
        let meta = fs::metadata(p).await?;
        if meta.is_dir() {
            let CollectResult { sent, skipped: _ } =
                collect_files(p, p, rules.as_ref(), false).await?;
            entries.extend(sent);
        } else if meta.is_file() {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .context("file needs a readable name")?
                .to_string();
            entries.push((p.to_path_buf(), name));
        } else {
            ensure!(false, "{} is not a file or folder", p.display());
        }
    }
    ensure!(!entries.is_empty(), "nothing to send");
    let mut seen = std::collections::HashSet::new();
    for (_, name) in &entries {
        ensure!(
            seen.insert(name.clone()),
            "duplicate file name in manifest: {name}"
        );
    }
    let mut opened = open_files(&entries).await?;
    write_manifest_header(&opened, out).await?;
    write_file_data(&mut opened, out).await?;
    Ok(())
}

/// Serve one authenticated incoming sender connection.
///
/// Reads the peer's secret, verifies it against `secret`, sends the manifest
/// header for `entries`, waits for an accept/decline byte, sends file data on
/// accept, and returns `Ok(true)` only after the receiver confirms with "ok".
/// Returns `Ok(false)` / an error if the peer declines, authenticates wrong,
/// or never confirms.
pub async fn serve_incoming(
    conn: Connection,
    secret: &[u8; 16],
    entries: Vec<(PathBuf, String)>,
) -> Result<bool> {
    let (mut tx, mut rx) = conn.accept_bi().await?;

    // Authenticate: peer sends its 16-byte secret; compare hashes.
    let mut got = [0u8; 16];
    timeout(STALL_TIMEOUT, rx.read_exact(&mut got))
        .await
        .map_err(|_| anyhow::anyhow!("authentication stalled"))??;
    ensure!(blake3::hash(&got) == blake3::hash(secret), "wrong code");

    let mut opened = open_files(&entries).await?;
    write_manifest_header(&opened, &mut tx).await?;
    tx.flush().await?;

    // Wait for accept/decline.
    let mut accept = [0u8; 1];
    timeout(STALL_TIMEOUT, rx.read_exact(&mut accept))
        .await
        .map_err(|_| anyhow::anyhow!("accept/decline stalled"))??;
    if accept[0] != b'Y' {
        return Err(anyhow::anyhow!("transfer declined by receiver"));
    }

    write_file_data(&mut opened, &mut tx).await?;
    tx.finish()?;

    // Wait for the receiver's "ok" confirmation.
    let mut ack = [0u8; 2];
    timeout(STALL_TIMEOUT, rx.read_exact(&mut ack))
        .await
        .map_err(|_| anyhow::anyhow!("confirmation stalled"))??;
    Ok(ack == *b"ok")
}

/// Connect to a ticket and authenticate.
///
/// Returns the connection, send stream, and receive stream. The caller then
/// decides whether to read a manifest (file transfer) or a stream (pipe mode).
pub async fn connect_and_authenticate(
    endpoint: &Endpoint,
    ticket: &EndpointTicket,
    secret: &[u8; 16],
) -> Result<(Connection, SendStream, RecvStream)> {
    let conn = endpoint
        .connect(ticket.endpoint_addr().clone(), ALPN)
        .await
        .context("could not reach the sender")?;
    let (mut tx, rx) = conn.open_bi().await?;

    // Send secret for authentication.
    tx.write_all(secret).await?;
    tx.flush().await?;

    Ok((conn, tx, rx))
}

/// Connect to a ticket, authenticate, and read the manifest.
///
/// Returns the connection, send stream, receive stream, and parsed entries.
/// The caller decides whether to accept or decline based on the entries.
pub async fn receive_handshake(
    endpoint: &Endpoint,
    ticket: &EndpointTicket,
    secret: &[u8; 16],
) -> Result<(Connection, SendStream, RecvStream, Vec<Entry>)> {
    let (conn, tx, mut rx) = connect_and_authenticate(endpoint, ticket, secret).await?;

    // Read manifest header.
    let entries = read_manifest_header(&mut rx).await?;
    Ok((conn, tx, rx, entries))
}

/// Always excluded unless --no-ignore is set.
const ALWAYS_EXCLUDED: &[&str] = &[".git", ".env"];

/// A file or directory name is "hidden" if it starts with a dot.
fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

/// Rules for deciding which files to include/exclude when sending a folder.
pub struct IgnoreRules {
    gitignore: Option<ignore::gitignore::Gitignore>,
    dropwireignore: Option<ignore::gitignore::Gitignore>,
    no_ignore: bool,
}

impl IgnoreRules {
    /// Load ignore rules from `.gitignore` and `.dropwireignore` in `root`.
    pub fn load(root: &Path, no_ignore: bool) -> Result<Self> {
        if no_ignore {
            return Ok(IgnoreRules {
                gitignore: None,
                dropwireignore: None,
                no_ignore: true,
            });
        }

        let mut gitignore: Option<ignore::gitignore::Gitignore> = None;
        let mut dropwireignore: Option<ignore::gitignore::Gitignore> = None;

        let gi_path = root.join(".gitignore");
        if gi_path.is_file() {
            let (gi, err) = Gitignore::new(&gi_path);
            if let Some(e) = err {
                anyhow::bail!("failed to parse .gitignore: {e}");
            }
            gitignore = Some(gi);
        }

        let dw_path = root.join(".dropwireignore");
        if dw_path.is_file() {
            let (dw, err) = Gitignore::new(&dw_path);
            if let Some(e) = err {
                anyhow::bail!("failed to parse .dropwireignore: {e}");
            }
            dropwireignore = Some(dw);
        }

        Ok(IgnoreRules {
            gitignore,
            dropwireignore,
            no_ignore: false,
        })
    }

    /// Returns `true` if `path` (relative to `root`) should be ignored.
    pub fn is_ignored(&self, path: &Path, root: &Path) -> bool {
        if self.no_ignore {
            return false;
        }

        let rel = path.strip_prefix(root).unwrap_or(path);
        let rel_str = rel.to_string_lossy();

        // Always-excluded names.
        if let Some(first) = rel_str.split('/').next()
            && ALWAYS_EXCLUDED.contains(&first)
        {
            return true;
        }

        // Check .gitignore.
        if let Some(g) = &self.gitignore
            && matches!(g.matched(path, false), ignore::Match::Ignore(_))
        {
            return true;
        }

        // Check .dropwireignore.
        if let Some(d) = &self.dropwireignore
            && matches!(d.matched(path, false), ignore::Match::Ignore(_))
        {
            return true;
        }

        false
    }
}

/// Result of collecting files for sending.
pub struct CollectResult {
    /// Files that will be sent (absolute path, relative name).
    pub sent: Vec<(PathBuf, String)>,
    /// Relative names of files that were skipped.
    pub skipped: Vec<String>,
}

/// Iteratively collect every file under `dir`, relative to `root`, using `/`.
/// Applies ignore rules (`.gitignore`, `.dropwireignore`) and hidden-file
/// filtering unless `include_hidden` is set.
pub async fn collect_files(
    root: &Path,
    dir: &Path,
    rules: Option<&IgnoreRules>,
    include_hidden: bool,
) -> Result<CollectResult> {
    let mut sent = Vec::new();
    let mut skipped = Vec::new();
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut rd = fs::read_dir(&dir).await?;
        let mut items = Vec::new();
        while let Some(item) = rd.next_entry().await? {
            items.push(item);
        }
        items.sort_by_key(|e| e.path());
        for item in items {
            let ft = item.file_type().await?;
            let path = item.path();
            let file_name = match path.file_name() {
                Some(n) => n.to_string_lossy().to_string(),
                None => continue,
            };

            // Skip hidden files/dirs unless --include-hidden.
            if !include_hidden && is_hidden_name(&file_name) {
                skipped.push(
                    path.strip_prefix(root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/")
                        .to_string(),
                );
                continue;
            }

            if ft.is_dir() {
                // Skip ignored directories (don't recurse into them).
                if let Some(r) = rules
                    && r.is_ignored(&path, root)
                {
                    skipped.push(
                        path.strip_prefix(root)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                let name = rel.to_string_lossy().replace('\\', "/");

                ensure!(
                    safe_relative_path(&name),
                    "refusing to send unsafe path: {name}"
                );

                // Skip ignored files.
                if let Some(r) = rules
                    && r.is_ignored(&path, root)
                {
                    skipped.push(name.clone());
                    continue;
                }

                sent.push((path, name));
            }
        }
    }

    Ok(CollectResult { sent, skipped })
}

pub async fn open_files(entries: &[(PathBuf, String)]) -> Result<Vec<OpenFile>> {
    let mut opened = Vec::new();
    for (path, name) in entries {
        let file = fs::File::open(path)
            .await
            .with_context(|| format!("cannot open {name}"))?;
        let size = file.metadata().await?.len();
        opened.push(OpenFile {
            file,
            path: path.clone(),
            name: name.clone(),
            size,
        });
    }
    Ok(opened)
}

/// Write manifest metadata (magic, count, total, per-file name+size).
pub async fn write_manifest_header<W: AsyncWrite + Unpin>(
    files: &[OpenFile],
    out: &mut W,
) -> Result<()> {
    let total: u64 = files.iter().map(|f| f.size).sum();
    ensure!(total <= MAX_TOTAL, "too much data to send");
    out.write_all(MANIFEST_MAGIC).await?;
    out.write_u32(files.len() as u32).await?;
    out.write_u64(total).await?;
    for f in files {
        out.write_u16(u16::try_from(f.name.len()).context("file name too long")?)
            .await?;
        out.write_all(f.name.as_bytes()).await?;
        out.write_u64(f.size).await?;
    }
    Ok(())
}

/// Write per-file data + BLAKE3 hash for every opened file.
pub async fn write_file_data<W: AsyncWrite + Unpin>(
    files: &mut [OpenFile],
    out: &mut W,
) -> Result<()> {
    let total: u64 = files.iter().map(|f| f.size).sum();
    let mut progress = Progress::new(total);
    for f in files.iter_mut() {
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0; CHUNK];
        let mut left = f.size;
        while left > 0 {
            let want = left.min(CHUNK as u64) as usize;
            let n = timeout(STALL_TIMEOUT, f.file.read(&mut buf[..want]))
                .await
                .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
            ensure!(n > 0, "file shrank while sending");
            hasher.update(&buf[..n]);
            timeout(STALL_TIMEOUT, out.write_all(&buf[..n]))
                .await
                .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
            left -= n as u64;
            progress.advance(n as u64);
        }
        timeout(STALL_TIMEOUT, out.write_all(hasher.finalize().as_bytes()))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    }
    timeout(STALL_TIMEOUT, out.flush())
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;

    // M5: detect files that grew while sending.
    for f in files.iter() {
        let now = fs::metadata(&f.path).await?.len();
        ensure!(
            now == f.size,
            "file changed size while sending: {} (expected {}, now {})",
            f.name,
            f.size,
            now
        );
    }
    Ok(())
}

/// Read manifest header (metadata only). Cursor left at start of file data.
pub async fn read_manifest_header<R: AsyncRead + Unpin>(input: &mut R) -> Result<Vec<Entry>> {
    let mut magic = [0u8; 3];
    timeout(STALL_TIMEOUT, input.read_exact(&mut magic))
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    ensure!(&magic == MANIFEST_MAGIC, "not a dropwire transfer");
    let count = timeout(STALL_TIMEOUT, input.read_u32())
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    ensure!(count > 0 && count <= MAX_FILES, "bad file count");
    let total = timeout(STALL_TIMEOUT, input.read_u64())
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    ensure!(total <= MAX_TOTAL, "too much data");
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let name_len = timeout(STALL_TIMEOUT, input.read_u16())
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))?? as usize;
        let mut nb = vec![0u8; name_len];
        timeout(STALL_TIMEOUT, input.read_exact(&mut nb))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        let name = String::from_utf8(nb)?;
        ensure!(safe_relative_path(&name), "sender used an unsafe file name");
        let size = timeout(STALL_TIMEOUT, input.read_u64())
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        entries.push(Entry { name, size });
    }
    Ok(entries)
}

/// Read per-file data + BLAKE3 hash for every entry, saving into `dir`.
pub async fn read_file_data<R: AsyncRead + Unpin>(
    input: &mut R,
    entries: &[Entry],
    dir: &Path,
) -> Result<Vec<PathBuf>> {
    let mut saved: Vec<PathBuf> = Vec::new();
    let total: u64 = entries.iter().map(|e| e.size).sum();
    let mut progress = Progress::new(total);
    for entry in entries {
        let path = receive_entry(input, dir, entry, &mut progress).await?;
        saved.push(path);
    }
    Ok(saved)
}

/// Convenience: receive a single-file manifest (exactly one entry).
pub async fn receive_file<R: AsyncRead + Unpin>(input: &mut R, dir: &Path) -> Result<PathBuf> {
    let entries = read_manifest_header(input).await?;
    ensure!(entries.len() == 1, "expected 1 file, got {}", entries.len());
    let saved = read_file_data(input, &entries, dir).await?;
    Ok(saved.into_iter().next().expect("one entry"))
}

/// Convenience: receive a multi-file manifest into `dir`.
pub async fn receive_paths<R: AsyncRead + Unpin>(
    input: &mut R,
    dir: &Path,
) -> Result<Vec<PathBuf>> {
    let entries = read_manifest_header(input).await?;
    read_file_data(input, &entries, dir).await
}

/// Stream one file into a `.part`, verify its BLAKE3, then move it into place
/// without overwriting anything. Never deletes a `.part` we did not create.
async fn receive_entry<R: AsyncRead + Unpin>(
    input: &mut R,
    dir: &Path,
    entry: &Entry,
    progress: &mut Progress,
) -> Result<PathBuf> {
    let target_path = dir.join(&entry.name);
    let parent = target_path.parent().unwrap_or(dir);
    if !parent.exists() {
        fs::create_dir_all(parent).await?;
    }
    let part = part_path_for(&target_path);
    // Never delete a `.part` we did not create: only reuse one bearing our marker.
    if part.exists() {
        let mut f = fs::File::open(&part).await?;
        let mut marker = [0u8; 4];
        let n = f.read(&mut marker).await?;
        if n == 4 && &marker == PART_MARKER {
            let _ = fs::remove_file(&part).await;
        } else {
            return Err(anyhow::anyhow!(
                "refusing to replace foreign .part file: {}",
                part.display()
            ));
        }
    }
    let mut part_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .with_context(|| format!("cannot create {}", part.display()))?;
    part_file.write_all(PART_MARKER).await?;
    let verify = receive_entry_data(input, &mut part_file, entry.size, progress).await;
    if let Err(e) = verify {
        let _ = fs::remove_file(&part).await;
        return Err(e);
    }
    // Claim the final name atomically: create_new fails if it already exists,
    // so we never overwrite (M3), and we only move verified data into it.
    let out_file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target_path)
        .await
    {
        Ok(f) => f,
        Err(_) => {
            let _ = fs::remove_file(&part).await;
            return Err(anyhow::anyhow!(
                "already exists (not overwritten): {}",
                entry.name
            ));
        }
    };
    part_file.seek(SeekFrom::Start(4)).await?; // skip marker
    let mut out = out_file;
    io::copy(&mut part_file, &mut out).await?;
    out.sync_all().await?;
    fs::remove_file(&part).await?;
    Ok(target_path)
}

async fn receive_entry_data<R: AsyncRead + Unpin>(
    input: &mut R,
    file: &mut fs::File,
    size: u64,
    progress: &mut Progress,
) -> Result<()> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0; CHUNK];
    let mut left = size;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = timeout(STALL_TIMEOUT, input.read(&mut buf[..want]))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        ensure!(n > 0, "connection ended early");
        hasher.update(&buf[..n]);
        timeout(STALL_TIMEOUT, file.write_all(&buf[..n]))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        left -= n as u64;
        progress.advance(n as u64);
    }
    let mut expected = [0u8; 32];
    timeout(STALL_TIMEOUT, input.read_exact(&mut expected))
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    ensure!(
        hasher.finalize() == blake3::Hash::from_bytes(expected),
        "file is corrupted"
    );
    timeout(STALL_TIMEOUT, file.sync_all())
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    Ok(())
}

fn part_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    let mut name = name;
    name.push(".part");
    match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    }
}

/// Rejects names that could write outside the target folder.
///
/// Covers: empty / "." / "..", path separators, control characters,
/// Windows reserved names (CON, PRN, AUX, NUL, COM1-9, LPT1-9),
/// trailing dots/spaces, Unicode direction overrides, hidden dotfiles.
pub fn safe_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.starts_with('.') {
        return false;
    }
    if name.ends_with(['.', ' ']) {
        return false;
    }
    if name.chars().any(|c| c.is_control() || "/\\:".contains(c)) {
        return false;
    }
    if name
        .chars()
        .any(|c| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
    {
        return false;
    }
    // Windows reserved names (case-insensitive, optional extension).
    let base = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    !matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Validates a manifest entry name that may contain `/` separators for
/// subfolders. Every component must be a safe single name, with no `.`, `..`,
/// empty component, leading `/`, or backslash.
pub fn safe_relative_path(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') || name.contains('\\') {
        return false;
    }
    let mut any = false;
    for comp in name.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return false;
        }
        if !safe_name(comp) {
            return false;
        }
        any = true;
    }
    any
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

struct Progress {
    total: u64,
    done: u64,
    shown: u64,
}

impl Progress {
    fn new(total: u64) -> Self {
        Self {
            total,
            done: 0,
            shown: 0,
        }
    }

    fn advance(&mut self, n: u64) {
        self.done += n;
        let pct = self
            .done
            .saturating_mul(100)
            .checked_div(self.total)
            .unwrap_or(100);
        if pct > self.shown {
            self.shown = pct;
            eprint!("\r{:>3}%  {}/{}", pct, human(self.done), human(self.total));
            if pct == 100 {
                eprintln!();
            }
        }
    }
}

/// Stream arbitrary bytes from `input` to `out` with per-chunk BLAKE3
/// verification on the receiver. Wire format:
/// ```text
/// magic   "DWS" (3 bytes)
/// loop:
///   chunk_len  u32   (0 = end of stream)
///   chunk      chunk_len bytes
///   hash       32 bytes BLAKE3(chunk)
/// ```
/// Total size is not known in advance; memory use is O(chunk size).
pub async fn send_stream<R, W>(input: &mut R, out: &mut W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    out.write_all(b"DWS").await?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = timeout(STALL_TIMEOUT, input.read(&mut buf))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        if n == 0 {
            break;
        }
        let hash = blake3::hash(&buf[..n]);
        out.write_u32(n as u32).await?;
        out.write_all(&buf[..n]).await?;
        out.write_all(hash.as_bytes()).await?;
        out.flush().await?;
    }
    out.write_u32(0).await?;
    out.flush().await?;
    Ok(())
}

/// Receive a streamed byte sequence, verifying each chunk's BLAKE3 hash before
/// writing it to `out`. Returns an error (and stops) on a corrupt or truncated
/// stream; bytes already written to `out` are not rolled back.
pub async fn receive_stream<R, W>(input: &mut R, out: &mut W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut magic = [0u8; 3];
    timeout(STALL_TIMEOUT, input.read_exact(&mut magic))
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    ensure!(&magic == b"DWS", "not a dropwire stream");
    loop {
        let chunk_len = timeout(STALL_TIMEOUT, input.read_u32())
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        if chunk_len == 0 {
            break;
        }
        let len = chunk_len as usize;
        ensure!(len <= CHUNK, "chunk larger than expected");
        let mut chunk = vec![0u8; len];
        timeout(STALL_TIMEOUT, input.read_exact(&mut chunk))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        let mut hash = [0u8; 32];
        timeout(STALL_TIMEOUT, input.read_exact(&mut hash))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        let computed = blake3::hash(&chunk);
        ensure!(
            computed.as_bytes() == &hash,
            "chunk hash mismatch (corrupt stream)"
        );
        timeout(STALL_TIMEOUT, out.write_all(&chunk))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        out.flush().await?;
    }
    out.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stream_round_trip_and_corrupt_detected() {
        let data: Vec<u8> = (0..130_000).map(|i| (i % 251) as u8).collect();
        let id = std::process::id();
        let tmp = std::env::temp_dir().join(format!("dw-core-test-{}.bin", id));
        let wire_path = tmp.with_extension("wire");
        let got_path = tmp.with_extension("got");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&wire_path);
        let _ = std::fs::remove_file(&got_path);

        tokio::fs::write(&tmp, &data).await.unwrap();

        // round trip: data file -> wire file -> got file
        {
            let mut data_file = tokio::fs::File::open(&tmp).await.unwrap();
            let mut wire_file = tokio::fs::File::create(&wire_path).await.unwrap();
            send_stream(&mut data_file, &mut wire_file).await.unwrap();
        }
        {
            let mut wire_file = tokio::fs::File::open(&wire_path).await.unwrap();
            let mut got_file = tokio::fs::File::create(&got_path).await.unwrap();
            receive_stream(&mut wire_file, &mut got_file).await.unwrap();
        }
        let got = tokio::fs::read(&got_path).await.unwrap();
        assert_eq!(got, data);

        // corrupt a data byte: magic(3) + chunk_len(4) => data starts at wire[7]
        let mut wire_bytes = tokio::fs::read(&wire_path).await.unwrap();
        wire_bytes[7 + 50] ^= 0xFF;
        tokio::fs::write(&wire_path, &wire_bytes).await.unwrap();
        {
            let mut wire_file = tokio::fs::File::open(&wire_path).await.unwrap();
            let mut got_file = tokio::fs::File::create(&got_path).await.unwrap();
            let err = receive_stream(&mut wire_file, &mut got_file)
                .await
                .unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("hash mismatch") || msg.contains("stalled"),
                "expected hash/stall error, got: {msg}"
            );
        }

        // truncated stream (missing EOF marker)
        let partial = &wire_bytes[..wire_bytes.len() - 1];
        tokio::fs::write(&wire_path, partial).await.unwrap();
        {
            let mut wire_file = tokio::fs::File::open(&wire_path).await.unwrap();
            let mut got_file = tokio::fs::File::create(&got_path).await.unwrap();
            let err = receive_stream(&mut wire_file, &mut got_file)
                .await
                .unwrap_err();
            assert!(!err.to_string().is_empty(), "truncated stream must error");
        }

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&wire_path);
        let _ = std::fs::remove_file(&got_path);
    }
}
