# Interpreter-RS

A small, Rust-only terminal coding assistant. It supports OpenAI-compatible
Chat Completions and Responses endpoints and keeps the conversation in the terminal session.
It is a terminal CLI/TUI only; there is no desktop app or account, login, or
OAuth flow.

## Configure

Set credentials with `OPENROUTER_API_KEY`; never put a live key in source code
or a downloaded binary. Optional environment overrides are
`OPENROUTER_BASE_URL`, `AI_AGENT_MODEL`, and `AI_AGENT_API_MODE` (`responses` or
`chat_completions`). These override corresponding values in `config.toml`.
Without a config file, the app defaults to OpenRouter's Responses API and
`meta/muse-ember-1.1:free`; a key is still required. For TOML configuration,
copy `config.example.toml` to `config.toml` and set:

```toml
api_key = "your-provider-api-key"
base_url = "https://openrouter.ai/api/v1"
model = "meta/muse-ember-1.1:free"
api_mode = "responses"
# Optional; supported values are none, minimal, low, medium, high, and xhigh.
# reasoning_effort = "medium"
```

Keep `config.toml` private; it is excluded by `.gitignore`. `api_mode` can be
`responses` or `chat_completions`. `base_url` is the API base URL (usually
ending in `/v1`), not the full endpoint URL.

## Install a release binary

After a release binary has been published, install it on Linux or macOS with:

```sh
curl -fsSL https://raw.githubusercontent.com/cmyolo441-coder/rust1/main/development/install.sh | sh
```

The installer places `interpreter-rs` in `~/.local/bin`. Ensure that directory
is on your `PATH`, then set your own newly generated key in the shell and run
the app:

```sh
export OPENROUTER_API_KEY="your-new-openrouter-key"
interpreter-rs
```

The release binary contains no API key. Do not commit the key or paste it into
README/source files. To build locally, run `cargo build --release` from this
directory.

## Run

```sh
cargo run                  # interactive terminal UI
cargo run -- exec "Explain this Rust error"
cargo run -- files [path]
cargo run -- search "text to find" --path src
cargo run -- worktrees
cargo run -- sessions
```

Use `cargo run -- --config /path/to/config.toml` to load a different config
(for `exec`, place `--config` before `exec`). Inside the app, type a message
and press Enter. Responses stream into the
transcript as they arrive. `/help`, `/clear`, `/status`, `/model <name>`,
`/effort [none|minimal|low|medium|high|xhigh|off]`,
`/files [path]`, `/search <text>`, and `/quit` are local commands. The
equivalent `files` and `search` CLI subcommands do not require API
configuration. Type `/` to open the filtered slash-command picker; use Up/Down
or PageUp/PageDown to select, Enter to run or complete a command, Tab to insert
the selected command, and Esc to dismiss the picker without losing the draft.
PageUp/PageDown continue to scroll the transcript when the picker is closed;
Up/Down browse recent prompts when the picker is closed and the draft is
single-line. Prompt history is kept in memory only.
`/effort` displays the current setting. Set it to `none`, `minimal`, `low`,
`medium`, `high`, or `xhigh`; use `off` to omit the `reasoning_effort` field.
The option is only sent when set; providers that do not support it can leave it
unset in configuration. The model may also propose up to four independent
`delegate_tasks` for parallel analysis. Review the task prompts and approve
before the extra model requests run; read-only subagents receive only their
supplied prompts and explicitly approved workspace text files, with no other
workspace or tool access.
`/watch <file>` polls a workspace file for changes until
`/unwatch` is entered. `/worktrees` lists Git worktrees; `/worktree add <name>`
proposes a detached worktree under `.agent-worktrees/<name>` and requires
`/approve`. `/worktree switch <name>` changes the active workspace to a
registered managed worktree, and `/worktree return` restores the original
workspace. `/worktree remove <name>` asks for approval and uses Git's normal
dirty-worktree protection. Add/remove operations are issued from the original
workspace; use `/worktree return` before managing worktrees after switching.
`/sessions` lists locally saved conversations, while `/session save <name>` and
`/session load <name>` explicitly save or restore the current transcript under
`.agent-sessions/`. Session files are local data, ignored by Git and
workspace listing/search. Configuration is not serialized, but conversation
text is saved verbatim, so do not include secrets in messages.
`/read <relative-path>` explicitly loads a UTF-8
file of at most 32 KiB from the process working directory into conversation
context; it does not read outside that directory. To replace a file, use
`/write <relative-path>`, enter the complete replacement text, review it, then
type `/approve` to save or `/deny` to discard. Writes are capped at 64 KiB,
performed atomically, and cannot target paths outside the working directory
or overwrite symlinks. `/delete <relative-path>` requests approval before
removing one regular workspace file; directories and symlinks are refused.
Workspace listing and literal text search skip
symlinks, `.git`, `target`, `node_modules`, and `.venv`, and have bounded
output. The model may request `read_file`, `delete_file`, `list_files`, or
`search_files`, propose `apply_patch` or `propose_file_write`, request
`run_command`, or propose `run_rust`; each request pauses for explicit approval.
Patches are
unique exact-text replacements, shown as a complete proposed file before
saving.

`run_command` is not an unrestricted shell. It accepts a small allowlist:
read-only `git status --short`, `git diff --stat`, `git log -5 --oneline`,
`git worktree list --porcelain`, or the narrowly scoped
`git worktree add --detach .agent-worktrees/<name> HEAD` and
`git worktree remove .agent-worktrees/<name>`, plus
`cargo fmt --all -- --check`, `cargo check`, `cargo test`, and
`cargo clippy --all-targets -- -D warnings`. Commands run without a shell,
require approval, and are isolated with Linux Bubblewrap or the macOS
Seatbelt `sandbox-exec` profile: network is disabled, writes are restricted to
the workspace (and Git metadata only for approved worktree creation/removal),
execution is limited to 30 seconds, output is capped, and Unix child processes
are stopped when the command exits. Windows uses an AppContainer with no network
capabilities, temporary workspace ACL grants, and a kill-on-close Job Object;
its native runtime tests still need to run on a Windows host.
`run_rust` compiles a proposed Rust program with `rustc` and executes it in
the same sandbox; temporary source and executable files are removed after the
run. No general-purpose model-directed networking, authentication, or
arbitrary shell is provided.

## Scope

This is an early Rust-only foundation: config loading, terminal interface,
streaming compatible-model API calls, bounded workspace listing/search,
user-approved exact-text patches and atomic file replacement, and an
approval-gated allowlisted command runner and sandboxed Rust code mode.
macOS Seatbelt isolation is included but requires validation on a macOS host.
Windows AppContainer isolation is implemented but requires native validation.
MCP/ACP, skills/hooks, provider harnesses, session persistence, additional
worktree operations, and broader tool coverage are not implemented yet.
