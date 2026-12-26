//! Wire format: name length (u16), name, size (u64), file bytes, BLAKE3 hash (32 bytes).

use anyhow::{Context, Result, ensure};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::{
    fs,
    io::{self, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const CHUNK: usize = 64 * 1024;
/// Maximum silence on a stream before the transfer is aborted.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Streams one file into `out`.
pub async fn send_file<W: AsyncWrite + Unpin>(path: &Path, out: &mut W) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("file needs a readable name")?;
    let mut file = fs::File::open(path).await?;
    let meta = file.metadata().await?;
    ensure!(
        meta.is_file(),
        "only single files are supported (zip folders first)"
    );
    let size = meta.len();

    out.write_u16(u16::try_from(name.len())?).await?;
    out.write_all(name.as_bytes()).await?;
    out.write_u64(size).await?;

    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0; CHUNK];
    let mut progress = Progress::new(size);
    let mut left = size;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = timeout(STALL_TIMEOUT, file.read(&mut buf[..want]))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        ensure!(n > 0, "file shrank while sending");
        hasher.update(&buf[..n]);
        timeout(STALL_TIMEOUT, out.write_all(&buf[..n]))
            .await
            .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
        left -= n as u64;
        progress.update(size - left);
    }
    timeout(STALL_TIMEOUT, out.write_all(hasher.finalize().as_bytes()))
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;
    timeout(STALL_TIMEOUT, out.flush())
        .await
        .map_err(|_| anyhow::anyhow!("transfer stalled"))??;

    // Detect if the file grew while we were sending. If it did, the bytes we
    // sent no longer match the file on disk, so abort rather than silently
    // truncating.
    let final_meta = file.metadata().await?;
    ensure!(
        final_meta.len() == size,
        "file changed size while sending (expected {size}, now {})",
        final_meta.len()
    );

    Ok(())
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

/// Saves one file into `dir`. Never overwrites, and keeps nothing unverified.
pub async fn receive_file<R: AsyncRead + Unpin>(input: &mut R, dir: &Path) -> Result<PathBuf> {
    let mut name = vec![0; input.read_u16().await? as usize];
    input.read_exact(&mut name).await?;
    let name = String::from_utf8(name)?;
    ensure!(safe_name(&name), "sender used an unsafe file name");
    let size = input.read_u64().await?;

    let target = dir.join(&name);
    // Atomically claim the target name: create_new fails if another process
    // created the file between our check and now (fixes TOCTOU overwrite).
    let target_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .await
        .with_context(|| format!("cannot create {}", target.display()))?;

    let part = dir.join(format!("{name}.part"));
    // Remove any stale .part left by a previously interrupted transfer so
    // retries work instead of failing with "file exists" (fixes H3).
    let _ = fs::remove_file(&part).await;
    let part_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .with_context(|| format!("cannot create {}", part.display()))?;

    let result = write_verified(input, part_file, size).await;
    match result {
        Ok(()) => {
            // Copy verified data from .part into the atomically-claimed target.
            let mut part_handle = fs::File::open(&part).await?;
            part_handle.seek(SeekFrom::Start(0)).await?;
            let mut target_handle = target_file;
            io::copy(&mut part_handle, &mut target_handle).await?;
            target_handle.sync_all().await?;
            fs::remove_file(&part).await?;
            Ok(target)
        }
        Err(e) => {
            let _ = fs::remove_file(&part).await;
            let _ = fs::remove_file(&target).await;
            Err(e)
        }
    }
}

async fn write_verified<R: AsyncRead + Unpin>(
    input: &mut R,
    mut file: fs::File,
    size: u64,
) -> Result<()> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0; CHUNK];
    let mut progress = Progress::new(size);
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
        progress.update(size - left);
    }
    let mut expected = [0; 32];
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

struct Progress {
    size: u64,
    shown: u64,
}

impl Progress {
    fn new(size: u64) -> Self {
        Self { size, shown: 0 }
    }

    fn update(&mut self, done: u64) {
        let percent = done.saturating_mul(100) / self.size.max(1);
        if percent > self.shown {
            self.shown = percent;
            eprint!("\r{percent}%");
            if percent == 100 {
                eprintln!();
            }
        }
    }
}
