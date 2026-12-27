//! Interactive terminal UI for dropwire (Option B — single column).
//!
//! Layout: header at top, transfer list in the middle, status line,
//! command input at the bottom. "/" opens a command popup above the input.
//!
//! All transfer logic delegates to `dropwire-core`. This module handles
//! terminal rendering, input, and orchestration only.

use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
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
use iroh::Endpoint;
use iroh::endpoint::{Connection, Incoming, IncomingAddr, presets};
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

/// Exact ASCII logo — do not redraw.
const LOGO: &str = "\
╔╦╗╦═╗╔═╗╔═╗╦ ╦╦╦═╗╔═╗
 ║║╠╦╝║ ║╠═╝║║║║╠╦╝║╣
═╩╝╩╚═╚═╝╩  ╚╩╝╩╩╚═╚═╝";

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
    secret_hex: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Screen {
    Empty,
    Transfers,
    Error,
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
            secret_hex: None,
        }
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
    let (net_event_tx, mut net_event_rx) = mpsc::unbounded_channel::<NetEvent>();

    loop {
        terminal.draw(|f| render_ui(f, app))?;

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) => {
                    if handle_key(key, app, &net_event_tx).await? {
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

    Ok(())
}

async fn handle_key(
    key: KeyEvent,
    app: &mut App,
    net_event_tx: &mpsc::UnboundedSender<NetEvent>,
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
                    let event_tx = net_event_tx.clone();
                    return execute_command(cmd, app, event_tx).await;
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
async fn execute_command(
    cmd: String,
    app: &mut App,
    net_event_tx: mpsc::UnboundedSender<NetEvent>,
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
        app.secret_hex = Some(hex_encode(s));

        let event_tx = net_event_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = send_task(send_paths, s, event_tx).await {
                eprintln!("send error: {e:#}");
            }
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
        NetEvent::TicketReady { ticket, secret_hex } => {
            app.ticket = Some(ticket);
            app.secret_hex = Some(secret_hex);
            app.screen = Screen::Transfers;
            app.status_message = Some("Sending… waiting for connections.".to_string());
        }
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
// --- Background network tasks ---

/// Send task: bind endpoint, create ticket, accept connections, serve each via dropwire-core.
async fn send_task(
    files: Vec<(PathBuf, String)>,
    secret: [u8; 16],
    event_tx: mpsc::UnboundedSender<NetEvent>,
) -> Result<()> {
    let endpoint = Endpoint::builder(presets::N0)
        .alpns(vec![ALPN.to_vec()])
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

    loop {
        match endpoint.accept().await {
            Some(incoming) => {
                let event_tx = event_tx.clone();
                let files = files.clone();
                tokio::spawn(async move {
                    match serve_connection(incoming, &secret, files, event_tx.clone()).await {
                        Ok(true) => {
                            let _ = event_tx.send(NetEvent::TransferComplete { id: 0 });
                        }
                        Ok(false) => {
                            let _ = event_tx.send(NetEvent::TransferFailed {
                                id: 0,
                                error: "delivery unconfirmed".to_string(),
                            });
                        }
                        Err(e) => {
                            let _ = event_tx.send(NetEvent::TransferFailed {
                                id: 0,
                                error: e.to_string(),
                            });
                        }
                    }
                });
            }
            None => break,
        }
    }

    Ok(())
}

/// Serve one sender connection using dropwire-core's serve_incoming.
/// Returns Ok(true) only after the receiver confirms with "ok".
async fn serve_connection(
    incoming: Incoming,
    secret: &[u8; 16],
    files: Vec<(PathBuf, String)>,
    _event_tx: mpsc::UnboundedSender<NetEvent>,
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
    let accepted = match accept_rx.recv().await {
        Some(true) => true,
        _ => false,
    };

    if accepted {
        tx.write_all(&[b'Y']).await?;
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
        // Confirm delivery to the sender.
        tx.write_all(b"ok").await?;
        tx.flush().await?;
    } else {
        tx.write_all(&[b'N']).await?;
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
