//! Wire format: name length (u16), name, size (u64), file bytes, BLAKE3 hash (32 bytes).

use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

const CHUNK: usize = 64 * 1024;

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
        let n = file.read(&mut buf[..want]).await?;
        ensure!(n > 0, "file shrank while sending");
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).await?;
        left -= n as u64;
        progress.update(size - left);
    }
    out.write_all(hasher.finalize().as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

/// Rejects names that could write outside the target folder.
pub fn safe_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.chars().any(|c| c.is_control() || "/\\:".contains(c))
}

/// Saves one file into `dir`. Never overwrites, and keeps nothing unverified.
pub async fn receive_file<R: AsyncRead + Unpin>(input: &mut R, dir: &Path) -> Result<PathBuf> {
    let mut name = vec![0; input.read_u16().await? as usize];
    input.read_exact(&mut name).await?;
    let name = String::from_utf8(name)?;
    ensure!(safe_name(&name), "sender used an unsafe file name");
    let size = input.read_u64().await?;

    let target = dir.join(&name);
    ensure!(
        !fs::try_exists(&target).await?,
        "{} already exists",
        target.display()
    );
    let part = dir.join(format!("{name}.part"));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .await
        .with_context(|| format!("cannot create {}", part.display()))?;

    let result = write_verified(input, file, size).await;
    match result {
        Ok(()) => {
            fs::rename(&part, &target).await?;
            Ok(target)
        }
        Err(e) => {
            let _ = fs::remove_file(&part).await;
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
        let n = input.read(&mut buf[..want]).await?;
        ensure!(n > 0, "connection ended early");
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).await?;
        left -= n as u64;
        progress.update(size - left);
    }
    let mut expected = [0; 32];
    input.read_exact(&mut expected).await?;
    ensure!(
        hasher.finalize() == blake3::Hash::from_bytes(expected),
        "file is corrupted"
    );
    file.sync_all().await?;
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
