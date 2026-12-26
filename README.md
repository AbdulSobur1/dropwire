# dropwire

Send a file straight to another computer, end-to-end encrypted, using [iroh](https://iroh.computer).

```bash
dropwire send holiday.mp4            # prints a code
dropwire receive <code> --dir ~/Downloads
```

The connection is direct when the network allows it. Otherwise it goes through a public relay,
which cannot read the file. The receiver checks a BLAKE3 hash and never overwrites a file.

## Good to know

- Both computers must be online, and the sender keeps running until one transfer succeeds.
- Share the code privately. Anyone who has it can take the file, and it contains network addresses.
- One file at a time (zip folders first). Interrupted transfers start again from zero.
- The public relays and DNS are run by the iroh project, with no uptime promise from us.

## Roadmap

Folders, resume, QR codes, and a desktop app with Tauri.
