//! Wire format (manifest, version 2):
//!
//! ```text
//! magic   "DW2" (3 bytes)
//! count   u32            (number of files)
//! total   u64            (sum of file sizes, for progress)
//! per file:
//!   name_len u16
//!   name     name_len bytes (UTF-8, '/' separated relative path)
//!   size     u64
//!   data     size bytes
//!   hash     32 bytes BLAKE3 of the file data
//! ```
//!
//! Files are streamed in order. Each file's BLAKE3 is verified before it is
//! committed to disk, and a file is only renamed into place after verification,
//! so a failed transfer leaves nothing partial behind.

use anyhow::{Context, Result, ensure};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::{
    fs,
    io::{self, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const MANIFEST_MAGIC: &[u8; 3] = b"DW2";
const CHUNK: usize = 64 * 1024;
/// Maximum silence on a stream before the transfer is aborted.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FILES: u32 = 10_000;
/// Sanity cap so a corrupt size field cannot ask us to write endlessly.
const MAX_TOTAL: u64 = 1 << 40; // 1 TiB

/// Streams a single file into `out` as a one-entry manifest. Directories are
/// rejected; use [`send_paths`] for folders.
pub async fn send_file<W: AsyncWrite + Unpin>(path: &Path, out: &mut W) -> Result<()> {
    let meta = fs::metadata(path).await?;
    ensure!(meta.is_file(), "{} is not a file", path.display());
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("file needs a readable name")?
        .to_string();
    send_manifest(&[(path.to_path_buf(), name)], out).await
}

/// Streams every file under `paths` (files and folders, folders recursively) as
/// a manifest. Folders are sent with paths relative to the folder root using
/// `/`, so the receiver recreates the tree. Fails if nothing would be sent or if
/// two entries share a name.
pub async fn send_paths<W, P>(paths: &[P], out: &mut W) -> Result<()>
where
    W: AsyncWrite + Unpin,
    P: AsRef<Path>,
{
    let mut entries: Vec<(PathBuf, String)> = Vec::new();
    for p in paths {
        let p = p.as_ref();
        let meta = fs::metadata(p).await?;
        if meta.is_dir() {
            collect_files(p, p, &mut entries).await?;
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
    send_manifest(&entries, out).await
}

async fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    // Iterative (async recursion would need boxing); depth-first via a stack.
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
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let rel = path.strip_prefix(root).unwrap_or(&path);
                let name = rel.to_string_lossy().replace('\\', "/");
                ensure!(
                    safe_relative_path(&name),
                    "refusing to send unsafe path: {name}"
                );
                out.push((path, name));
            }
        }
    }
    Ok(())
}

struct OpenFile {
    file: fs::File,
    path: PathBuf,
    name: String,
    size: u64,
}

