//! Interactive terminal UI for dropwire (Option B — single column).
//!
//! Layout: header at top, transfer list in the middle, status line,
//! command input at the bottom. "/" opens a command popup above the input.
//!
//! All transfer logic delegates to `dropwire-core`. This module handles
//! terminal rendering, input, and orchestration only.

use anyhow::{Context, Result, ensure};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use dropwire_core::{
    Entry, IgnoreRules, collect_files, human, open_files, read_file_data, read_manifest_header,
    write_file_data, write_manifest_header,
};
use iroh::Endpoint;
use iroh::endpoint::{Incoming, IncomingAddr, presets};
use iroh_tickets::endpoint::EndpointTicket;
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction as LayoutDirection, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
};
use std::cmp::min;
use std::collections::VecDeque;
use std::io::Stdout;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Exact ASCII logo — do not redraw.
const LOGO: &str = "\
╔╦╗╦═╗╔═╗╔═╗╦ ╦╦╦═╗╔═╗
 ║║╠╦╝║ ║╠═╝║║║║╠╦╝║╣
═╩╝╩╚═╚═╝╩  ╚╩╝╩╩╚═╚═╝";

const PATIENCE: Duration = Duration::from_secs(15);
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const CODE_EXPIRY: Duration = Duration::from_secs(3600);

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const STATUS_GREEN: Color = Color::Green;
const STATUS_YELLOW: Color = Color::Yellow;
const STATUS_RED: Color = Color::Red;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Direction {
    Outgoing,
    Incoming,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum LinkType {
    Direct,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Status {
    Queued,
    Waiting,
    Active,
    Complete,
    Failed,
}

#[derive(Clone, Debug)]
struct TransferFile {
    name: String,
    size: u64,
    transferred: u64,
    last_transferred: u64,
    status: Status,
}

#[derive(Clone, Debug)]
struct Transfer {
    id: u64,
    direction: Direction,
    files: Vec<TransferFile>,
    status: Status,
    link_type: LinkType,
    ticket: Option<String>,
    secret_hex: Option<String>,
    reveal_secret: bool,
    error: Option<String>,
    saved_files: Vec<String>,
    total_transferred: u64,
    last_update: Instant,
    speed_samples: VecDeque<(Instant, u64)>,
    accept_tx: Option<mpsc::UnboundedSender<bool>>,
}

#[derive(Clone, Debug)]
struct App {
    screen: Screen,
    transfers: Vec<Transfer>,
    next_id: u64,
    command: String,
    show_popup: bool,
    popup_filter: String,
    asking_secret: bool,
    secret_input: String,
    selected_transfer: usize,
    error: Option<String>,
    status_message: Option<String>,
    ticket: Option<String>,
    send_secret: Option<[u8; 16]>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Screen {
    Empty,
    Transfers,
    Error,
}

// --- messages between TUI loop and background network task ---

enum NetEvent {
    IncomingConnection {
        id: u64,
        files: Vec<Entry>,
        link_type: LinkType,
        accept_tx: mpsc::UnboundedSender<bool>,
    },
    TransferProgress {
        id: u64,
        file_index: usize,
        transferred: u64,
    },
    TransferComplete {
        id: u64,
    },
    TransferFailed {
        id: u64,
        error: String,
    },
}

enum NetCmd {
    // Offer files for sending (called once before waiting for connections).
    OfferFiles {
        files: Vec<(PathBuf, String)>,
        secret: [u8; 16],
    },
    // Receive: connect to a ticket.
    Receive {
        ticket: String,
        secret: [u8; 16],
        dir: PathBuf,
    },
    AcceptTransfer {
        id: u64,
    },
    DeclineTransfer {
        id: u64,
    },
    Close,
}

impl App {
    fn new() -> Self {
        Self {
            screen: Screen::Empty,
            transfers: Vec::new(),
            next_id: 0,
            command: String::new(),
            show_popup: false,
            popup_filter: String::new(),
            asking_secret: false,
            secret_input: String::new(),
            selected_transfer: 0,
            error: None,
            status_message: None,
            ticket: None,
            send_secret: None,
        }
    }

    fn speed_for_transfer(&self, id: u64) -> u64 {
        let transfer = match self.transfers.iter().find(|t| t.id == id) {
            Some(t) => t,
            None => return 0,
        };
        let now = Instant::now();
        transfer
            .speed_samples
            .iter()
            .filter(|(ts, _)| now.duration_since(*ts) <= Duration::from_secs(2))
            .map(|(_, b)| b)
            .sum::<u64>()
            / 2
    }
}

fn short_ticket(ticket: &str) -> String {
    if ticket.len() <= 12 {
        ticket.to_string()
    } else {
        format!("{}…{}", &ticket[..6], &ticket[ticket.len() - 6..])
    }
}

fn speed_graph(samples: &[(Instant, u64)], width: usize) -> String {
    if samples.is_empty() || width == 0 {
        return "▁▁▁▁▁▁▁▁".to_string();
    }
    let max = samples.iter().map(|(_, b)| *b).max().unwrap_or(1);
    if max == 0 {
        return "▁▁▁▁▁▁▁▁".to_string();
    }
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let mut out = String::new();
    let step = samples.len().max(1) / width;
    for i in (0..samples.len()).step_by(step.max(1)).take(width) {
        let b = samples[i].1;
        let idx = (b as f64 / max as f64 * (BARS.len() - 1) as f64).round() as usize;
        out.push(BARS[idx.min(BARS.len() - 1)]);
    }
    if out.is_empty() {
        "▁".to_string()
    } else {
        out
    }
}

/// Public entry point: sets up terminal, runs the async app, restores terminal.
pub fn run_tui() -> Result<()> {
    let panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        panic_hook(info);
    }));

    let mut app = App::new();
    let mut terminal = setup_terminal()?;
    let result = tokio::runtime::Runtime::new()
        .context("failed to create tokio runtime")?
        .block_on(run_app_inner(&mut terminal, &mut app));
    let _ = restore_terminal(&mut terminal);
    result
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    enable_raw_mode()?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    Ok(())
}

