//! Interactive terminal UI for dropwire (Option B — single column).
//!
//! Layout:
//!   header : block-letter DROPWIRE logo + title
//!   body   : welcome panel / send-code panel / transfer cards
//!   status : one line
//!   input  : "> " prompt, pinned at the bottom
//!
//! All transfer logic delegates to `dropwire-core`. This module handles
//! terminal rendering, input, and orchestration only.

use anyhow::{Context, Result};
use arboard::Clipboard;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use dropwire_core::{
    ALPN, Entry, IgnoreRules, collect_files, human, read_file_data, receive_handshake,
    serve_incoming,
};
use hex::encode as hex_encode;
use iroh::{
    Endpoint, RelayMap, RelayMode, RelayUrl,
    endpoint::{Connection, Incoming, IncomingAddr, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction as LayoutDirection, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
};
use std::collections::VecDeque;
use std::io::Stdout;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;

/// The banner logo is exactly 62 columns wide and 6 rows tall (block letters).
const LOGO_HEIGHT: usize = 6;

/// The logo artwork, verbatim.
const LOGO_LINES: [&str; LOGO_HEIGHT] = [
    "██████╗ ██████╗  ██████╗ ██████╗ ██╗    ██╗██╗██████╗ ███████╗",
    "██╔══██╗██╔══██╗██╔═══██╗██╔══██╗██║    ██║██║██╔══██╗██╔════╝",
    "██║  ██║██████╔╝██║   ██║██████╔╝██║ █╗ ██║██║██████╔╝█████╗",
    "██║  ██║██╔══██╗██║   ██║██╔═══╝ ██║███╗██║██║██╔══██╗██╔══╝",
    "██████╔╝██║  ██║╚██████╔╝██║     ╚███╔███╔╝██║██║  ██║███████╗",
    "╚═════╝ ╚═╝  ╚═╝ ╚═════╝ ╚═╝      ╚══╝╚══╝ ╚═╝╚═╝  ╚═╝╚══════╝",
];

/// Build the banner logo. Returns one String per row (6 rows, or 1 when compact).
fn logo_lines(compact: bool) -> Vec<String> {
    if compact {
        return vec!["DROPWIRE".to_string()];
    }
    LOGO_LINES.iter().map(|s| (*s).to_string()).collect()
}

/// Codes expire after this duration (no rendezvous / PAKE yet).
const CODE_EXPIRY: Duration = Duration::from_hours(1);

const PALETTE_COMMANDS: &[(&str, &str)] = &[
    ("/send <path>", "send a file or folder"),
    ("/receive <ticket>", "receive a transfer"),
    ("/help", "show help"),
    ("/quit", "exit dropwire"),
];

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const STATUS_GREEN: Color = Color::Green;
const STATUS_YELLOW: Color = Color::Yellow;
const STATUS_RED: Color = Color::Red;

const GRADIENT: [Color; 6] = [
    Color::Cyan,
    Color::LightCyan,
    Color::Blue,
    Color::LightBlue,
    Color::Magenta,
    Color::LightMagenta,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Incoming,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkType {
    Direct,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Waiting,
    Complete,
    Failed,
}

#[derive(Clone, Debug)]
struct TransferFile {
    name: String,
    size: u64,
    transferred: u64,
    status: Status,
}

#[derive(Clone, Debug)]
struct Transfer {
    id: u64,
    direction: Direction,
    files: Vec<TransferFile>,
    status: Status,
    link_type: LinkType,
    error: Option<String>,
    speed_samples: VecDeque<(Instant, u64)>,
    accept_tx: Option<mpsc::UnboundedSender<bool>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Normal,
    Command,
}

#[derive(Clone, Debug)]
struct App {
    mode: Mode,
    command: String,
    palette_sel: usize,
    transfers: Vec<Transfer>,
    next_id: u64,
    selected_transfer: usize,
    status: String,
    error: Option<String>,
    ticket: Option<String>,
    secret_hex: Option<String>,
    asking_secret: bool,
    secret_input: String,
    copy_notice: Option<(String, Instant)>,
    show_help: bool,
}

impl App {
    fn new() -> Self {
        Self {
            mode: Mode::Normal,
            command: String::new(),
            palette_sel: 0,
            transfers: Vec::new(),
            next_id: 0,
            selected_transfer: 0,
            status: String::new(),
            error: None,
            ticket: None,
            secret_hex: None,
            asking_secret: false,
            secret_input: String::new(),
            copy_notice: None,
            show_help: false,
        }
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
pub async fn run_tui() -> Result<()> {
    let panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        panic_hook(info);
    }));

    let mut app = App::new();
    let mut terminal = setup_terminal()?;
    let result = run_app_inner(&mut terminal, &mut app).await;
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
    let (net_event_tx, mut net_event_rx) = mpsc::unbounded_channel::<NetEvent>();

    loop {
        terminal.draw(|f| render_ui(f, app))?;

        if event::poll(Duration::from_millis(50))?
            && let Event::Key(key) = event::read()?
            && handle_key(key, app, &net_event_tx).await?
        {
            break;
        }

        while let Ok(event) = net_event_rx.try_recv() {
            handle_net_event(event, app)?;
        }

        // Clear transient copy notices.
        let expired = app
            .copy_notice
            .as_ref()
            .map(|(_, when)| when.elapsed() > Duration::from_secs(2))
            .unwrap_or(false);
        if expired {
            app.copy_notice = None;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Ok(())
}

async fn handle_key(
    key: KeyEvent,
    app: &mut App,
    net_event_tx: &mpsc::UnboundedSender<NetEvent>,
) -> Result<bool> {
    // Windows emits both Press and Release for every key; only act on Press.
    if key.kind != KeyEventKind::Press {
        return Ok(false);
    }

    // Ctrl+C always quits.
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
        return Ok(true);
    }

    // Ctrl+Y copies the send ticket to the clipboard.
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('y') {
        if let Some(ticket) = app.ticket.as_deref().filter(|t| !t.is_empty()) {
            let copied = copy_to_clipboard(ticket).is_ok();
            let msg = if copied {
                "ticket copied to clipboard".to_string()
            } else {
                "clipboard unavailable — select the ticket to copy".to_string()
            };
            app.copy_notice = Some((msg, Instant::now()));
        }
        return Ok(false);
    }

    // While typing the receive secret: capture hidden input.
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
                            return Ok(false);
                        }
                    };
                    let dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    let event_tx = net_event_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = receive_task(ticket, secret_bytes, dir, event_tx).await {
                            eprintln!("receive error: {e:#}");
                        }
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
                app.mode = Mode::Normal;
            }
            KeyCode::Char(c) => {
                app.secret_input.push(c);
            }
            _ => {}
        }
        return Ok(false);
    }

    // While the command palette is open.
    if app.mode == Mode::Command {
        let filtered = filtered_commands(app);
        match key.code {
            KeyCode::Esc => {
                app.mode = Mode::Normal;
                app.command.clear();
                app.palette_sel = 0;
            }
            KeyCode::Enter => {
                let cmd = app.command.trim().to_string();
                app.mode = Mode::Normal;
                app.command.clear();
                app.palette_sel = 0;
                if !cmd.is_empty() {
                    let event_tx = net_event_tx.clone();
                    return execute_command(cmd, app, event_tx).await;
                }
            }
            KeyCode::Tab => {
                // Tab runs the highlighted command (same as Enter).
                if let Some((cmd, _)) = filtered.get(app.palette_sel) {
                    let cmd = cmd.to_string();
                    app.mode = Mode::Normal;
                    app.command.clear();
                    app.palette_sel = 0;
                    let event_tx = net_event_tx.clone();
                    return execute_command(cmd, app, event_tx).await;
                }
            }
            KeyCode::Up => {
                if !filtered.is_empty() {
                    app.palette_sel = (app.palette_sel + filtered.len() - 1) % filtered.len();
                }
            }
            KeyCode::Down => {
                if !filtered.is_empty() {
                    app.palette_sel = (app.palette_sel + 1) % filtered.len();
                }
            }
            KeyCode::Backspace => {
                if app.command.len() > 1 {
                    // Keep the leading "/".
                    app.command.pop();
                }
                app.palette_sel = 0;
            }
            KeyCode::Char(c) => {
                app.command.push(c);
                app.palette_sel = 0;
            }
            _ => {}
        }
        return Ok(false);
    }

    // Normal mode.
    if app.show_help {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => app.show_help = false,
            _ => {}
        }
        return Ok(false);
    }
    match key.code {
        KeyCode::Char('/') => {
            app.mode = Mode::Command;
            app.command = "/".to_string();
            app.palette_sel = 0;
        }
        KeyCode::Char('q') => {
            return Ok(true);
        }
        KeyCode::Char('?') => {
            app.show_help = true;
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
                let event_tx = net_event_tx.clone();
                return execute_command(cmd, app, event_tx).await;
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

fn filtered_commands(app: &App) -> Vec<(&'static str, &'static str)> {
    let filter = app.command.trim_start_matches('/');
    let filter = filter.to_lowercase();
    if filter.is_empty() {
        return PALETTE_COMMANDS.to_vec();
    }
    PALETTE_COMMANDS
        .iter()
        .copied()
        .filter(|(cmd, _)| {
            let first = cmd
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('/');
            first.to_lowercase().starts_with(&filter)
        })
        .collect()
}

async fn execute_command(
    cmd: String,
    app: &mut App,
    net_event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<bool> {
    let cmd = cmd.trim_start_matches('/');

    match cmd {
        "quit" | "q" => return Ok(true),
        "help" => {
            app.show_help = true;
            return Ok(false);
        }
        _ => {}
    }

    if let Some(path) = cmd.strip_prefix("send ") {
        let path = path.trim();
        if path.is_empty() {
            app.error = Some("usage: /send <path>".to_string());
            return Ok(false);
        }
        let send_path = PathBuf::from(path);

        if !send_path.exists() {
            app.error = Some(format!("{path} does not exist"));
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
            return Ok(false);
        }

        let mut s = [0u8; 16];
        getrandom::fill(&mut s).context("failed to generate secret")?;
        app.secret_hex = Some(hex_encode(s));

        let event_tx = net_event_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = send_task(send_paths, s, event_tx).await {
                eprintln!("send error: {e:#}");
            }
        });
        app.status = "preparing send…".to_string();
        Ok(false)
    } else if let Some(ticket) = cmd.strip_prefix("receive ") {
        let ticket = ticket.trim();
        if ticket.is_empty() {
            app.error = Some("usage: /receive <ticket>".to_string());
            return Ok(false);
        }
        app.ticket = Some(ticket.to_string());
        app.asking_secret = true;
        app.secret_input.clear();
        app.status = "enter secret (hidden):".to_string();
        Ok(false)
    } else {
        app.error = Some(format!("unknown command: {cmd}"));
        Ok(false)
    }
}

fn copy_to_clipboard(text: &str) -> Result<(), arboard::Error> {
    let mut clipboard = Clipboard::new()?;
    clipboard.set_text(text.to_string())?;
    Ok(())
}

fn handle_net_event(event: NetEvent, app: &mut App) -> Result<()> {
    match event {
        NetEvent::TicketReady { ticket, secret_hex } => {
            app.ticket = Some(ticket);
            app.secret_hex = Some(secret_hex);
            app.status = "Sending… waiting for connections.".to_string();
        }
        NetEvent::IncomingConnection {
            id,
            files,
            link_type,
            accept_tx,
        } => {
            let transfer_files: Vec<TransferFile> = files
                .iter()
                .map(|e| TransferFile {
                    name: e.name.clone(),
                    size: e.size,
                    transferred: 0,
                    status: Status::Waiting,
                })
                .collect();
            let total_size: u64 = files.iter().map(|e| e.size).sum();
            app.status = format!("incoming: {} files, {}", files.len(), human(total_size));
            app.transfers.push(Transfer {
                id,
                direction: Direction::Incoming,
                files: transfer_files,
                status: Status::Waiting,
                link_type,
                error: None,
                speed_samples: VecDeque::new(),
                accept_tx: Some(accept_tx),
            });
            app.next_id = app.next_id.wrapping_add(1);
        }
        NetEvent::TransferComplete { id } => {
            app.ticket = None;
            app.secret_hex = None;
            if let Some(t) = app.transfers.iter_mut().find(|t| t.id == id) {
                t.status = Status::Complete;
                for f in &mut t.files {
                    f.status = Status::Complete;
                }
            }
            app.status = "transfer complete".to_string();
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
        }
    }
    Ok(())
}

// --- Background network tasks ---

/// Send task: bind endpoint, advertise a ticket, accept connections
/// concurrently, serve each via dropwire-core, stop after one success.
/// Codes expire after CODE_EXPIRY even if no connection arrives.
async fn send_task(
    files: Vec<(PathBuf, String)>,
    secret: [u8; 16],
    event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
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
    let endpoint = builder
        .bind()
        .await
        .context("failed to bind iroh endpoint")?;

    let ticket = EndpointTicket::new(endpoint.addr());
    let ticket_str = ticket.to_string();
    let secret_hex = hex_encode(secret);

    let _ = event_tx.send(NetEvent::TicketReady {
        ticket: ticket_str.clone(),
        secret_hex,
    });

    let started_at = Instant::now();
    let confirmed = Arc::new(AtomicBool::new(false));
    let mut join_set = JoinSet::new();

    // Accept connections concurrently, re-checking expiry between accepts.
    while !confirmed.load(Ordering::Relaxed) {
        if started_at.elapsed() > CODE_EXPIRY {
            let _ = event_tx.send(NetEvent::TransferFailed {
                id: 0,
                error: "code expired".to_string(),
            });
            break;
        }
        let incoming = match timeout(Duration::from_secs(1), endpoint.accept()).await {
            Ok(Some(i)) => i,
            Ok(None) => break,
            Err(_) => continue, // accept timed out; loop re-checks expiry
        };

        let confirmed = confirmed.clone();
        let event_tx_after = event_tx.clone();
        let files = files.clone();
        join_set.spawn(async move {
            let result = serve_connection(incoming, &secret, files).await;
            if result.unwrap_or(false) {
                confirmed.store(true, Ordering::Relaxed);
                let _ = event_tx_after.send(NetEvent::TransferComplete { id: 0 });
            } else {
                let _ = event_tx_after.send(NetEvent::TransferFailed {
                    id: 0,
                    error: "delivery unconfirmed".to_string(),
                });
            }
        });
    }

    drop(join_set);
    endpoint.close().await;
    Ok(())
}

/// Serve one sender connection using dropwire-core's serve_incoming.
/// Returns Ok(true) only after the receiver confirms with "ok".
async fn serve_connection(
    incoming: Incoming,
    secret: &[u8; 16],
    files: Vec<(PathBuf, String)>,
) -> Result<bool> {
    let _link_type = match incoming.remote_addr() {
        IncomingAddr::Ip(_) => LinkType::Direct,
        IncomingAddr::Relay { .. } => LinkType::Relay,
        _ => LinkType::Direct,
    };

    let conn = incoming.await.context("incoming connection dropped")?;
    let confirmed = serve_incoming(conn, secret, files).await?;
    Ok(confirmed)
}

/// Receive task: connect to ticket, authenticate, read manifest,
/// wait for accept/decline from UI, transfer data if accepted.
async fn receive_task(
    ticket: String,
    secret: [u8; 16],
    dir: PathBuf,
    event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
    let endpoint = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .context("failed to bind iroh endpoint")?;

    let ticket_parsed: EndpointTicket = ticket.parse().context("invalid ticket")?;

    let (conn, mut tx, mut rx, entries) =
        receive_handshake(&endpoint, &ticket_parsed, &secret).await?;

    let link_type_str = detect_link_type(&conn, &ticket_parsed);
    let link_type = if link_type_str == "relayed" {
        LinkType::Relay
    } else {
        LinkType::Direct
    };

    let (accept_tx, mut accept_rx) = mpsc::unbounded_channel::<bool>();

    let _ = event_tx.send(NetEvent::IncomingConnection {
        id: 0,
        files: entries.clone(),
        link_type,
        accept_tx,
    });

    // Wait for accept/decline from UI.
    let accepted = matches!(accept_rx.recv().await, Some(true));

    if accepted {
        tx.write_all(b"Y").await?;
        tx.flush().await?;
        let saved = read_file_data(&mut rx, &entries, &dir).await?;
        let _saved_names: Vec<String> = saved
            .iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
            })
            .collect();
        let _ = event_tx.send(NetEvent::TransferComplete { id: 0 });
        // Confirm delivery to the sender.
        tx.write_all(b"ok").await?;
        tx.finish()?;
        let _ = timeout(Duration::from_secs(5), tx.stopped()).await;
    } else {
        tx.write_all(b"N").await?;
        tx.flush().await?;
    }

    conn.close(0u32.into(), b"done");
    endpoint.close().await;

    Ok(())
}

