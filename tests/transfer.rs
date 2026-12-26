use dropwire::{receive_file, send_file};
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
    let name = b"../escape";
    let mut wire = (name.len() as u16).to_be_bytes().to_vec();
    wire.extend_from_slice(name);
    let err = receive_file(&mut &wire[..], &dir.join("out"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unsafe"), "{err}");
}
