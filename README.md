# dropwire

Send files and folders straight from one computer to another, end-to-end encrypted. No account, no cloud upload, no server of your own.

## Install

### Quick install (prebuilt binaries)

Pick one:

**Shell (macOS / Linux)**
```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/AbdulSobur1/dropwire/releases/latest/download/dropwire-installer.sh | sh
```

**PowerShell (Windows)**
```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/AbdulSobur1/dropwire/releases/latest/download/dropwire-installer.ps1 | iex"
```

Then open a new terminal and run `dropwire --version`.

### Build from source

Requires Rust 1.91+ and a C compiler.

```
cargo install --git https://github.com/AbdulSobur1/dropwire dropwire --locked
```

Open a new terminal and run `dropwire --version`.

## Send a file

**Sender:**
```
dropwire send photo.jpg
```
You get a **ticket** (long) and a **secret** (32 characters). Send both to the other person. Leave this window open.

**Receiver:**
```
dropwire receive PASTE-TICKET-HERE --dir downloads
```
Paste the secret when asked (nothing shows as you paste; that is normal), check the file list, then type `y`.

```
dropwire send a.pdf b.mp4                 # several files
dropwire send my-folder                   # a folder
dropwire send "My Holiday Video.mp4"      # names with spaces need quotes
```

Folders skip hidden files and anything listed in `.gitignore` or `.dropwireignore`. `--no-ignore` turns off the ignore lists.

## Good to know

- Both computers must be online, and the sender keeps running until one transfer succeeds.
- Share the ticket and secret privately. Anyone who has both can receive the files.
- The connection is direct when the network allows it. Otherwise it goes through a public relay run by the iroh project, which cannot read the file.
- The receiver checks a BLAKE3 hash and never overwrites a file.
- One file at a time (zip folders first). Interrupted transfers start again from zero.

## Update or remove

```
cargo install --git https://github.com/AbdulSobur1/dropwire dropwire --locked --force
cargo uninstall dropwire
```

MIT licence.