/// Detect whether a connection is direct, relayed, or unknown.
fn detect_link_type(conn: &Connection, ticket: &EndpointTicket) -> &'static str {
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
            found = Some(if relayed && !direct {
                "relayed"
            } else {
                "direct"
            });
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
}

// --- Rendering ---

fn render_ui(f: &mut Frame, app: &App) {
    let size = f.size();
    let compact = size.width < 70;

    let logo_h = if compact { 1 } else { LOGO_HEIGHT as u16 };
    let filtered = if app.mode == Mode::Command {
        filtered_commands(app)
    } else {
        Vec::new()
    };
    let popup_h: u16 = if app.mode == Mode::Command {
        (filtered.len() as u16 + 2).clamp(2, 8)
    } else {
        0
    };
    let chunks = Layout::default()
        .direction(LayoutDirection::Vertical)
        .constraints([
            Constraint::Length(logo_h + 2), // logo + title
            Constraint::Min(0),             // body
            Constraint::Length(popup_h),    // palette
            Constraint::Length(1),          // status
            Constraint::Length(1),          // input (full width)
            Constraint::Length(1),          // hints (below input)
        ])
        .split(size);

    render_header(f, chunks[0], app, compact);
    if app.show_help {
        render_help(f, chunks[1], app);
    } else {
        render_body(f, chunks[1], app);
    }
    if app.mode == Mode::Command {
        render_command_popup(f, chunks[2], app, &filtered);
    }
    render_status(f, chunks[3], app);
    render_input(f, chunks[4], app);
    render_hints(f, chunks[5], app);
}