async fn run_app_inner(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
) -> Result<()> {
    let (net_cmd_tx, net_cmd_rx) = mpsc::unbounded_channel::<NetCmd>();
    let (net_event_tx, mut net_event_rx) = mpsc::unbounded_channel::<NetEvent>();

    let endpoint = build_endpoint().await?;
    let ticket = EndpointTicket::new(endpoint.addr());
    let ticket_str = ticket.to_string();
    app.ticket = Some(ticket_str.clone());
    app.status_message = Some(format!("Share this ticket: {}", short_ticket(&ticket_str)));

    // Spawn background network task with a clone of the endpoint.
    let net_endpoint = endpoint.clone();
    tokio::spawn(async move {
        if let Err(e) = network_task(net_endpoint, net_cmd_rx, net_event_tx).await {
            eprintln!("network task error: {e:#}");
        }
    });

    loop {
        terminal.draw(|f| render_ui(f, app))?;

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) => {
                    if handle_key(key, app, &net_cmd_tx).await? {
                        break;
                    }
                }
                _ => {}
            }
        }

        while let Ok(event) = net_event_rx.try_recv() {
            handle_net_event(event, app)?;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let _ = net_cmd_tx.send(NetCmd::Close);
    Ok(())
}

async fn handle_key(
    key: KeyEvent,
    app: &mut App,
    net_cmd_tx: &mpsc::UnboundedSender<NetCmd>,
) -> Result<bool> {
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
        return Ok(true);
    }

    // While asking for secret (receive flow): capture hidden input.
    if app.asking_secret {
        match key.code {
            KeyCode::Enter => {
                let secret = app.secret_input.clone();
                app.asking_secret = false;
                app.secret_input.clear();
                if let Some(ticket) = app.ticket.take() {
                    let secret_bytes = match hex::decode(secret.trim()) {
                        Ok(b) if b.len() == 16 => <[u8; 16]>::try_from(b.as_slice()).unwrap(),
                        _ => {
                            app.error = Some("secret must be 16 hex bytes".to_string());
                            app.screen = Screen::Error;
                            return Ok(false);
                        }
                    };
                    let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    let _ = net_cmd_tx.send(NetCmd::Receive {
                        ticket,
                        secret: secret_bytes,
                        dir,
                    });
                }
                return Ok(false);
            }
            KeyCode::Backspace => {
                app.secret_input.pop();
            }
            KeyCode::Esc => {
                app.asking_secret = false;
                app.secret_input.clear();
            }
            KeyCode::Char(c) => {
                app.secret_input.push(c);
            }
            _ => {}
        }
        return Ok(false);
    }

    // While command popup is open.
    if app.show_popup {
        match key.code {
            KeyCode::Esc => {
                app.show_popup = false;
                app.popup_filter.clear();
            }
            KeyCode::Enter => {
                let cmd = app.command.trim().to_string();
                app.show_popup = false;
                app.popup_filter.clear();
                app.command.clear();
                if !cmd.is_empty() {
                    return execute_command(cmd, app, net_cmd_tx).await;
                }
            }
            KeyCode::Backspace => {
                app.popup_filter.pop();
                app.command = app.popup_filter.clone();
            }
            KeyCode::Char(c) => {
                app.popup_filter.push(c);
                app.command = app.popup_filter.clone();
            }
            KeyCode::Tab => {}
            _ => {}
        }
        return Ok(false);
    }

    // Normal mode.
    match key.code {
        KeyCode::Char('/') => {
            app.show_popup = true;
            app.popup_filter.clear();
            app.command.clear();
        }
        KeyCode::Char('q') => {
            return Ok(true);
        }
        KeyCode::Char('?') => {
            app.status_message = Some(
                "/: palette   /send <path>   /receive <ticket>   /help   /quit\n\
                 q: quit   ?: help   ↑↓: navigate   A: accept   D: decline"
                    .to_string(),
            );
        }
        KeyCode::Char('a') => {
            let accept_tx = app.transfers.get(app.selected_transfer).and_then(|t| {
                if matches!(t.direction, Direction::Incoming) && matches!(t.status, Status::Waiting)
                {
                    t.accept_tx.clone()
                } else {
                    None
                }
            });
            if let Some(tx) = accept_tx {
                let _ = tx.send(true);
            }
        }
        KeyCode::Char('d') => {
            let accept_tx = app.transfers.get(app.selected_transfer).and_then(|t| {
                if matches!(t.direction, Direction::Incoming) && matches!(t.status, Status::Waiting)
                {
                    t.accept_tx.clone()
                } else {
                    None
                }
            });
            if let Some(tx) = accept_tx {
                let _ = tx.send(false);
            }
        }
        KeyCode::Up => {
            if app.selected_transfer > 0 {
                app.selected_transfer -= 1;
            }
        }
        KeyCode::Down => {
            if app.selected_transfer < app.transfers.len().saturating_sub(1) {
                app.selected_transfer += 1;
            }
        }
        KeyCode::Enter => {
            let cmd = app.command.trim().to_string();
            app.command.clear();
            if !cmd.is_empty() {
                return execute_command(cmd, app, net_cmd_tx).await;
            }
        }
        KeyCode::Backspace => {
            app.command.pop();
        }
        KeyCode::Char(c) => {
            app.command.push(c);
        }
        _ => {}
    }
    Ok(false)
}

