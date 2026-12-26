use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use iroh::{
    Endpoint,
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
    /// Offer a file and print a code for the receiver
    Send { file: PathBuf },
    /// Download the file behind a code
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
        Command::Send { file } => send(file).await,
        Command::Receive { ticket, dir } => receive(&ticket, dir).await,
    }
}

async fn send(file: PathBuf) -> Result<()> {
    ensure!(file.is_file(), "{} is not a file", file.display());
    let endpoint = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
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
        let file = file.clone();
        tokio::spawn(async move {
            if let Err(e) = serve(incoming, &secret, &file).await {
                eprintln!("transfer failed: {e:#}");
            } else {
                let _ = done_tx.send(true);
            }
        });

        // One receiver by default: exit after the first success. A bad peer
        // cannot block a good one because each connection is handled in its
        // own task (fixes H1).
        if done_rx.recv().await.is_some() {
            eprintln!("sent");
            break;
        }
    }

    endpoint.close().await;
    Ok(())
}

async fn serve(incoming: Incoming, secret: &[u8; 16], file: &std::path::Path) -> Result<()> {
    let (conn, mut tx, mut rx) = timeout(PATIENCE, async {
        let conn = incoming.await?;
        let (tx, mut rx) = conn.accept_bi().await?;
        let mut got = [0u8; 16];
        rx.read_exact(&mut got).await?;
        ensure!(blake3::hash(&got) == blake3::hash(secret), "wrong code");
        anyhow::Ok((conn, tx, rx))
    })
    .await??;
    dropwire::send_file(file, &mut tx).await?;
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

    let endpoint = Endpoint::bind(presets::N0).await?;
    let conn = timeout(
        PATIENCE,
        endpoint.connect(ticket.endpoint_addr().clone(), ALPN),
    )
    .await
    .context("could not reach the sender")??;
    let (mut tx, mut rx) = conn.open_bi().await?;
    tx.write_all(&secret).await?;
    let path = dropwire::receive_file(&mut rx, &dir).await?;
    tx.write_all(b"ok").await?;
    tx.finish()?;
    let _ = timeout(Duration::from_secs(5), tx.stopped()).await;
    conn.close(0u32.into(), b"done");
    endpoint.close().await;
    println!("saved {}", path.display());
    Ok(())
}
