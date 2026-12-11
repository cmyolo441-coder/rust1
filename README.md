# Rust terminal coding assistant

The first development milestone is in [`development/`](development/): a
Rust-only terminal coding assistant that supports OpenAI-compatible Chat
Completions and Responses APIs. It has no login or account flow; configure an
API key locally using `OPENROUTER_API_KEY` or `development/config.toml`.

## Install a release

On Linux or macOS, install the latest published binary:

```sh
curl -fsSL https://raw.githubusercontent.com/cmyolo441-coder/rust1/main/development/install.sh | sh
```

The installer puts `interpreter-rs` in `~/.local/bin`. Ensure that directory is
on your `PATH`, then set your own API key and start the terminal app:

```sh
export OPENROUTER_API_KEY="your-new-openrouter-key"
interpreter-rs
```

The binary does not include an API key. Other supported environment settings
are `OPENROUTER_BASE_URL`, `AI_AGENT_MODEL`, and `AI_AGENT_API_MODE`.

## Build from source

```sh
cd development
cargo run                              # interactive terminal UI
cargo run -- exec "Explain this Rust error"  # headless CLI
```

See [`development/README.md`](development/README.md) for setup, usage, and the
current feature scope.