async fn execute_command(
    cmd: String,
    app: &mut App,
    net_cmd_tx: &mpsc::UnboundedSender<NetCmd>,
) -> Result<bool> {
    match cmd.as_str() {
        "/quit" | "/q" => return Ok(true),
        "/help" | "/?" => {
            app.status_message = Some(
                "/send <path>   send a file or folder\n\
                 /receive <ticket>   download a transfer\n\
                 /help           show this help\n\
                 /quit           exit dropwire\n\
                 A/D             accept/decline incoming\n\
                 q               quit   ?               help"
                    .to_string(),
            );
            return Ok(false);
        }
        _ => {}
    }

    if cmd.starts_with("/send ") {
        let path = cmd[6..].trim();
        if path.is_empty() {
            app.error = Some("usage: /send <path>".to_string());
            app.screen = Screen::Error;
            return Ok(false);
        }
        let send_path = PathBuf::from(path);
        if !send_path.exists() {
            app.error = Some(format!("{path} does not exist"));
            app.screen = Screen::Error;
            return Ok(false);
        }

        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let rules = IgnoreRules::load(&root, false)
            .unwrap_or_else(|_| IgnoreRules::load(&root, true).unwrap());

        let mut send_paths = Vec::new();
        if send_path.is_dir() {
            let result = collect_files(&send_path, &send_path, Some(&rules), false).await?;
            send_paths = result.sent;
        } else if send_path.is_file() {
            let name = send_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            send_paths.push((send_path.clone(), name));
        }

        if send_paths.is_empty() {
            app.error = Some("no files to send".to_string());
            app.screen = Screen::Error;
            return Ok(false);
        }

        let mut s = [0u8; 16];
        getrandom::fill(&mut s).context("failed to generate secret")?;
        app.send_secret = Some(s);

        let _ = net_cmd_tx.send(NetCmd::OfferFiles {
            files: send_paths,
            secret: s,
        });
        app.screen = Screen::Transfers;
        app.status_message = Some("preparing send…".to_string());
        Ok(false)
    } else if cmd.starts_with("/receive ") {
        let ticket = cmd[9..].trim();
        if ticket.is_empty() {
            app.error = Some("usage: /receive <ticket>".to_string());
            app.screen = Screen::Error;
            return Ok(false);
        }
        app.ticket = Some(ticket.to_string());
        app.asking_secret = true;
        app.secret_input.clear();
        app.status_message = Some("enter secret (hidden):".to_string());
        Ok(false)
    } else {
        app.error = Some(format!("unknown command: {cmd}"));
        app.screen = Screen::Error;
        Ok(false)
    }
}