fn render_header(f: &mut Frame, area: Rect, _app: &App, compact: bool) {
    let lines = logo_lines(compact);
    let mut logo_spans: Vec<Line> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let color = GRADIENT[i % GRADIENT.len()];
        logo_spans.push(Line::from(Span::styled(
            line.as_str(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
    }
    let logo = Paragraph::new(logo_spans).block(Block::default().borders(Borders::NONE));

    let title = Paragraph::new("dropwire v0.2.0")
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
        .block(Block::default().borders(Borders::NONE));

    if compact {
        let inner = Layout::default()
            .direction(LayoutDirection::Horizontal)
            .constraints([Constraint::Length(10), Constraint::Min(0)])
            .split(area);
        f.render_widget(logo, inner[0]);
        f.render_widget(title, inner[1]);
    } else {
        let inner = Layout::default()
            .direction(LayoutDirection::Vertical)
            .constraints([
                Constraint::Length(lines.len() as u16),
                Constraint::Length(1),
            ])
            .split(area);
        f.render_widget(logo, inner[0]);
        f.render_widget(title, inner[1]);
    }
}

fn render_body(f: &mut Frame, area: Rect, app: &App) {
    if app.error.is_some() {
        render_error(f, area, app);
        return;
    }
    let has_ticket = app.ticket.is_some();
    let has_transfers = !app.transfers.is_empty();

    if !has_ticket && !has_transfers {
        render_welcome(f, area);
        return;
    }

    if has_ticket {
        render_ticket(f, area, app);
    }
    if has_transfers {
        render_transfers(f, area, app);
    }
}

fn render_welcome(f: &mut Frame, area: Rect) {
    let x_pad = area.width.saturating_sub(56) / 2;
    let inner = Rect {
        x: area.x + x_pad.min(area.width),
        y: area.y,
        width: area.width.saturating_sub(x_pad * 2),
        height: area.height,
    };
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            "Send files straight to another computer.",
            Style::default().fg(MUTED),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "/send <path>",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("   send a file or folder")),
        Line::from(Span::styled(
            "/receive <ticket>",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("   receive a transfer")),
        Line::from(Span::styled(
            "/help",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("   show this help")),
        Line::from(Span::styled(
            "/quit",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw("   exit dropwire")),
        Line::from(""),
        Line::from(Span::styled(
            "A / D accept or decline an incoming transfer.",
            Style::default().fg(MUTED),
        )),
        Line::from(""),
        Line::from(""),
    ];
    let p = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED)),
        )
        .alignment(Alignment::Center);
    f.render_widget(p, inner);
}

fn render_ticket(f: &mut Frame, area: Rect, app: &App) {
    let ticket = app.ticket.as_deref().unwrap_or("");
    let secret = app.secret_hex.as_deref().unwrap_or("");

    // Wrap the ticket across multiple lines so the full value is visible.
    let wrap_width = (area.width as usize).saturating_sub(10);
    let wrapped: Vec<String> = wrap_text(ticket, wrap_width);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "SEND CODE — give this to the receiver",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    for w in &wrapped {
        lines.push(Line::from(Span::styled(
            format!("ticket: {w}"),
            Style::default().fg(ACCENT),
        )));
    }
    lines.push(Line::from(Span::styled(
        format!("secret: {secret}"),
        Style::default().fg(ACCENT),
    )));
    lines.push(Line::from(""));
    let hint = if app.copy_notice.is_some() {
        app.copy_notice
            .as_ref()
            .map(|(m, _)| m.as_str())
            .unwrap_or("")
    } else {
        "Ctrl+Y: copy ticket   expires in ~1 hour   stops after this transfer"
    };
    lines.push(Line::from(Span::styled(hint, Style::default().fg(MUTED))));

    let p = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
    );
    f.render_widget(p, area);
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let end = (start + width).min(bytes.len());
        out.push(String::from_utf8_lossy(&bytes[start..end]).to_string());
        start = end;
    }
    out
}

