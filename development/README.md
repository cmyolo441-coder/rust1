# Interpreter-RS

A small, Rust-only terminal coding assistant. It talks to an OpenAI-compatible
Chat Completions endpoint and keeps the conversation in the terminal session.
There is no account, login, or OAuth flow.

## Configure

From this directory, copy `config.example.toml` to `config.toml` and set:

```toml
api_key = "your-provider-api-key"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
```

Keep `config.toml` private; it is excluded by `.gitignore`. `base_url` should
be the API base URL (usually ending in `/v1`), not the full
`/chat/completions` endpoint.

## Run

```sh
cargo run                  # interactive terminal UI
cargo run -- exec "Explain this Rust error"
```

Use `cargo run -- --config /path/to/config.toml` to load a different config
(for `exec`, place `--config` before `exec`). Inside the app, type a message
and press Enter. Responses stream into the
transcript as they arrive. `/help`, `/clear`, `/status`, `/model <name>`, and
`/quit` are local commands. `/read <relative-path>` explicitly loads a UTF-8
file of at most 32 KiB from the process working directory into conversation
context; it does not read outside that directory. To replace a file, use
`/write <relative-path>`, enter the complete replacement text, review it, then
type `/approve` to save or `/deny` to discard. Writes are capped at 64 KiB,
performed atomically, and cannot target paths outside the working directory
or overwrite symlinks. The model may request `read_file` or propose
`propose_file_write`; both pause for explicit approval. It has no shell or
network tools.

## Scope

This is an early Rust-only foundation: config loading, terminal interface,
streaming compatible-model API calls, basic local commands, bounded file
reading, and user-approved atomic file replacement. Shell tools, sandboxing,
MCP/ACP, skills/hooks, and session persistence are not implemented yet.