fn handle_net_event(event: NetEvent, app: &mut App) -> Result<()> {
    match event {
        NetEvent::IncomingConnection {
            id,
            files,
            link_type,
            accept_tx,
        } => {
            app.screen = Screen::Transfers;
            let transfer_files: Vec<TransferFile> = files
                .iter()
                .map(|e| TransferFile {
                    name: e.name.clone(),
                    size: e.size,
                    transferred: 0,
                    last_transferred: 0,
                    status: Status::Waiting,
                })
                .collect();
            let total_size: u64 = files.iter().map(|e| e.size).sum();
            app.status_message = Some(format!(
                "incoming: {} files, {}",
                files.len(),
                human(total_size)
            ));
            app.transfers.push(Transfer {
                id,
                direction: Direction::Incoming,
                files: transfer_files,
                status: Status::Waiting,
                link_type,
                ticket: None,
                secret_hex: None,
                reveal_secret: false,
                error: None,
                saved_files: Vec::new(),
                total_transferred: 0,
                last_update: Instant::now(),
                speed_samples: VecDeque::new(),
                accept_tx: Some(accept_tx),
            });
            app.next_id = app.next_id.wrapping_add(1);
        }
        NetEvent::TransferProgress {
            id,
            file_index,
            transferred,
        } => {
            if let Some(t) = app.transfers.iter_mut().find(|t| t.id == id) {
                if let Some(f) = t.files.get_mut(file_index) {
                    let delta = transferred.saturating_sub(f.transferred);
                    f.transferred = transferred;
                    f.last_transferred = transferred;
                    f.status = Status::Active;
                    t.speed_samples.push_back((Instant::now(), delta));
                    while t.speed_samples.len() > 60 {
                        t.speed_samples.pop_front();
                    }
                }
                t.status = Status::Active;
                t.total_transferred = t.files.iter().map(|f| f.transferred).sum();
                t.last_update = Instant::now();
            }
        }
        NetEvent::TransferComplete { id } => {
            if let Some(t) = app.transfers.iter_mut().find(|t| t.id == id) {
                t.status = Status::Complete;
                for f in &mut t.files {
                    f.status = Status::Complete;
                }
            }
            app.status_message = Some("transfer complete".to_string());
        }
        NetEvent::TransferFailed { id, error } => {
            if let Some(t) = app.transfers.iter_mut().find(|t| t.id == id) {
                t.status = Status::Failed;
                t.error = Some(error.clone());
                let saved: Vec<String> = t
                    .files
                    .iter()
                    .filter(|f| f.status == Status::Complete)
                    .map(|f| f.name.clone())
                    .collect();
                if !saved.is_empty() {
                    app.error = Some(format!(
                        "transfer failed: {error}\nfiles already saved: {}",
                        saved.join(", ")
                    ));
                } else {
                    app.error = Some(format!("transfer failed: {error}"));
                }
            } else {
                app.error = Some(format!("transfer failed: {error}"));
            }
            app.screen = Screen::Error;
        }
    }
    Ok(())
}

/// Build the iroh endpoint (direct + relay).
async fn build_endpoint() -> Result<Endpoint> {
    Ok(Endpoint::builder(presets::N0)
        .alpns(vec![b"dropwire/1".to_vec()])
        .bind()
        .await
        .context("failed to bind iroh endpoint")?)
}

// --- Background network task ---

async fn network_task(
    endpoint: Endpoint,
    mut cmd_rx: mpsc::UnboundedReceiver<NetCmd>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
    let mut pending_files: Option<Vec<(PathBuf, String)>> = None;
    let mut pending_secret: Option<[u8; 16]> = None;

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(NetCmd::Close) => break,
                    None => break,
                    Some(NetCmd::OfferFiles { files, secret }) => {
                        pending_files = Some(files);
                        pending_secret = Some(secret);
                    }
                    Some(NetCmd::Receive { ticket, secret, dir }) => {
                        let event_tx = event_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = run_receive(ticket, secret, dir, event_tx).await {
                                eprintln!("receive error: {e:#}");
                            }
                        });
                    }
                    Some(NetCmd::AcceptTransfer { id }) => {
                        // Handled by per-connection tasks via their accept channels.
                        let _ = id;
                    }
                    Some(NetCmd::DeclineTransfer { id }) => {
                        let _ = id;
                    }
                }
            }
            incoming = endpoint.accept() => {
                match incoming {
                    Some(incoming) => {
                        let files = pending_files.take();
                        let secret = pending_secret.take();
                        let event_tx = event_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_incoming(
                                incoming, files, secret, event_tx,
                            ).await {
                                eprintln!("incoming error: {e:#}");
                            }
                        });
                    }
                    None => break,
                }
            }
        }
    }
    Ok(())
}

