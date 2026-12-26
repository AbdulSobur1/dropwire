# Setup and publishing guide

## 1. Install

Install Rust from https://rustup.rs (1.91 or newer; run `rustup update` if you already have it).
On Windows, also install the C++ build tools when asked.

```bash
unzip dropwire.zip
cd dropwire
cargo test
cargo install --path . --locked
```

## 2. Try it

On one computer:
```bash
dropwire send path/to/file
```
On the other (with dropwire installed), paste the printed command. Test in this order:

1. Two terminals on one laptop, using `--dir` to save to a different folder.
2. Two computers on the same Wi-Fi.
3. Two different networks, for example Wi-Fi and a mobile hotspot. This uses mobile data if relayed.

## 3. Push to GitHub

Create an empty public repo called `dropwire`, then:
```bash
git init
git add .
git commit -m "Initial release"
git branch -M main
git remote add origin https://github.com/AbdulSobur1/dropwire.git
git push -u origin main
```
Wait for the Actions tab to go green on Linux, macOS and Windows.
If your username differs, edit `repository` in `Cargo.toml` first.

## 4. Publish to crates.io

```bash
cargo login            # token from crates.io Account Settings; verify your email first
cargo publish --dry-run
cargo publish
```
Then anyone with Rust can run `cargo install dropwire --locked`.
A published version cannot be replaced, so raise `version` for each update.

## 5. Tag a release

```bash
git tag v0.1.0
git push origin v0.1.0
```
Draft a release from the tag on GitHub.

## Troubleshooting

| Message | Fix |
|---|---|
| `no relay reached` | Check your internet or firewall; same-network transfer may still work |
| `could not reach the sender` | Keep the sender running; try another network |
| `already exists` | Choose another `--dir` or rename the old file |
| `cannot create ... .part` | Delete the leftover `.part` file |
