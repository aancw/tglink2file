tglink2file
===========

Small Telegram bot written in Rust that listens for direct messages, validates sender IDs against an allow list, and downloads HTTP(S) links to the local filesystem by using `aria2c`.

Prerequisites
-------------

1. Rust toolchain (1.80 or newer recommended) with `cargo`.
2. `aria2c` available on `PATH`.
3. Telegram bot token stored in the environment variable `TELOXIDE_TOKEN`.

Building
--------

```sh
cargo build --release
```

The compiled binary is placed at `target/release/tglink2file`.

Running
-------

At runtime you provide three arguments:

```sh
./target/release/tglink2file \
  -l /var/log/tglink2file.log \
  -d /srv/tglink2file/downloads \
  -a /srv/tglink2file/allowlist.txt
```

* `--log-file` (required): Location for structured log output. The directory will be created if it does not exist.
* `--download-dir` (default `downloads/`): Destination directory for files fetched via aria2. The directory is created on startup.
* `--allowlist` (default `allowlist.txt`): Plain-text file containing permitted Telegram user IDs, one per line. Empty lines and everything after `#` are ignored. The file is created automatically if it does not exist but the bot refuses to start until at least one valid ID is present.

Short flags are also available: `-l`, `-d`, and `-a`.

Workflow
--------

* A permitted user sends a message containing a single HTTP(S) link.
* If the derived filename does not exist, the bot streams the file through aria2 and saves it to the download directory.
* If the filename already exists, the bot asks the user whether to overwrite it or save a new copy. Reply `yes` or `y` to overwrite, `no` or `n` to keep the original and append `_1`, `_2`, and so on. Sending a new link cancels the pending confirmation.
* Status updates are always logged to the configured log file; chat replies only mention “Download completed” or the encountered error.

Notes
-----

* `aria2c --version` is executed once for validation and its banner output is suppressed.
* The bot expects one link per message. Non-link text is treated as overwrite confirmation if a decision is pending; otherwise the bot asks for a valid link.