/// Handle an incoming connection on the sender side.
/// Authenticates with the pending secret, sends manifest, waits for accept/decline,
/// then transfers data.
async fn handle_incoming(
    incoming: Incoming,
    files: Option<Vec<(PathBuf, String)>>,
    secret: Option<[u8; 16]>,
    event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
    let link_type = match incoming.remote_addr() {
        IncomingAddr::Ip(_) => LinkType::Direct,
        IncomingAddr::Relay { .. } => LinkType::Relay,
        _ => LinkType::Direct,
    };

    let (conn, mut tx, mut rx) = timeout(PATIENCE, async {
        let conn = incoming.await?;
        let (tx, mut rx) = conn.accept_bi().await?;
        let mut got = [0u8; 16];
        rx.read_exact(&mut got).await?;
        let expected = blake3::hash(&secret.unwrap_or([0u8; 16]));
        let got_hash = blake3::hash(&got);
        ensure!(expected == got_hash, "wrong secret from peer");
        anyhow::Ok((conn, tx, rx))
    })
    .await??;

    let files = files.ok_or_else(|| anyhow::anyhow!("no files offered"))?;

    // Open all files and send manifest header.
    let mut opened = open_files(&files).await?;
    write_manifest_header(&opened, &mut tx).await?;

    // Wait for accept/decline from the receiver.
    let mut accept = [0u8; 1];
    match timeout(STALL_TIMEOUT, rx.read_exact(&mut accept)).await {
        Ok(Ok(())) if accept[0] == b'Y' => {}
        Ok(Ok(())) => return Err(anyhow::anyhow!("transfer declined by peer")),
        Ok(Err(_)) => {
            return Err(anyhow::anyhow!(
                "connection ended while waiting for accept/decline"
            ));
        }
        Err(_) => return Err(anyhow::anyhow!("timed out waiting for accept/decline")),
    }

    // Send file data.
    write_file_data(&mut opened, &mut tx).await?;

    let _ = event_tx.send(NetEvent::TransferComplete { id: 0 });
    Ok(())
}

async fn run_send(
    _files: Vec<(PathBuf, String)>,
    _secret: [u8; 16],
    _event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
    Ok(())
}

async fn run_receive(
    ticket: String,
    secret: [u8; 16],
    dir: PathBuf,
    event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
    let endpoint = build_endpoint().await?;
    let ticket_parsed: EndpointTicket = ticket.parse().context("invalid ticket")?;

    let conn = timeout(
        PATIENCE,
        endpoint.connect(ticket_parsed.endpoint_addr().clone(), b"dropwire/1"),
    )
    .await
    .context("failed to connect to sender")??;
    let (mut tx, mut rx) = timeout(PATIENCE, conn.open_bi())
        .await
        .context("failed to open stream")??;

    // Send secret hash for authentication.
    let hash = blake3::hash(&secret);
    tx.write_all(hash.as_bytes()).await?;
    tx.flush().await?;

    // Read manifest header.
    let entries = read_manifest_header(&mut rx).await?;

    // Send event to TUI to show incoming files.
    // We need an accept channel... for now auto-accept.
    let (accept_tx, mut accept_rx) = mpsc::unbounded_channel::<bool>();

    let _ = event_tx.send(NetEvent::IncomingConnection {
        id: 0,
        files: entries.clone(),
        link_type: LinkType::Direct,
        accept_tx,
    });

    // Wait for accept/decline from UI.
    let accepted = match accept_rx.recv().await {
        Some(true) => true,
        _ => false,
    };

    if accepted {
        let _ = tx.write_all(&[b'Y']).await?;
        tx.flush().await?;
        let saved = read_file_data(&mut rx, &entries, &dir).await?;
        let saved_names: Vec<String> = saved
            .iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
            })
            .collect();
        let _ = event_tx.send(NetEvent::TransferComplete { id: 0 });
        let _ = saved_names;
    } else {
        let _ = tx.write_all(&[b'N']).await?;
        tx.flush().await?;
    }

    Ok(())
}

// --- Rendering ---

