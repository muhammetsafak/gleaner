# Gleaner

Gleaner runs quietly on your own machine and tells you what actually matters. It reads your
IMAP mailboxes and RSS feeds, asks an AI provider you choose to sort the important from the
noise, and shows one morning brief on a `localhost` web page. It never sends mail on its own:
reply drafts are saved to your Drafts folder for you to review.

Windows, macOS and Linux are supported equally. Mail content only goes to AI providers you have
explicitly allowed for that account; by default none.

> Status: early development. The workspace, core library and CLI skeleton are in place; the
> feature commands report `not implemented yet`.

## Build and test

Requires a recent stable Rust toolchain (see `rust-toolchain.toml`).

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Run

```sh
cargo run -p gleaner -- config path   # where config and data live
```

The config file is `config.toml` in the printed config directory. It never contains secrets;
passwords, tokens and API keys are stored in the OS keyring. Set `GLEANER_CONFIG_DIR` and
`GLEANER_DATA_DIR` to relocate the directories.

## Layout

| Crate | Purpose |
| --- | --- |
| `crates/gleaner-core` | config, paths, SQLite and migrations, secrets, HTML sanitization |
| `crates/gleaner-ai` | AI provider adapters |
| `crates/gleaner-feeds` | RSS pipeline |
| `crates/gleaner-mail` | IMAP source, AI routing policy, triage, drafts |
| `crates/gleaner` | CLI, web interface, scheduler, autostart |
