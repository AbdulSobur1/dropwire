//! Integration test: launching `dropwire` with no arguments must not panic and
//! must actually start the TUI (enter the alternate screen and render a frame).
//! Runs the real binary in a pseudo-terminal so the TUI really runs, then watches
//! the output. Fails on a panic or if no frame is ever produced.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

fn snapshot(output: &Arc<Mutex<Vec<u8>>>) -> String {
    let guard = output.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&guard).into_owned()
}

#[test]
fn bare_dropwire_in_pty_does_not_panic() {
    let bin = env!("CARGO_BIN_EXE_dropwire");

    let pair = native_pty_system()
        .openpty(PtySize::default())
        .expect("openpty");
    let mut cmd = CommandBuilder::new(bin);
    cmd.env("TERM", "xterm-256color");
    // No arguments: the bare invocation that panicked in v0.2.0.
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .expect("spawn dropwire in PTY");

    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut writer = pair.master.take_writer().expect("pty writer");
    let output = Arc::new(Mutex::new(Vec::<u8>::new()));

    let reader_output = Arc::clone(&output);
    // Detached: the process exits when this test returns, so no join needed.
    // Responds to the terminal cursor-position query (\x1b[6n) that the app
    // sends while detecting the terminal, so it can proceed to render instead
    // of blocking forever on a headless pty that would never answer.
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut answered = false;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    {
                        let mut guard = reader_output.lock().unwrap_or_else(|e| e.into_inner());
                        guard.extend_from_slice(&buf[..n]);
                    }
                    if !answered && buf[..n].windows(4).any(|w| w == b"\x1b[6n") {
                        answered = true;
                        let _ = writer.write_all(b"\x1b[24;80R");
                        let _ = writer.flush();
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    // Generous window: debug builds can spend a while initialising iroh before
    // the first frame is drawn. We fail fast on a panic but otherwise wait.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_frame = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        let text = snapshot(&output);
        if text.contains("panicked") {
            let _ = child.kill();
            let _ = child.wait();
            panic!("dropwire panicked when launched with no arguments:\n{text}");
        }
        if text.contains("\x1b[?1049h") {
            saw_frame = true;
        }
        if saw_frame {
            // Give it a moment to finish the first frame, then we are done.
            std::thread::sleep(Duration::from_secs(2));
            break;
        }
    }

    let _ = child.kill();
    let _ = child.wait();

    let text = snapshot(&output);
    assert!(
        !text.contains("panicked"),
        "dropwire panicked when launched with no arguments:\n{text}"
    );
    assert!(
        saw_frame,
        "dropwire never entered the alternate screen / rendered a frame when launched with no arguments; raw={text:?}"
    );
}