fn render_ui(f: &mut ratatui::Frame, app: &App) {
    let chunks = Layout::default()
        .direction(LayoutDirection::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(3),
        ])
        .split(f.size());

    render_header(f, chunks[0], app);
    render_body(f, chunks[1], app);
    render_status(f, chunks[2], app);
    render_command(f, chunks[3], app);
}

fn render_header(f: &mut ratatui::Frame, area: Rect, _app: &App) {
    let logo_lines: Vec<&str> = LOGO.lines().collect();
    let logo_text: Vec<Line> = logo_lines
        .iter()
        .map(|l| Line::from(Span::raw(*l)))
        .collect();
    let logo = Paragraph::new(logo_text).block(Block::default().borders(Borders::NONE));

    let title = Paragraph::new("dropwire v0.2.0")
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
        .block(Block::default().borders(Borders::NONE));

    let chunks = Layout::default()
        .direction(LayoutDirection::Vertical)
        .constraints([
            Constraint::Length(logo_lines.len() as u16),
            Constraint::Length(1),
        ])
        .split(area);

    f.render_widget(logo, chunks[0]);
    f.render_widget(title, chunks[1]);
}

fn render_body(f: &mut ratatui::Frame, area: Rect, app: &App) {
    match app.screen {
        Screen::Empty => render_empty(f, area),
        Screen::Transfers => render_transfers(f, area, app),
        Screen::Error => render_error(f, area, app),
    }
}

fn render_empty(f: &mut ratatui::Frame, area: Rect) {
    let text = vec![
        Line::from(""),
        Line::from(Span::raw("No transfers yet.")),
        Line::from(""),
        Line::from(Span::styled(
            "Type \"/\" to open the command palette.",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            "Type \"/send <path>\" to send a file or folder.",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            "Type \"/receive <ticket>\" to download a transfer.",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            "Press \"?\" for help.",
            Style::default().fg(MUTED),
        )),
        Line::from(""),
    ];
    let p = Paragraph::new(text)
        .block(Block::default().borders(Borders::NONE))
        .alignment(Alignment::Left);
    f.render_widget(p, area);
}

fn render_transfers(f: &mut ratatui::Frame, area: Rect, app: &App) {
    let outgoing: Vec<&Transfer> = app
        .transfers
        .iter()
        .filter(|t| matches!(t.direction, Direction::Outgoing))
        .collect();
    let incoming: Vec<&Transfer> = app
        .transfers
        .iter()
        .filter(|t| matches!(t.direction, Direction::Incoming))
        .collect();

    let has_outgoing = !outgoing.is_empty();
    let has_incoming = !incoming.is_empty();

    let constraints: Vec<Constraint> = match (has_outgoing, has_incoming) {
        (true, true) => {
            let mut c = vec![Constraint::Length(1)];
            c.push(Constraint::Length((outgoing.len() * 4 + 2) as u16));
            c.push(Constraint::Length(1));
            c.push(Constraint::Length((incoming.len() * 4 + 2) as u16));
            c
        }
        (true, false) => vec![
            Constraint::Length(1),
            Constraint::Length((outgoing.len() * 4 + 2) as u16),
            Constraint::Min(0),
        ],
        (false, true) => vec![
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length((incoming.len() * 4 + 2) as u16),
        ],
        (false, false) => vec![Constraint::Min(0)],
    };

    let chunks = Layout::default()
        .direction(LayoutDirection::Vertical)
        .constraints(constraints)
        .split(area);

    let mut idx = 0;
    if has_outgoing {
        let label = Paragraph::new("SENDING")
            .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
            .block(Block::default().borders(Borders::NONE));
        f.render_widget(label, chunks[idx]);
        idx += 1;
        let transfer_chunks = Layout::default()
            .direction(LayoutDirection::Vertical)
            .constraints(
                outgoing
                    .iter()
                    .map(|_| Constraint::Length(4))
                    .collect::<Vec<_>>(),
            )
            .split(chunks[idx]);
        idx += 1;
        for (i, t) in outgoing.iter().enumerate() {
            render_transfer(f, transfer_chunks[i], t, app.selected_transfer == i);
        }
    }

    if has_incoming {
        let label = Paragraph::new("INCOMING")
            .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
            .block(Block::default().borders(Borders::NONE));
        f.render_widget(label, chunks[idx]);
        idx += 1;
        let transfer_chunks = Layout::default()
            .direction(LayoutDirection::Vertical)
            .constraints(
                incoming
                    .iter()
                    .map(|_| Constraint::Length(4))
                    .collect::<Vec<_>>(),
            )
            .split(chunks[idx]);
        idx += 1;
        for (i, t) in incoming.iter().enumerate() {
            render_transfer(f, transfer_chunks[i], t, app.selected_transfer == i);
        }
    }

    if !has_outgoing && !has_incoming {
        let p = Paragraph::new("No transfers.")
            .style(Style::default().fg(MUTED))
            .block(Block::default().borders(Borders::NONE));
        f.render_widget(p, chunks[0]);
    }
}

