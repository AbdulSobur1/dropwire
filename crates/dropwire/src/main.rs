use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use iroh::{
    Endpoint, RelayMode, RelayMap, RelayUrl,
    endpoint::{Incoming, IncomingAddr, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use std::{
    io::{IsTerminal, Write as _},
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::{fs, io::AsyncWriteExt, time::timeout};
// Low-level sender primitives from the library (the binary is a separate crate).
use dropwire::{
    human, open_files, read_file_data, read_manifest_header, write_file_data, write_manifest_header,
};

const ALPN: &[u8] = b"dropwire/1";
/// How long to wait for the initial handshake to complete.
const PATIENCE: Duration = Duration::from_secs(15);
/// Codes (ticket + secret) expire after this duration (no rendezvous / PAKE yet).
const CODE_EXPIRY: Duration = Duration::from_hours(1);

#[derive(Parser)]
#[command(version, about = "Send a file straight to another computer")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Offer files or a folder and print a code for the receiver
    Send {
        /// One or more files/folders to send (folders are sent recursively)
        #[arg(num_args = 1..)]
        files: Vec<PathBuf>,
    },
    /// Download the files behind a code
    Receive {
        /// Rendezvous ticket (sender's network address, no secret)
        ticket: String,
        /// Folder to save into
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Send { files } => send(files).await,
        Command::Receive { ticket, dir } => receive(&ticket, dir).await,
    }
}

/// Binds an endpoint, honoring `DROPWIRE_RELAY` (a relay URL) if set (L3).
async fn build_endpoint() -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
    if let Some(url) = std::env::var("DROPWIRE_RELAY")
        .ok()
        .filter(|s| !s.is_empty())
    {
        let relay: RelayUrl = url
            .parse()
            .context("DROPWIRE_RELAY is not a valid relay URL")?;
        builder = builder.relay_mode(RelayMode::Custom(RelayMap::from_iter([relay])));
    }
    Ok(builder.bind().await?)
}

async fn send(files: Vec<PathBuf>) -> Result<()> {
    ensure!(!files.is_empty(), "no files given");
    for f in &files {
        ensure!(f.exists(), "{} does not exist", f.display());
    }
    let endpoint = build_endpoint().await?;
    // Wait for a relay so the code works across networks.
    if timeout(PATIENCE, endpoint.online()).await.is_err() {
        eprintln!("warning: no relay reached, the code may only work on this network");
    }
    let mut secret = [0u8; 16];
    getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let ticket = EndpointTicket::new(endpoint.addr());
    let secret_hex = hex::encode(secret);
    println!(
        "Share this ticket with the receiver:\n\n{ticket}\n\n\
        Share this secret separately (never in a command argument):\n\n{secret_hex}\n\
        The code expires in 1 hour.\n"
    );

    let started_at = Instant::now();
    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();

    // Keep accepting: a wrong-secret / declined peer is an Err and does not end
    // the loop, so a good peer can still connect (fixes H1 + req 1). A completed
    // transfer signals done with true (acknowledged) or false (acked lost); we
    // report success only for true (fix 2 - never claim "sent" when unconfirmed).
    let mut confirmed = false;
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                match incoming {
                    Some(incoming) => {
                        let done_tx = done_tx.clone();
                        let secret = secret;
                        let files = files.clone();
                        tokio::spawn(async move {
                            match serve(incoming, &secret, &files, started_at).await {
                                Ok(ok) => { let _ = done_tx.send(ok); }
                                Err(e) => eprintln!("transfer failed: {e:#}"),
                            }
                        });
                    }
                    None => break,
                }
            }
            got = done_rx.recv() => {
                confirmed = matches!(got, Some(true));
                break;
            }
        }
    }

    endpoint.close().await;
    if confirmed {
        println!("sent");
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "delivery unconfirmed (receiver did not acknowledge)"
        ))
    }
}

