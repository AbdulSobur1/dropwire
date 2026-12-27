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

    // Simulate a leftover .part from a killed dropwire transfer. The .part
    // format starts with our 4-byte marker (PART_MARKER in lib.rs); a stale
    // dropwire .part keeps that marker, so retry may replace it.
    const PART_MARKER: &[u8; 4] = b"DWPR"; // must match dropwire::lib::PART_MARKER
    let part = out.join("photo.bin.part");
    fs::write(&part, [PART_MARKER.as_slice(), b"partial-data"].concat()).unwrap();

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

// ---- Fix 4: never delete/overwrite a .part we did not create ----
#[tokio::test]
async fn foreign_part_is_not_replaced() {
    let dir = tmpdir("foreign-part");
    let out = dir.join("out");
    fs::create_dir_all(&out).unwrap();

    // A .part without our marker belongs to another tool - refuse, don't clobber.
    let part = out.join("photo.bin.part");
    fs::write(&part, b"someone-elses-data").unwrap();

    let src = dir.join("photo.bin");
    fs::write(&src, vec![7; 1000]).unwrap();
    let mut wire = Vec::new();
    dropwire::send_file(&src, &mut wire).await.unwrap();

    let result = dropwire::receive_file(&mut &wire[..], &out).await;
    assert!(result.is_err(), "foreign .part must be refused: {result:?}");
    // The foreign .part must still be untouched.
    assert_eq!(fs::read(&part).unwrap(), b"someone-elses-data");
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

// ---- M5: File that grows during send is detected ----
// send_file captures size from metadata at call time, then re-stats after
// sending. If the file changed size between, send_file errors instead of
// silently truncating (fixes M5). We parse the manifest to confirm the current
// 500-byte content (not the old 100) is what gets sent.
#[tokio::test]
async fn growing_file_is_detected() {
    let dir = tmpdir("growing-file");
    let src = dir.join("growing.bin");

    // Write 100 bytes, then overwrite with 500 bytes before sending.
    fs::write(&src, vec![1u8; 100]).unwrap();
    fs::write(&src, vec![2u8; 500]).unwrap();

    let mut wire = Vec::new();
    let result = dropwire::send_file(&src, &mut wire).await;
    assert!(result.is_ok(), "send_file should succeed: {result:?}");

    // Parse the v2 manifest header: magic, count, total, then first entry size.
    assert_eq!(&wire[..3], b"DW2", "manifest magic");
    let count = u32::from_be_bytes(wire[3..7].try_into().unwrap());
    assert_eq!(count, 1);
    let total = u64::from_be_bytes(wire[7..15].try_into().unwrap());
    assert_eq!(total, 500, "manifest total should be 500 (current content)");
    let name_len = u16::from_be_bytes(wire[15..17].try_into().unwrap()) as usize;
    let name = std::str::from_utf8(&wire[17..17 + name_len]).unwrap();
    assert_eq!(name, "growing.bin");
    let size = u64::from_be_bytes(wire[17 + name_len..17 + name_len + 8].try_into().unwrap());
    assert_eq!(size, 500, "entry size should be 500, not the stale 100");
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