fn render_transfers(f: &mut Frame, area: Rect, app: &App) {
    let incoming: Vec<&Transfer> = app
        .transfers
        .iter()
        .filter(|t| matches!(t.direction, Direction::Incoming))
        .collect();

    if incoming.is_empty() {
        return;
    }

    let card_h: u16 = 5;
    let label = Paragraph::new("INCOMING")
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
        .block(Block::default().borders(Borders::NONE));
    let chunks = Layout::default()
        .direction(LayoutDirection::Vertical)
        .constraints(
            std::iter::once(Constraint::Length(1))
                .chain(std::iter::repeat_n(
                    Constraint::Length(card_h),
                    incoming.len(),
                ))
                .chain(std::iter::once(Constraint::Min(0)))
                .collect::<Vec<_>>(),
        )
        .split(area);

    f.render_widget(label, chunks[0]);
    for (i, t) in incoming.iter().enumerate() {
        render_transfer(f, chunks[i + 1], t, app.selected_transfer == i);
    }
}

fn render_transfer(f: &mut Frame, area: Rect, transfer: &Transfer, selected: bool) {
    let direction_char = match transfer.direction {
        Direction::Incoming => "↓",
    };
    let link_str = match transfer.link_type {
        LinkType::Direct => "direct",
        LinkType::Relay => "relay",
    };

    let (total, done): (u64, u64) = transfer
        .files
        .iter()
        .fold((0, 0), |(t, d), f| (t + f.size, d + f.transferred));

    let pct = if total > 0 {
        done.saturating_mul(100).saturating_div(total)
    } else {
        0
    };

    let status_style = match transfer.status {
        Status::Complete => Style::default().fg(STATUS_GREEN),
        Status::Failed => Style::default().fg(STATUS_RED),
        Status::Waiting => Style::default().fg(MUTED),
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

    if inner.height < 3 {
        return;
    }

    let line1 = format!(
        "{} {}  [{}]  {:>3}%  {}  {}",
        direction_char, name, link_str, pct, speed_str, size_str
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

    if inner.height >= 2 {
        let remaining = primary
            .map(|f| f.size.saturating_sub(f.transferred))
            .unwrap_or(0);
        let eta_secs = if speed > 0 {
            remaining.saturating_div(speed)
        } else {
            0
        };
        let eta = if eta_secs > 0 {
            format!("{eta_secs}s left")
        } else {
            "-".to_string()
        };
        let transferred = primary
            .map(|f| human(f.transferred))
            .unwrap_or_else(|| "-".to_string());
        let line2 = format!(
            "   {}/{}   {}   {}",
            transferred,
            size_str,
            eta,
            match transfer.status {
                Status::Waiting => "waiting for accept…",
                Status::Complete => "complete",
                Status::Failed => "failed",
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

    if inner.height >= 4 && matches!(transfer.status, Status::Waiting) {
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

fn render_error(f: &mut Frame, area: Rect, app: &App) {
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

fn render_command_popup(
    f: &mut Frame,
    area: Rect,
    app: &App,
    filtered: &[(&'static str, &'static str)],
) {
    if area.height == 0 {
        return;
    }
    let items: Vec<ListItem> = filtered
        .iter()
        .enumerate()
        .map(|(i, (cmd, desc))| {
            let style = if i == app.palette_sel {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(vec![
                Span::styled(*cmd, style),
                Span::raw("  "),
                Span::styled(*desc, Style::default().fg(MUTED)),
            ]))
        })
        .collect();

    let list = List::new(items).block(Block::default().borders(Borders::ALL).title(Span::styled(
        "COMMAND PALETTE",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    f.render_widget(list, area);
}

fn render_status(f: &mut Frame, area: Rect, app: &App) {
    let msg = if let Some((m, _)) = &app.copy_notice {
        m.as_str()
    } else if !app.status.is_empty() {
        app.status.as_str()
    } else {
        ""
    };
    let p = Paragraph::new(Span::styled(msg, Style::default().fg(MUTED)))
        .block(Block::default().borders(Borders::NONE));
    f.render_widget(p, area);
}

fn render_input(f: &mut Frame, area: Rect, app: &App) {
    let (prompt, display) = if app.asking_secret {
        ("secret: ".to_string(), "•".repeat(app.secret_input.len()))
    } else {
        ("> ".to_string(), app.command.clone())
    };
    let line = format!("{prompt}{display}");
    let input =
        Paragraph::new(Line::from(Span::raw(line))).block(Block::default().borders(Borders::ALL));
    // Full-width input box on its own row; hints are rendered on the row below.
    f.render_widget(input, area);
}

fn render_hints(f: &mut Frame, area: Rect, app: &App) {
    let hint = if app.show_help {
        "Esc / q: close help".to_string()
    } else if app.asking_secret {
        "Enter: submit   Esc: cancel".to_string()
    } else if app.mode == Mode::Command {
        "↑↓: navigate   Tab: run   Enter: run   Esc: close".to_string()
    } else {
        "/: palette   q: quit   ?: help".to_string()
    };
    let p = Paragraph::new(Span::styled(hint, Style::default().fg(MUTED)))
        .block(Block::default().borders(Borders::NONE));
    f.render_widget(p, area);
}

fn render_help(f: &mut Frame, area: Rect, _app: &App) {
    let items = [
        ("/send <path>", "send a file or folder"),
        ("/receive <ticket>", "receive a transfer"),
        ("/help", "show this help"),
        ("/quit", "exit dropwire"),
        ("A / D", "accept / decline incoming"),
    ];
    let list: Vec<ListItem> = items
        .iter()
        .map(|(cmd, desc)| {
            ListItem::new(Line::from(vec![
                Span::styled(
                    *cmd,
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(*desc, Style::default().fg(MUTED)),
            ]))
        })
        .collect();
    let list = List::new(list).block(Block::default().borders(Borders::ALL).title(Span::styled(
        "HELP",
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )));
    f.render_widget(list, area);
}

// --- messages between TUI loop and background network task ---

enum NetEvent {
    TicketReady {
        ticket: String,
        secret_hex: String,
    },
    IncomingConnection {
        id: u64,
        files: Vec<Entry>,
        link_type: LinkType,
        accept_tx: mpsc::UnboundedSender<bool>,
    },
    TransferComplete {
        id: u64,
    },
    TransferFailed {
        id: u64,
        error: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn press(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn release(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        }
    }

    fn run_handle_key(key: KeyEvent, app: &mut App, tx: &mpsc::UnboundedSender<NetEvent>) -> bool {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(handle_key(key, app, tx)).unwrap()
    }

    #[test]
    fn release_events_are_ignored() {
        let mut app = App::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        // A release should not open the palette or change state.
        assert!(!run_handle_key(
            release(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut app,
            &tx
        ));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.command.is_empty());
    }

    #[test]
    fn slash_opens_palette_with_leading_slash() {
        let mut app = App::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        assert!(!run_handle_key(
            press(KeyCode::Char('/'), KeyModifiers::NONE),
            &mut app,
            &tx
        ));
        assert_eq!(app.mode, Mode::Command);
        assert_eq!(app.command, "/");
    }

    #[test]
    fn palette_shows_all_commands_at_80x24() {
        let mut app = App::new();
        app.mode = Mode::Command;
        app.command = "/".to_string();
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render_ui(f, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let content: String = buffer.content.iter().map(|c| c.symbol()).collect();
        for (cmd, _) in PALETTE_COMMANDS {
            assert!(content.contains(cmd), "palette should show {cmd} at 80x24");
        }
    }

    #[test]
    fn palette_filters_on_first_word() {
        let mut app = App::new();
        app.mode = Mode::Command;
        app.command = "/se".to_string();
        let filtered = filtered_commands(&app);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, "/send <path>");
    }

    #[test]
    fn command_with_slash_is_recognized() {
        let mut app = App::new();
        app.command = "/help".to_string();
        let (tx, _rx) = mpsc::unbounded_channel();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt
            .block_on(execute_command(app.command.clone(), &mut app, tx))
            .unwrap();
        assert!(!result, "/help must not quit");
        assert!(
            app.show_help,
            "/help should be recognized and open the help panel"
        );
    }
}