/// Handle one authenticated connection. Returns `Ok(true)` only after a valid
/// "ok" confirmation from the receiver; `Ok(false)` if the file was transferred
/// but the confirmation was lost (delivery unconfirmed).
async fn serve(
    incoming: Incoming,
    secret: &[u8; 16],
    files: &[PathBuf],
    started_at: Instant,
) -> Result<bool> {
    // Code expiry (default 1 hour).
    if started_at.elapsed() > CODE_EXPIRY {
        return Err(anyhow::anyhow!("code expired"));
    }
    let link = match incoming.remote_addr() {
        IncomingAddr::Ip(_) => "direct",
        IncomingAddr::Relay { .. } => "relayed",
        _ => "unknown",
    };
    let (conn, mut tx, mut rx) = timeout(PATIENCE, async {
        let conn = incoming.await?;
        let (tx, mut rx) = conn.accept_bi().await?;
        let mut got = [0u8; 16];
        rx.read_exact(&mut got).await?;
        ensure!(blake3::hash(&got) == blake3::hash(secret), "wrong code");
        anyhow::Ok((conn, tx, rx))
    })
    .await??;
    eprintln!("connection: {}", link);

    let mut entries: Vec<(PathBuf, String)> = Vec::new();
    for f in files {
        let meta = fs::metadata(f).await?;
        ensure!(meta.is_file(), "{} is not a file", f.display());
        let name = f
            .file_name()
            .and_then(|n| n.to_str())
            .context("file needs a readable name")?
            .to_string();
        entries.push((f.clone(), name));
    }
    let mut opened = open_files(&entries).await?;
    write_manifest_header(&opened, &mut tx).await?;
    tx.flush().await?;

    // Wait for the receiver to accept (or decline) before sending any data.
    let mut accept = [0u8; 1];
    let got = timeout(Duration::from_secs(30), rx.read_exact(&mut accept)).await;
    if !matches!(got, Ok(Ok(())) if accept[0] == b'Y') {
        return Err(anyhow::anyhow!("receiver did not accept"));
    }

    write_file_data(&mut opened, &mut tx).await?;
    tx.finish()?;

    // Report success only after a valid "ok"; otherwise say unconfirmed.
    let mut ack = [0u8; 2];
    let got = timeout(Duration::from_secs(5), rx.read_exact(&mut ack)).await;
    let confirmed = matches!(got, Ok(Ok(())) if ack == *b"ok");
    let _ = timeout(Duration::from_secs(5), conn.closed()).await;
    Ok(confirmed)
}

async fn receive(ticket: &str, dir: PathBuf) -> Result<()> {
    let ticket: EndpointTicket = ticket.parse().context("invalid ticket")?;

    // Read the secret (never from a command argument - fixes M1). Prompts
    // invisibly on a TTY; reads one line from piped stdin for automation.
    let secret_hex = read_secret()?;
    let secret = hex::decode(secret_hex.trim()).context("secret must be hex")?;
    ensure!(secret.len() == 16, "secret must be 16 bytes");

    let endpoint = build_endpoint().await?;
    let conn = timeout(
        PATIENCE,
        endpoint.connect(ticket.endpoint_addr().clone(), ALPN),
    )
    .await
    .context("could not reach the sender")??;
    let link = {
        let mut found = None;
        for _ in 0..10 {
            let paths = conn.paths();
            if !paths.is_empty() {
                let mut relayed = false;
                let mut direct = false;
                for p in paths.iter() {
                    match p.remote_addr() {
                        iroh::TransportAddr::Relay(_) => relayed = true,
                        iroh::TransportAddr::Ip(_) => direct = true,
                        _ => {}
                    }
                }
                found = Some(if relayed && !direct { "relayed" } else { "direct" });
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        found.unwrap_or_else(|| {
            if ticket.endpoint_addr().relay_urls().next().is_some() {
                "relayed"
            } else {
                "direct"
            }
        })
    };
    eprintln!("connection: {}", link);
    let (mut tx, mut rx) = conn.open_bi().await?;
    tx.write_all(&secret).await?;
    tx.flush().await?;

    // Inspect names + total size before anything is written (req 3).
    let entries = read_manifest_header(&mut rx).await?;
    let total: u64 = entries.iter().map(|e| e.size).sum();
    println!(
        "Sender offers {} file(s), total {}:",
        entries.len(),
        human(total)
    );
    for e in &entries {
        println!("  {} ({})", e.name, human(e.size));
    }

    let accepted = prompt_accept().await?;
    tx.write_all(&[if accepted { b'Y' } else { b'N' }]).await?;
    tx.flush().await?;
    if !accepted {
        return Err(anyhow::anyhow!("transfer declined by receiver"));
    }

    let saved = read_file_data(&mut rx, &entries, &dir).await?;
    for p in &saved {
        println!("saved {}", p.display());
    }
    tx.write_all(b"ok").await?;
    tx.finish()?;
    let _ = timeout(Duration::from_secs(5), tx.stopped()).await;
    conn.close(0u32.into(), b"done");
    endpoint.close().await;
    Ok(())
}

/// Read the shared secret: invisible prompt on a TTY, one piped line otherwise.
fn read_secret() -> Result<String> {
    if std::io::stdin().is_terminal() {
        rpassword::prompt_password("Enter the secret shared by the sender: ")
            .context("failed to read secret")
    } else {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| anyhow::anyhow!("read secret: {e}"))?;
        Ok(line)
    }
}

async fn prompt_accept() -> Result<bool> {
    if std::env::var("DROPWIRE_AUTO_ACCEPT").ok().as_deref() == Some("1") {
        return Ok(true);
    }
    print!("Accept these files? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| anyhow::anyhow!("read stdin: {e}"))?;
    Ok(line.trim().eq_ignore_ascii_case("y") || line.trim() == "yes")
}