async fn send_manifest<W: AsyncWrite + Unpin>(
    entries: &[(PathBuf, String)],
    out: &mut W,
) -> Result<()> {
    let mut opened: Vec<OpenFile> = Vec::new();
    let mut total = 0u64;
    for (path, name) in entries {
        let file = fs::File::open(path)
            .await
            .with_context(|| format!("cannot open {name}"))?;
        let size = file.metadata().await?.len();
        total = total.saturating_add(size);
        opened.push(OpenFile {
            file,
            path: path.clone(),
            name: name.clone(),
            size,
        });
    }
    ensure!(total <= MAX_TOTAL, "too much data to send");

    out.write_all(MANIFEST_MAGIC).await?;
    out.write_u32(opened.len() as u32).await?;
    out.write_u64(total).await?;

    let mut progress = Progress::new(total);
    for o in &mut opened {
        out.write_u16(u16::try_from(o.name.len()).context("file name too long")?)
            .await?;
        out.write_all(o.name.as_bytes()).await?;
        out.write_u64(o.size).await?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0; CHUNK];
        let mut left = o.size;
        while left > 0 {
            let want = left.min(CHUNK as u64) as usize;
            let n = timeout(STALL_TIMEOUT, o.file.read(&mut buf[..want]))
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

    // Detect files that grew while sending; the bytes we sent then no longer
    // match the file on disk, so abort rather than silently truncating (M5).
    for o in &opened {
        let now = fs::metadata(&o.path).await?.len();
        ensure!(
            now == o.size,
            "file changed size while sending: {} (expected {}, now {})",
            o.name,
            o.size,
            now
        );
    }
    Ok(())
}

/// Receives a manifest and saves every file into `dir`. Returns the saved paths.
pub async fn receive_paths<R: AsyncRead + Unpin>(
    input: &mut R,
    dir: &Path,
) -> Result<Vec<PathBuf>> {
    let (count, total) = receive_header(input).await?;
    let mut saved: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let mut progress = Progress::new(total);
    let result = receive_entries(
        input,
        count,
        dir,
        &mut created_dirs,
        &mut saved,
        &mut progress,
    )
    .await;
    if result.is_err() {
        cleanup_dirs(&created_dirs).await;
    }
    result?;
    Ok(saved)
}

/// Receives a single-file manifest (exactly one entry). Backwards-compatible
/// single-file entry point; returns the saved path. Errors if the manifest has
/// more than one file.
pub async fn receive_file<R: AsyncRead + Unpin>(input: &mut R, dir: &Path) -> Result<PathBuf> {
    let (count, total) = receive_header(input).await?;
    ensure!(
        count == 1,
        "expected a single-file transfer, got {count} files"
    );
    let mut saved: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let mut progress = Progress::new(total);
    let result = receive_entries(
        input,
        count,
        dir,
        &mut created_dirs,
        &mut saved,
        &mut progress,
    )
    .await;
    if result.is_err() {
        cleanup_dirs(&created_dirs).await;
    }
    result?;
    Ok(saved.pop().expect("one entry was received"))
}

/// Reads magic, count and total, leaving the cursor at the start of the entries.
async fn receive_header<R: AsyncRead + Unpin>(input: &mut R) -> Result<(u32, u64)> {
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
    Ok((count, total))
}

async fn receive_entries<R: AsyncRead + Unpin>(
    input: &mut R,
    count: u32,
    dir: &Path,
    created_dirs: &mut Vec<PathBuf>,
    saved: &mut Vec<PathBuf>,
    progress: &mut Progress,
) -> Result<()> {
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
        let path = receive_entry(input, dir, &name, size, created_dirs, progress).await?;
        saved.push(path);
    }
    Ok(())
}

/// Streams one file into a `.part`, verifies its BLAKE3, then moves it into
/// place without overwriting anything. On any error nothing partial is left.
async fn receive_entry<R: AsyncRead + Unpin>(
    input: &mut R,
    dir: &Path,
    name: &str,
    size: u64,
    created_dirs: &mut Vec<PathBuf>,
    progress: &mut Progress,
) -> Result<PathBuf> {
    let target = dir.join(name);
    let parent = target.parent().unwrap_or(dir);
    if !parent.exists() {
        fs::create_dir_all(parent).await?;
        created_dirs.push(parent.to_path_buf());
    }
    let part = part_path_for(&target);
    let _ = fs::remove_file(&part).await; // stale .part from a killed transfer
    let mut part_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .with_context(|| format!("cannot create {}", part.display()))?;

    let verify = receive_entry_data(input, &mut part_file, size, progress).await;
    if let Err(e) = verify {
        let _ = fs::remove_file(&part).await;
        return Err(e);
    }

    // Claim the final name atomically: create_new fails if it already exists,
    // so we never overwrite (M3), and we only move verified data into it.
    let target_file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .await
    {
        Ok(f) => f,
        Err(_) => {
            let _ = fs::remove_file(&part).await;
            return Err(anyhow::anyhow!("already exists (not overwritten): {name}"));
        }
    };
    part_file.seek(SeekFrom::Start(0)).await?;
    if let Err(e) = copy_verified(&mut part_file, target_file, &part).await {
        let _ = fs::remove_file(&part).await;
        let _ = fs::remove_file(&target).await;
        return Err(e);
    }
    Ok(target)
}

async fn copy_verified(
    part_file: &mut fs::File,
    mut target_file: fs::File,
    part: &Path,
) -> Result<()> {
    io::copy(part_file, &mut target_file).await?;
    target_file.sync_all().await?;
    fs::remove_file(part).await?;
    Ok(())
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

/// Removes directories created during a failed receive, deepest first, only if
/// they ended up empty (never removes a directory with user content).
async fn cleanup_dirs(dirs: &[PathBuf]) {
    for d in dirs.iter().rev() {
        let _ = fs::remove_dir(d).await;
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
/// empty component, leading `/`, or backslash. This keeps nested writes inside
/// the destination folder while still allowing a tree.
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

fn human(bytes: u64) -> String {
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
