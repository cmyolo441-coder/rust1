# Rust terminal coding assistant

The first development milestone is in [`development/`](development/): a
Rust-only terminal chat UI that uses an OpenAI-compatible Chat Completions API.
It has no login or account flow; configure the API key, base URL, and model in
`development/config.toml` (copy `development/config.example.toml` first).

```sh
cd development
cargo run                              # interactive terminal UI
cargo run -- exec "Explain this Rust error"  # headless CLI
```

See [`development/README.md`](development/README.md) for setup, usage, and the
current feature scope.
