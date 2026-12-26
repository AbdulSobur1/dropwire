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
        code: String,
        /// Folder to save into
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Send { file } => send(file).await,
        Command::Receive { code, dir } => receive(&code, dir).await,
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
    println!(
        "On the other computer, run:\n\ndropwire receive {ticket}.{}\n",
        hex::encode(secret)
    );

    while let Some(incoming) = endpoint.accept().await {
        match serve(incoming, &secret, &file).await {
            Ok(()) => {
                eprintln!("sent");
                break;
            }
            Err(e) => eprintln!("transfer failed: {e:#}; still waiting"),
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
        // blake3::Hash compares in constant time.
        ensure!(blake3::hash(&got) == blake3::hash(secret), "wrong code");
        anyhow::Ok((conn, tx, rx))
    })
    .await??;
    dropwire::send_file(file, &mut tx).await?;
    tx.finish()?;
    // The receiver replies only after saving and verifying.
    let mut ack = [0u8; 2];
    rx.read_exact(&mut ack)
        .await
        .context("receiver did not confirm")?;
    conn.closed().await;
    Ok(())
}

async fn receive(code: &str, dir: PathBuf) -> Result<()> {
    let (ticket, secret) = code.trim().rsplit_once('.').context("invalid code")?;
    let ticket: EndpointTicket = ticket.parse().context("invalid code")?;
    let secret = hex::decode(secret).context("invalid code")?;
    ensure!(secret.len() == 16, "invalid code");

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
    // Give the confirmation time to arrive before closing.
    let _ = timeout(Duration::from_secs(5), tx.stopped()).await;
    conn.close(0u32.into(), b"done");
    endpoint.close().await;
    println!("saved {}", path.display());
    Ok(())
}