fn render_transfer(f: &mut ratatui::Frame, area: Rect, transfer: &Transfer, selected: bool) {
    let direction_char = match transfer.direction {
        Direction::Outgoing => "↑",
        Direction::Incoming => "↓",
    };
    let link_str = match transfer.link_type {
        LinkType::Direct => "[DIRECT]",
        LinkType::Relay => "[RELAY]",
    };

    let (total, done): (u64, u64) = transfer
        .files
        .iter()
        .fold((0, 0), |(t, d), f| (t + f.size, d + f.transferred));

    let pct = if total > 0 { done * 100 / total } else { 0 };

    let status_style = match transfer.status {
        Status::Complete => Style::default().fg(STATUS_GREEN),
        Status::Active => Style::default().fg(STATUS_YELLOW),
        Status::Failed => Style::default().fg(STATUS_RED),
        Status::Waiting => Style::default().fg(MUTED),
        Status::Queued => Style::default().fg(MUTED),
    };

    let now = Instant::now();
    let speed = transfer
        .speed_samples
        .iter()
        .filter(|(ts, _)| now.duration_since(*ts) <= Duration::from_secs(2))
        .map(|(_, b)| b)
        .sum::<u64>()
        / 2;
    let speed_str = if speed > 0 {
        format!("{} /s", human(speed))
    } else {
        "-".to_string()
    };

    let primary = transfer.files.first();
    let name = primary.map(|f| f.name.as_str()).unwrap_or("");
    let size_str = primary
        .map(|f| human(f.size))
        .unwrap_or_else(|| "-".to_string());

    let border_style = if selected {
        Style::default().fg(ACCENT)
    } else {
        Style::default()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.height < 4 {
        return;
    }

    let progress_width = min(20, inner.width.saturating_sub(40) as usize);
    let progress = if total > 0 {
        let filled = (pct * progress_width as u64) / 100;
        let empty = progress_width.saturating_sub(filled as usize);
        format!(
            "[{}{}] {:>3}%",
            "█".repeat(filled as usize),
            " ".repeat(empty),
            pct
        )
    } else {
        "[          ]   0%".to_string()
    };

    let line1 = format!(
        "{} {}  {}  {}  {}  {}",
        direction_char, name, link_str, progress, speed_str, size_str
    );
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(line1, status_style))),
        Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: 1,
        },
    );

    if inner.height >= 2 && primary.is_some() {
        let file = primary.unwrap();
        let remaining = file.size.saturating_sub(file.transferred);
        let eta_secs = if speed > 0 { remaining / speed } else { 0 };
        let line2 = format!(
            "   {}/{}   {} left   {}",
            human(file.transferred),
            human(file.size),
            if eta_secs > 0 {
                format!("{eta_secs}s")
            } else {
                "-".to_string()
            },
            match transfer.status {
                Status::Waiting => "waiting for accept…",
                Status::Active => "transferring…",
                Status::Complete => "complete",
                Status::Failed => "failed",
                Status::Queued => "queued",
            }
        );
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(line2, Style::default().fg(MUTED)))),
            Rect {
                x: inner.x,
                y: inner.y + 1,
                width: inner.width,
                height: 1,
            },
        );
    }

    if inner.height >= 3 {
        let samples: Vec<(Instant, u64)> = transfer.speed_samples.iter().cloned().collect();
        let graph = speed_graph(&samples, inner.width.saturating_sub(4) as usize);
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("speed: {graph}"),
                Style::default().fg(MUTED),
            ))),
            Rect {
                x: inner.x,
                y: inner.y + 2,
                width: inner.width,
                height: 1,
            },
        );
    }

    if inner.height >= 4 {
        match transfer.direction {
            Direction::Outgoing => {
                if let Some(ticket) = &transfer.ticket {
                    let line4 = format!("code: {} [copy]", short_ticket(ticket));
                    f.render_widget(
                        Paragraph::new(Line::from(Span::raw(line4))),
                        Rect {
                            x: inner.x,
                            y: inner.y + 3,
                            width: inner.width,
                            height: 1,
                        },
                    );
                }
                if let Some(secret) = &transfer.secret_hex {
                    let display = if transfer.reveal_secret {
                        format!("secret: {} [hide]", secret)
                    } else {
                        "secret: ••••••••••••••••  [ reveal ]".to_string()
                    };
                    f.render_widget(
                        Paragraph::new(Line::from(Span::raw(display))),
                        Rect {
                            x: inner.x,
                            y: inner.y + 4.min(inner.height.saturating_sub(1)),
                            width: inner.width,
                            height: 1,
                        },
                    );
                }
            }
            Direction::Incoming => {
                if matches!(transfer.status, Status::Waiting) {
                    let line4 = "  [ A ]ccept   [ D ]ecline";
                    f.render_widget(
                        Paragraph::new(Line::from(Span::styled(
                            line4,
                            Style::default().fg(STATUS_YELLOW),
                        ))),
                        Rect {
                            x: inner.x,
                            y: inner.y + 3,
                            width: inner.width,
                            height: 1,
                        },
                    );
                }
            }
        }
    }
}

