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
cargo run
```

Use `cargo run -- --config /path/to/config.toml` to load a different config.
Inside the app, type a message and press Enter. `/help`, `/clear`, and `/quit`
are local commands. The app does not execute model-proposed shell commands or
edit files in this first milestone.

## Scope

This is the initial Rust-only foundation: config loading, terminal interface,
and compatible model API calls. Streaming, file tools, approvals, and session
persistence are not implemented yet.
