# dropwire

Send files and folders straight from one computer to another, end-to-end encrypted. No account, no cloud upload, no server of your own.

> **Early version.** It is command-line first. The interactive screen (typing `dropwire` alone) is still being fixed. There are no ready-made downloads yet, so you build it once on your computer. There is no phone app.

Both computers need dropwire installed.

## Install

The first install downloads a lot of data and can take a while. Use Wi-Fi if you can.

### Step 1: check what you already have

Open a terminal (**Windows:** Start, type `PowerShell`. **macOS/Linux:** open `Terminal`) and run:

```
cargo --version
```

| What you see | What to do |
|---|---|
| `cargo 1.91` or higher | Go to Step 3 (Windows without C++ Build Tools: see Step 2) |
| A version below 1.91 | Run `rustup update`, then Step 3 |
| "not recognized" or "command not found" | Check the PATH fix below, otherwise Step 2 |

**PATH fix** (Rust installed but not found). Windows PowerShell:
```powershell
$env:Path += ";$env:USERPROFILE\.cargo\bin"
cargo --version
```
macOS/Linux:
```bash
source "$HOME/.cargo/env"
cargo --version
```
If it now works, continue. Opening a new terminal often fixes it too.

### Step 2: fresh computer

You do not need Git.

**Windows**
1. Install [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) and tick **Desktop development with C++**. Skip if you already have it (or Visual Studio with that option). It takes several GB.
2. Download and run `rustup-init.exe` from [rustup.rs](https://rustup.rs). Press Enter for the defaults.
3. Close PowerShell and open it again.

**macOS**
1. Run `xcode-select --install` (if it says already installed, carry on).
2. Run the command shown at [rustup.rs](https://rustup.rs), then open a new terminal.

**Linux (Ubuntu/Debian)**
1. `sudo apt update && sudo apt install -y build-essential curl`
2. Run the command shown at [rustup.rs](https://rustup.rs), then open a new terminal.

On other distributions, install your C compiler package in place of step 1.

### Step 3: install dropwire

```
cargo install --git https://github.com/AbdulSobur1/dropwire dropwire --locked
```

### Step 4: check it

```
dropwire --version
dropwire --help
```

## Send a file

**Sender:**
```
dropwire send photo.jpg
```
You get a **ticket** (long) and a **secret** (32 characters). Send both to the other person. Sending them through two different apps is safer. Leave this window open.

**Receiver:**
```
dropwire receive PASTE-TICKET-HERE --dir downloads
```
Paste the secret when asked (nothing shows as you paste; that is normal), press Enter, check the file list, then type `y`.

In PowerShell, right-click to paste. Copy the whole ticket, with no spaces or line breaks.

### More examples

```
dropwire send a.pdf b.mp4                 # several files
dropwire send my-folder                   # a folder
dropwire send my-folder --include-hidden  # include hidden files
dropwire send "My Holiday Video.mp4"      # names with spaces need quotes
```

Folders skip hidden files and anything listed in `.gitignore` or `.dropwireignore`. `--no-ignore` turns off the ignore lists.

### Pipes (macOS/Linux)

```bash
pg_dump mydb | dropwire send -
dropwire receive TICKET --stdout > backup.sql
```
`--stdout` does not ask you to accept. If it fails, treat the output as incomplete (`set -o pipefail` helps in scripts). Avoid pipes in Windows PowerShell, which can corrupt binary data.

### Scripts

`--json`, `--yes`, `--max-size <bytes>`, `--secret-env <NAME>`, `--secret-file <path>`. Exit codes: 0 ok, 1 error, 2 bad arguments, 3 declined, 4 too large.

## Problems

| Problem | Fix |
|---|---|
| `link.exe not found` | Install the C++ Build Tools (Step 2), then reopen PowerShell |
| `linker 'cc' not found` | Install the C compiler (Step 2) |
| `requires rustc 1.91` | `rustup update` |
| `dropwire` not found after install | Use the PATH fix above, or open a new terminal |
| `could not reach the sender` | Keep the sender's window open; check internet; try a phone hotspot |
| `wrong code` or connection closed | Copy the secret again |
| `already exists` | Use a different `--dir` |
| Code expired | Run `send` again (codes last 1 hour) |

## Good to know

- Both computers must be on at the same time.
- No resume yet: an interrupted transfer starts again.
- Over different networks, the sender uses data to upload and the receiver to download.
- Anyone with both ticket and secret can receive the files. The ticket contains your network addresses.
- When a direct connection is not possible, a public relay run by the iroh project passes the encrypted data.

## Update or remove

```
cargo install --git https://github.com/AbdulSobur1/dropwire dropwire --locked --force
cargo uninstall dropwire
```

MIT licence.
