use dropwire::{receive_file, receive_paths, send_file, send_paths};
use std::{fs, path::PathBuf};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dropwire-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("out")).unwrap();
    dir
}

async fn encode(dir: &std::path::Path) -> Vec<u8> {
    let src = dir.join("photo.bin");
    fs::write(&src, vec![7; 300_000]).unwrap();
    let mut wire = Vec::new();
    send_file(&src, &mut wire).await.unwrap();
    wire
}

/// Builds a v2 manifest from (name, bytes) with a placeholder hash, so tests can
/// feed the receiver arbitrary names (including unsafe ones) and truncated bodies.
fn craft_manifest(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let total: u64 = entries.iter().map(|(_, d)| d.len() as u64).sum();
    let mut w = Vec::new();
    w.extend_from_slice(b"DW2");
    w.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    w.extend_from_slice(&total.to_be_bytes());
    for (name, data) in entries {
        let nb = name.as_bytes();
        w.extend_from_slice(&(nb.len() as u16).to_be_bytes());
        w.extend_from_slice(nb);
        w.extend_from_slice(&(data.len() as u64).to_be_bytes());
        w.extend_from_slice(data);
        w.extend_from_slice(&[0u8; 32]); // placeholder; receiver rejects on name first
    }
    w
}

#[tokio::test]
async fn saves_an_identical_file_and_never_overwrites() {
    let dir = folder("ok");
    let wire = encode(&dir).await;
    let out = dir.join("out");
    let saved = receive_file(&mut &wire[..], &out).await.unwrap();
    assert_eq!(fs::read(saved).unwrap(), vec![7; 300_000]);
    assert!(receive_file(&mut &wire[..], &out).await.is_err());
}

#[tokio::test]
async fn keeps_nothing_when_corrupted_or_cut_off() {
    let dir = folder("bad");
    let mut wire = encode(&dir).await;
    let out = dir.join("out");
    assert!(receive_file(&mut &wire[..1000], &out).await.is_err());
    wire[1000] ^= 1;
    assert!(receive_file(&mut &wire[..], &out).await.is_err());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

#[tokio::test]
async fn refuses_paths_in_file_names() {
    let dir = folder("evil");
    let out = dir.join("out");
    let wire = craft_manifest(&[("../escape", b"x".to_vec())]);
    let err = receive_file(&mut &wire[..], &out).await.unwrap_err();
    assert!(err.to_string().contains("unsafe"), "{err}");
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}

// ---- L2: multi-file and folder transfers (manifest protocol) ----

#[tokio::test]
async fn multi_file_round_trip() {
    let dir = folder("multi");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    fs::write(&a, b"hello ").unwrap();
    fs::write(&b, vec![9u8; 100_000]).unwrap();
    let mut wire = Vec::new();
    send_paths(&[a.as_path(), b.as_path()], &mut wire)
        .await
        .unwrap();

    let out = dir.join("out");
    let saved = receive_paths(&mut &wire[..], &out).await.unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"hello ");
    assert_eq!(fs::read(out.join("b.txt")).unwrap(), vec![9u8; 100_000]);
}

#[tokio::test]
async fn directory_round_trip_preserves_tree() {
    let dir = folder("tree");
    let src = dir.join("project");
    fs::create_dir_all(src.join("sub/deeper")).unwrap();
    fs::write(src.join("top.txt"), b"top").unwrap();
    fs::write(src.join("sub/mid.txt"), b"mid").unwrap();
    fs::write(src.join("sub/deeper/deep.txt"), b"deep").unwrap();

    let mut wire = Vec::new();
    send_paths(&[src.as_path()], &mut wire).await.unwrap();

    let out = dir.join("out");
    let saved = receive_paths(&mut &wire[..], &out).await.unwrap();
    assert_eq!(saved.len(), 3);
    assert_eq!(fs::read(out.join("top.txt")).unwrap(), b"top");
    assert_eq!(fs::read(out.join("sub/mid.txt")).unwrap(), b"mid");
    assert_eq!(fs::read(out.join("sub/deeper/deep.txt")).unwrap(), b"deep");
}

#[tokio::test]
async fn multi_file_corruption_leaves_nothing() {
    let dir = folder("multicorrupt");
    let a = dir.join("a.bin");
    let b = dir.join("b.bin");
    fs::write(&a, vec![1u8; 50_000]).unwrap();
    fs::write(&b, vec![2u8; 50_000]).unwrap();
    let mut wire = Vec::new();
    send_paths(&[a.as_path(), b.as_path()], &mut wire)
        .await
        .unwrap();

    let out = dir.join("out");
    // Flip a byte inside the second file's data so its hash won't match.
    let flip = wire.len() - 100;
    wire[flip] ^= 1;
    assert!(receive_paths(&mut &wire[..], &out).await.is_err());
    // Per-file atomicity: the first (verified) file is kept, the corrupted
    // second is not.
    assert!(
        out.join("a.bin").exists(),
        "first verified file should be kept"
    );
    assert!(
        !out.join("b.bin").exists(),
        "corrupted file should not be kept"
    );
}

#[tokio::test]
async fn rejects_traversal_and_dot_segments() {
    let dir = folder("trav");
    let out = dir.join("out");
    for bad in ["sub/../../evil", "a/../b", "/abs/path", "a\\b"] {
        let wire = craft_manifest(&[(bad, b"x".to_vec())]);
        let err = receive_paths(&mut &wire[..], &out).await.unwrap_err();
        assert!(err.to_string().contains("unsafe"), "{bad}: {err}");
    }
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}