fn render_error(f: &mut ratatui::Frame, area: Rect, app: &App) {
    let message = app.error.as_deref().unwrap_or("unknown error");
    let lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("[!] ", Style::default().fg(STATUS_RED)),
            Span::raw(message),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Press any key to dismiss.",
            Style::default().fg(MUTED),
        )),
    ];
    let p = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(STATUS_RED)),
        )
        .alignment(Alignment::Center);
    f.render_widget(p, area);
}

fn render_status(f: &mut ratatui::Frame, area: Rect, app: &App) {
    let msg = app.status_message.as_deref().unwrap_or("");
    let p = Paragraph::new(Span::styled(msg, Style::default().fg(MUTED)))
        .block(Block::default().borders(Borders::NONE));
    f.render_widget(p, area);
}

fn render_command(f: &mut ratatui::Frame, area: Rect, app: &App) {
    if app.show_popup {
        let popup_height = min(8, area.height.saturating_sub(1));
        let popup_area = Rect {
            x: area.x,
            y: area.y.saturating_sub(popup_height),
            width: area.width,
            height: popup_height,
        };
        let input_area = Rect {
            x: area.x,
            y: area.y + popup_height,
            width: area.width,
            height: area.height.saturating_sub(popup_height),
        };
        render_command_popup(f, popup_area, app);
        render_command_input(f, input_area, app, true);
    } else {
        render_command_input(f, area, app, false);
    }
}

fn render_command_popup(f: &mut ratatui::Frame, area: Rect, app: &App) {
    let commands = vec![
        ("/send <path>", "send a file or folder"),
        ("/receive <ticket>", "download a transfer"),
        ("/help", "show this help"),
        ("/quit", "exit dropwire"),
    ];

    let items: Vec<ListItem> = commands
        .iter()
        .map(|(cmd, desc)| {
            let matches = app.popup_filter.is_empty()
                || cmd
                    .to_lowercase()
                    .contains(&app.popup_filter.to_lowercase())
                || desc
                    .to_lowercase()
                    .contains(&app.popup_filter.to_lowercase());
            if matches {
                ListItem::new(Line::from(vec![
                    Span::styled(*cmd, Style::default().fg(ACCENT)),
                    Span::raw("  "),
                    Span::styled(*desc, Style::default().fg(MUTED)),
                ]))
            } else {
                ListItem::new(Line::from(""))
            }
        })
        .collect();

    let list = List::new(items).block(Block::default().borders(Borders::ALL).title(Span::styled(
        "COMMAND PALETTE",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    f.render_widget(list, area);
}

fn render_command_input(f: &mut ratatui::Frame, area: Rect, app: &App, in_popup: bool) {
    let prompt = if app.asking_secret {
        "secret: "
    } else {
        "COMMAND: "
    };
    let display = if app.asking_secret {
        "•".repeat(app.secret_input.len())
    } else {
        app.command.as_str().to_string()
    };

    let line = format!("{prompt}{display}");
    let input =
        Paragraph::new(Line::from(Span::raw(line))).block(Block::default().borders(Borders::ALL));

    let hint = if app.asking_secret {
        "Enter: submit   Esc: cancel"
    } else if in_popup {
        "Tab: complete   Enter: run   Esc: close"
    } else {
        "/: palette   q: quit   ?: help"
    };

    let chunks = Layout::default()
        .direction(LayoutDirection::Horizontal)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(hint.len() as u16 + 2),
        ])
        .split(area);

    f.render_widget(input, chunks[0]);
    f.render_widget(
        Paragraph::new(Span::styled(hint, Style::default().fg(MUTED))),
        chunks[1],
    );
}
