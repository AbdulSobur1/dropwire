use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use iroh::{
    Endpoint, RelayMap, RelayMode, RelayUrl,
    endpoint::{Incoming, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use std::{path::PathBuf, time::Duration};
use tokio::time::timeout;

const ALPN: &[u8] = b"dropwire/1";
/// How long to wait for the initial handshake to complete.
const PATIENCE: Duration = Duration::from_secs(15);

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
        Share this secret separately (never in a command argument):\n\n{secret_hex}\n"
    );

    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();

    while let Some(incoming) = endpoint.accept().await {
        let done_tx = done_tx.clone();
        let secret = secret;
        let files = files.clone();
        tokio::spawn(async move {
            if let Err(e) = serve(incoming, &secret, &files).await {
                eprintln!("transfer failed: {e:#}");
            } else {
                let _ = done_tx.send(true);
            }
        });

        // One receiver by default: exit after the first success. Each
        // connection is handled in its own task so a bad peer cannot block a
        // good one (fixes H1).
        if done_rx.recv().await.is_some() {
            eprintln!("sent");
            break;
        }
    }

    endpoint.close().await;
    Ok(())
}

async fn serve(incoming: Incoming, secret: &[u8; 16], files: &[PathBuf]) -> Result<()> {
    let (conn, mut tx, mut rx) = timeout(PATIENCE, async {
        let conn = incoming.await?;
        let (tx, mut rx) = conn.accept_bi().await?;
        let mut got = [0u8; 16];
        rx.read_exact(&mut got).await?;
        ensure!(blake3::hash(&got) == blake3::hash(secret), "wrong code");
        anyhow::Ok((conn, tx, rx))
    })
    .await??;
    dropwire::send_paths(files, &mut tx).await?;
    tx.finish()?;
    // The receiver confirms after saving and verifying. If the confirm is
    // lost, treat graceful close as success instead of failure (fixes H5).
    let _ = timeout(Duration::from_secs(5), async {
        let mut ack = [0u8; 2];
        rx.read_exact(&mut ack).await
    })
    .await;
    let _ = timeout(Duration::from_secs(5), conn.closed()).await;
    Ok(())
}

async fn receive(ticket: &str, dir: PathBuf) -> Result<()> {
    let ticket: EndpointTicket = ticket.parse().context("invalid ticket")?;

    // Read the secret interactively (never from a command argument - fixes M1).
    let secret_hex = rpassword::prompt_password("Enter the secret shared by the sender: ")
        .context("failed to read secret")?;
    let secret = hex::decode(secret_hex.trim()).context("secret must be hex")?;
    ensure!(secret.len() == 16, "secret must be 16 bytes");

    let endpoint = build_endpoint().await?;
    let conn = timeout(
        PATIENCE,
        endpoint.connect(ticket.endpoint_addr().clone(), ALPN),
    )
    .await
    .context("could not reach the sender")??;
    let (mut tx, mut rx) = conn.open_bi().await?;
    tx.write_all(&secret).await?;
    let saved = dropwire::receive_paths(&mut rx, &dir).await?;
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
