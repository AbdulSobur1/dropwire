use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dropwire"))
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dropwire-e2e-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn wait_for<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    f()
}

/// Spawn the sender for a file, redirecting stdout/stderr to files in `dir`.
/// Returns the child (left running) plus the log paths.
fn start_sender(dir: &Path, file: &Path) -> Child {
    Command::new(bin())
        .arg("send")
        .arg(file)
        .stdout(Stdio::from(
            fs::File::create(dir.join("sender.out")).unwrap(),
        ))
        .stderr(Stdio::from(
            fs::File::create(dir.join("sender.err")).unwrap(),
        ))
        .spawn()
        .unwrap()
}

fn parse_ticket_secret(dir: &Path) -> Option<(String, String)> {
    let lines = fs::read_to_string(dir.join("sender.out")).ok()?;
    let ticket = lines
        .lines()
        .find(|l| l.starts_with("endpoint"))?
        .trim()
        .to_string();
    let secret = lines
        .lines()
        .rfind(|l| l.len() == 32 && l.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or("")
        .trim()
        .to_string();
    if ticket.is_empty() || secret.is_empty() {
        None
    } else {
        Some((ticket, secret))
    }
}

/// Parse `--json` sender output: a single line `{"ticket":"...","secret":"...",...}`.
fn parse_ticket_secret_json(dir: &Path) -> Option<(String, String)> {
    let line = fs::read_to_string(dir.join("sender.out")).ok()?;
    let line = line.lines().find(|l| l.trim().starts_with('{'))?;
    let between = |s: &str, key: &str| -> Option<String> {
        let marker = format!("\"{key}\":\"");
        let start = s.find(&marker)?;
        let start = start + marker.len();
        let end = s[start..].find('"')?;
        Some(s[start..start + end].to_string())
    };
    let ticket = between(line, "ticket")?;
    let secret = between(line, "secret")?;
    if ticket.is_empty() || secret.is_empty() {
        None
    } else {
        Some((ticket, secret))
    }
}

/// Wait for a child to exit, with a timeout. Returns its exit code (or None on timeout).
fn wait_child(child: &mut Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s.code().unwrap_or(-1)),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return None;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn run_receiver(
    dir: &Path,
    ticket: &str,
    secret_file: &Path,
    out_dir: &Path,
    auto_accept: bool,
) -> (i32, String, String) {
    let envs = if auto_accept {
        vec![("DROPWIRE_AUTO_ACCEPT", "1")]
    } else {
        vec![]
    };
    let mut cmd = Command::new(bin());
    cmd.arg("receive").arg(ticket).arg("--dir").arg(out_dir);
    cmd.stdin(Stdio::from(fs::File::open(secret_file).unwrap()))
        .stdout(Stdio::from(fs::File::create(dir.join("recv.out")).unwrap()))
        .stderr(Stdio::from(fs::File::create(dir.join("recv.err")).unwrap()));
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let code = wait_child(&mut child, Duration::from_secs(60)).unwrap_or(-999);
    let out = fs::read_to_string(dir.join("recv.out")).unwrap_or_default();
    let err = fs::read_to_string(dir.join("recv.err")).unwrap_or_default();
    (code, out, err)
}

#[test]
fn wrong_secret_then_correct_succeeds() {
    if std::env::var("DROPWIRE_E2E").ok().as_deref() != Some("1") {
        return;
    }
    let dir = tmpdir("wrong-secret");
    let src = dir.join("file.bin");
    let data: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
    fs::write(&src, &data).unwrap();

    let mut sender = start_sender(&dir, &src);
    assert!(wait_for(Duration::from_secs(30), || parse_ticket_secret(
        &dir
    )
    .is_some()));
    let (ticket, secret) = parse_ticket_secret(&dir).unwrap();

    // Wrong-secret attempt must not take the sender down (fix 1).
    let wrong_secret_file = dir.join("wrong.txt");
    fs::write(&wrong_secret_file, "00000000000000000000000000000000\n").unwrap();
    let out1 = dir.join("out1");
    fs::create_dir_all(&out1).unwrap();
    let (code1, _, _) = run_receiver(&dir, &ticket, &wrong_secret_file, &out1, true);
    assert_ne!(code1, 0, "wrong-secret receiver should fail");
    // sender still alive (it kept accepting).
    assert!(
        sender.try_wait().unwrap().is_none(),
        "sender must stay up after a failed attempt"
    );

    // Correct receiver must then succeed (fix 1).
    let secret_file = dir.join("secret.txt");
    fs::write(&secret_file, format!("{}\n", secret)).unwrap();
    let out2 = dir.join("out2");
    fs::create_dir_all(&out2).unwrap();
    let (code2, recv_out, _) = run_receiver(&dir, &ticket, &secret_file, &out2, true);
    assert_eq!(
        code2, 0,
        "correct receiver should succeed; recv.out={}",
        recv_out
    );
    assert!(out2.join("file.bin").exists(), "file should be saved");
    let got = fs::read(out2.join("file.bin")).unwrap();
    assert_eq!(got, data, "received bytes must match");

    // Wait for sender to exit naturally so its stdout buffer is flushed.
    let mut sender_done = false;
    for _ in 0..100 {
        match sender.try_wait() {
            Ok(Some(_)) => {
                sender_done = true;
                break;
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
    if !sender_done {
        let _ = sender.kill();
    }
    let _ = sender.wait();
    let sender_out = fs::read_to_string(dir.join("sender.out")).unwrap_or_default();
    assert!(
        sender_out.contains("sent"),
        "sender must report 'sent' on success: {sender_out}"
    );
}

#[test]
fn receiver_sees_manifest_before_accepting() {
    if std::env::var("DROPWIRE_E2E").ok().as_deref() != Some("1") {
        return;
    }
    let dir = tmpdir("manifest");
    let src = dir.join("file.bin");
    let data: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
    fs::write(&src, &data).unwrap();

    let mut sender = start_sender(&dir, &src);
    assert!(wait_for(Duration::from_secs(30), || parse_ticket_secret(
        &dir
    )
    .is_some()));
    let (ticket, secret) = parse_ticket_secret(&dir).unwrap();

    // Decline after seeing the manifest: stdin = secret then "n".
    let secret_file = dir.join("secret.txt");
    fs::write(&secret_file, format!("{}\nn\n", secret)).unwrap();
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();
    let (code, recv_out, _) = run_receiver(&dir, &ticket, &secret_file, &out, false);
    assert_ne!(code, 0, "declined transfer should not succeed");
    assert!(
        recv_out.contains("file.bin"),
        "receiver must show file name before accepting: {}",
        recv_out
    );
    assert!(
        !out.join("file.bin").exists(),
        "declined transfer must write nothing"
    );

    let _ = sender.kill();
    let _ = sender.wait();
}

/// Spawn `dropwire send -`, reading stdin from `stdin_file`, writing the
/// ticket/secret to sender.out in `dir`. Returns the child (kept running).
fn start_sender_stdin(dir: &Path, stdin_file: &Path) -> Child {
    Command::new(bin())
        .arg("send")
        .arg("-")
        .stdin(Stdio::from(fs::File::open(stdin_file).unwrap()))
        .stdout(Stdio::from(
            fs::File::create(dir.join("sender.out")).unwrap(),
        ))
        .stderr(Stdio::from(
            fs::File::create(dir.join("sender.err")).unwrap(),
        ))
        .spawn()
        .unwrap()
}

/// Run `dropwire receive <ticket> --stdout --yes --secret-file <secret_file>`,
// capturing stdout to `out_file` in `dir`. Returns exit code + stdout bytes.
fn run_receiver_stdout(
    dir: &Path,
    ticket: &str,
    secret_file: &Path,
    out_file: &Path,
) -> (i32, Vec<u8>) {
    let mut cmd = Command::new(bin());
    cmd.arg("receive")
        .arg(ticket)
        .arg("--stdout")
        .arg("--yes")
        .arg("--secret-file")
        .arg(secret_file)
        .stdout(Stdio::from(fs::File::create(out_file).unwrap()))
        .stderr(Stdio::from(fs::File::create(dir.join("recv.err")).unwrap()));
    let mut child = cmd.spawn().unwrap();
    let code = wait_child(&mut child, Duration::from_secs(60)).unwrap_or(-999);
    let bytes = fs::read(out_file).unwrap_or_default();
    (code, bytes)
}

#[test]
fn stream_pipe_matches_input() {
    if std::env::var("DROPWIRE_E2E").ok().as_deref() != Some("1") {
        return;
    }
    let dir = tmpdir("pipe");
    let input = dir.join("input.bin");
    // Unknown total size; use > one CHUNK to exercise chunking.
    let data: Vec<u8> = (0..130_000).map(|i| (i % 251) as u8).collect();
    fs::write(&input, &data).unwrap();

    let mut sender = start_sender_stdin(&dir, &input);
    assert!(
        wait_for(Duration::from_secs(30), || parse_ticket_secret(&dir)
            .is_some()),
        "sender did not print ticket/secret"
    );
    let (ticket, secret) = parse_ticket_secret(&dir).unwrap();

    let secret_file = dir.join("secret.txt");
    fs::write(&secret_file, format!("{}\n", secret)).unwrap();
    let out_file = dir.join("received.bin");
    let (code, got) = run_receiver_stdout(&dir, &ticket, &secret_file, &out_file);
    assert_eq!(code, 0, "pipe receiver should succeed");
    assert_eq!(got, data, "pipe output must match input exactly");

    // Wait for sender to exit naturally so its stdout buffer is flushed.
    let mut sender_done = false;
    for _ in 0..100 {
        match sender.try_wait() {
            Ok(Some(_)) => {
                sender_done = true;
                break;
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
    if !sender_done {
        let _ = sender.kill();
    }
    let _ = sender.wait();
    let sender_out = fs::read_to_string(dir.join("sender.out")).unwrap_or_default();
    assert!(
        sender_out.contains("sent") || sender_out.contains("\"status\":\"received\""),
        "sender should report completion: {sender_out}"
    );
}

/// Sender closes mid-stream: receiver must exit non-zero (corrupt/truncated
/// stream is not silently accepted).
#[test]
fn stream_sender_close_mid_stream_errors() {
    if std::env::var("DROPWIRE_E2E").ok().as_deref() != Some("1") {
        return;
    }
    let dir = tmpdir("mid-close");
    let input = dir.join("input.bin");
    // 20 MB: should still be streaming after a 1 s sleep on localhost.
    let data: Vec<u8> = (0..20_000_000).map(|i| (i % 251) as u8).collect();
    fs::write(&input, &data).unwrap();

    let mut sender = Command::new(bin())
        .arg("send")
        .arg("-")
        .stdin(Stdio::from(fs::File::open(&input).unwrap()))
        .stdout(Stdio::from(
            fs::File::create(dir.join("sender.out")).unwrap(),
        ))
        .stderr(Stdio::from(
            fs::File::create(dir.join("sender.err")).unwrap(),
        ))
        .spawn()
        .unwrap();

    assert!(
        wait_for(Duration::from_secs(30), || parse_ticket_secret(&dir)
            .is_some()),
        "sender did not print ticket/secret"
    );
    let (ticket, secret) = parse_ticket_secret(&dir).unwrap();

    let secret_file = dir.join("secret.txt");
    fs::write(&secret_file, format!("{}\n", secret)).unwrap();
    let out_file = dir.join("received.bin");

    let mut receiver = Command::new(bin())
        .arg("receive")
        .arg(ticket)
        .arg("--stdout")
        .arg("--yes")
        .arg("--secret-file")
        .arg(&secret_file)
        .stdout(Stdio::from(fs::File::create(&out_file).unwrap()))
        .stderr(Stdio::from(fs::File::create(dir.join("recv.err")).unwrap()))
        .spawn()
        .unwrap();

    // Kill sender mid-stream: give the receiver a moment to dial and start
    // reading, then kill the sender while it is still streaming (20 MB will
    // not finish in this window on localhost).
    thread::sleep(Duration::from_millis(200));
    let _ = sender.kill();
    let _ = sender.wait();

    let code = wait_child(&mut receiver, Duration::from_secs(30)).unwrap_or(-999);
    assert_ne!(
        code, 0,
        "receiver should exit non-zero when sender closes mid-stream, got {code}"
    );

    let _ = receiver.wait();
}

/// Pipe mode with --json on both sides: valid single JSON objects on stdout/stderr.
#[test]
fn stream_pipe_json_mode() {
    if std::env::var("DROPWIRE_E2E").ok().as_deref() != Some("1") {
        return;
    }
    let dir = tmpdir("pipe-json");
    let input = dir.join("input.bin");
    let data: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
    fs::write(&input, &data).unwrap();

    let mut sender = Command::new(bin())
        .arg("send")
        .arg("-")
        .arg("--json")
        .stdin(Stdio::from(fs::File::open(&input).unwrap()))
        .stdout(Stdio::from(
            fs::File::create(dir.join("sender.out")).unwrap(),
        ))
        .stderr(Stdio::from(
            fs::File::create(dir.join("sender.err")).unwrap(),
        ))
        .spawn()
        .unwrap();

    assert!(
        wait_for(Duration::from_secs(30), || parse_ticket_secret_json(&dir)
            .is_some()),
        "sender did not print ticket/secret"
    );
    let (ticket, secret) = parse_ticket_secret_json(&dir).unwrap();

    let secret_file = dir.join("secret.txt");
    fs::write(&secret_file, format!("{}\n", secret)).unwrap();
    let out_file = dir.join("received.bin");

    let mut receiver = Command::new(bin())
        .arg("receive")
        .arg(ticket)
        .arg("--stdout")
        .arg("--yes")
        .arg("--json")
        .arg("--secret-file")
        .arg(&secret_file)
        .stdout(Stdio::from(fs::File::create(&out_file).unwrap()))
        .stderr(Stdio::from(fs::File::create(dir.join("recv.err")).unwrap()))
        .spawn()
        .unwrap();

    let code = wait_child(&mut receiver, Duration::from_secs(30)).unwrap_or(-999);
    assert_eq!(
        code, 0,
        "pipe receiver with --json should succeed, got {code}"
    );

    let got = fs::read(&out_file).unwrap_or_default();
    assert_eq!(got, data, "pipe output must match input exactly");

    // Wait for sender to exit naturally so its stdout buffer is flushed.
    let mut sender_done = false;
    for _ in 0..100 {
        match sender.try_wait() {
            Ok(Some(_)) => {
                sender_done = true;
                break;
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
    if !sender_done {
        let _ = sender.kill();
    }
    let _ = sender.wait();
    let _ = receiver.wait();
    let sender_out = fs::read_to_string(dir.join("sender.out")).unwrap_or_default();
    assert!(
        sender_out.contains("\"ticket\"") && sender_out.contains("\"secret\""),
        "sender --json should emit ticket/secret JSON: {sender_out}"
    );
}

/// The TUI must start without panicking when launched with no args and a
/// non-interactive stdin. It is designed to run interactively, so we give it
/// a few seconds, then stop it and assert no panic occurred (crossterm raw
/// mode needs a terminal; a panic or abort here would be a bug).
#[test]
fn tui_no_args_no_tty_no_panic() {
    let dir = tmpdir("tui-no-tty");
    let out = dir.join("out.log");
    let err = dir.join("err.log");
    let mut child = Command::new(bin())
        .stdin(Stdio::null())
        .stdout(Stdio::from(fs::File::create(&out).unwrap()))
        .stderr(Stdio::from(fs::File::create(&err).unwrap()))
        .spawn()
        .unwrap();
    let finished = wait_child(&mut child, Duration::from_secs(5));
    if finished.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let out_str = fs::read_to_string(&out).unwrap_or_default();
    let err_str = fs::read_to_string(&err).unwrap_or_default();
    // Must not panic/abort on startup with a non-TTY stdin.
    assert!(
        !err_str.contains("panicked") && !out_str.contains("panicked"),
        "no-args TUI panicked: out={out_str} err={err_str}"
    );
    if let Some(c) = finished {
        assert_ne!(c, 101, "no-args TUI panicked without TTY: stderr={err_str}");
    }
}

/// `dropwire` with no args should launch the TUI (not the CLI help/usage).
/// In a non-TTY environment the TUI fails to start, but it must not print
/// the CLI usage/help text instead.
#[test]
fn tui_no_args_does_not_print_cli_help() {
    let dir = tmpdir("tui-no-args");
    let out = dir.join("out.log");
    let err = dir.join("err.log");
    let mut child = Command::new(bin())
        .stdin(Stdio::null())
        .stdout(Stdio::from(fs::File::create(&out).unwrap()))
        .stderr(Stdio::from(fs::File::create(&err).unwrap()))
        .spawn()
        .unwrap();
    let _ = wait_child(&mut child, Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    let out_str = fs::read_to_string(&out).unwrap_or_default();
    // If the TUI somehow printed CLI help, that's a bug.
    assert!(
        !out_str.contains("Usage: dropwire"),
        "no-args must launch the TUI, not CLI help (stdout): {out_str}"
    );
}
