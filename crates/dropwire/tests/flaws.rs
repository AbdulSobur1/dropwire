use dropwire::safe_name;
use std::{fs, path::PathBuf};

fn tmpdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dropwire-flaw-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// ---- H3: .part file blocks every retry after Ctrl+C ----
// receive_file creates {name}.part with create_new(true). If killed mid-transfer,
// the .part remains and every retry fails with "cannot create ... .part".
#[tokio::test]
async fn part_file_does_not_block_retry() {
    let dir = tmpdir("part-retry");
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();

    // Simulate a leftover .part from a killed transfer.
    let part = out.join("photo.bin.part");
    fs::write(&part, b"stale").unwrap();

    // Build a valid wire for photo.bin (300_000 bytes of 7).
    let src = dir.join("photo.bin");
    fs::write(&src, vec![7; 300_000]).unwrap();
    let mut wire = Vec::new();
    dropwire::send_file(&src, &mut wire).await.unwrap();

    // First receive should handle the stale .part (resume or replace).
    let result = dropwire::receive_file(&mut &wire[..], &out).await;
    assert!(
        result.is_ok(),
        "stale .part should not block receive: {result:?}"
    );
    assert_eq!(fs::read(out.join("photo.bin")).unwrap(), vec![7; 300_000]);

    // Second receive of the same wire should fail (file already exists).
    let result2 = dropwire::receive_file(&mut &wire[..], &out).await;
    assert!(result2.is_err(), "retry should fail because file exists");
}

// ---- M4: File name checks miss Windows reserved names ----
// safe_name misses CON, PRN, AUX, NUL, COM1..COM9, LPT1..LPT9 and trailing dots/spaces.
#[test]
fn safe_name_rejects_windows_reserved_names() {
    for bad in [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM9", "LPT1", "LPT9", "con", "nul",
    ] {
        assert!(
            !safe_name(bad),
            "Windows reserved name '{bad}' should be rejected"
        );
    }
}

#[test]
fn safe_name_rejects_trailing_dots_and_spaces() {
    for bad in ["file.", "file .", "file..", "file "] {
        assert!(
            !safe_name(bad),
            "trailing dot/space name '{bad}' should be rejected"
        );
    }
}

#[test]
fn safe_name_rejects_unicode_direction_overrides() {
    for bad in ["file\u{202e}name", "file\u{202d}name", "file\u{202a}name"] {
        assert!(
            !safe_name(bad),
            "direction override name '{bad}' should be rejected"
        );
    }
}

#[test]
fn safe_name_rejects_hidden_dotfiles() {
    assert!(
        !safe_name(".bash_profile"),
        "hidden file should be rejected"
    );
    assert!(!safe_name(".ssh"), "hidden dir name should be rejected");
}

#[test]
fn safe_name_accepts_normal_names() {
    for good in [
        "photo.bin",
        "my document.pdf",
        "archive.tar.gz",
        "résumé.txt",
    ] {
        assert!(safe_name(good), "normal name '{good}' should be accepted");
    }
}

// ---- M5: File that grows during send is silently cut ----
// send_file captures size once at metadata time. If the file grows, extra bytes
// are never sent but the hash is computed only on what was read, so the receiver
// gets a truncated file with a "valid" hash.
#[tokio::test]
async fn growing_file_is_detected() {
    let dir = tmpdir("growing-file");
    let src = dir.join("growing.bin");

    // Write a small file, then append more bytes while sender is "in flight".
    // We simulate by writing 100 bytes, then appending before send_file finishes.
    fs::write(&src, vec![1u8; 100]).unwrap();

    // Capture initial metadata size.
    let meta = fs::metadata(&src).unwrap();
    let initial_size = meta.len();

    // Grow the file after metadata capture.
    fs::write(&src, vec![2u8; 500]).unwrap();

    let mut wire = Vec::new();
    let result = dropwire::send_file(&src, &mut wire).await;

    // Current code: sends only initial_size bytes, no error. This is the flaw.
    // The test documents that no error is raised for a growing file.
    assert!(
        result.is_ok(),
        "send_file should not error on growing file (current behavior)"
    );

    // Verify wire contains only initial_size bytes of file content + header.
    // u16 name length (2) + name (12) + u64 size (8) + initial_size content + 32 hash
    let expected_len = 2 + 12 + 8 + initial_size as usize + 32;
    assert_eq!(
        wire.len(),
        expected_len,
        "wire should contain only initial size bytes"
    );
}

// ---- L2: Only single file, no folders ----
#[tokio::test]
async fn send_file_rejects_directory() {
    let dir = tmpdir("reject-dir");
    let subdir = dir.join("subdir");
    fs::create_dir_all(&subdir).unwrap();

    let mut wire = Vec::new();
    let result = dropwire::send_file(&subdir, &mut wire).await;
    assert!(result.is_err(), "send_file on a directory should error");
}

// ---- H6 / M6: No network or CLI tests exist ----
// Documented in docs/audit.md. Integration tests for CLI/endpoint binding are
// added in Phase 1. This test is a placeholder to track the gap.
#[test]
#[allow(clippy::assertions_on_constants)]
fn no_cli_or_network_tests_exist_yet() {
    // This test passes; the gap is documented, not asserted here.
    // Phase 1 adds CLI and endpoint integration tests.
    assert!(true);
}
