Maki is an AI coding agent (like Claude Code and opencode), that is built bottom up to optimize costs and number of tokens used, while not sacrificing performance too much.

## Code guidelines

- No trivial comments
- Minimal bloat (KISS, DRY, SRP)
- No unnecessary state (variables, fields, arguments)
- Each line of code should justify its existence
- Latest Rust features can be used
- No wildcard imports
- Import types at top of file and use short names everywhere (e.g. `use std::sync::Arc;` then `Arc<T>`, never `std::sync::Arc<T>` inline)
- Keep consts at top of file, right after imports
- Explicit error handling with `Result<T, E>` over panics
- Use `color_eyre` when the specific error is not as important
- Use custom error types using `thiserror` for domain-specific errors
- Place unit tests in the same file using `#[cfg(test)]` modules
- Add dependencies to global `Cargo.toml`, and then set workspace=true in specific package
- Try solving with existing dependencies before adding new ones
- Prefer well-maintained crates from crates.io
- Be mindful of allocations in hot paths
- Prefer structured logging (wide logs with a bunch of useful fields)
- Use #[test_case] when writing tests, and use snake_case for naming the tests
- No need for bullshit tests (e.g. tautology)
- Make sure tests are not flaky (no weird sleeps)
- No inline magic numbers or strings
- In tests const error/status messages and assert against the shared constant
- Add #[derive(Copy)] only on structs with 1 primitive field

## Testing

Cheapest first, and scope to the crate you touched while iterating:

- `just check` (or `cargo check -p <crate> --all-targets`)
- `just lint` - `cargo clippy --all --all-targets -- -D warnings`
- `just test` - `cargo nextest run --workspace`
- Snapshot tests use insta. After an intended change, accept it with `cargo insta review` (or rerun the test with `INSTA_UPDATE=always`) and commit the `.snap` files. Never edit a `.snap` by hand.

Read `justfile` for more.

Dev builds skip debug info for deps and vendored C (our crates keep it); to debug into a dep set `[profile.dev.package.<name>] debug = true`.

## Nix

`nix develop` (dev shell), `nix build`, `nix fmt` (nixfmt), `nix flake check` (includes git-dep-hashes drift).

## Architecture

Rust workspace, key crates in root dir:

- maki-protocol: The contract between a session host and its clients: `SessionApi`, commands, events and their fold `SessionView`
- maki-server: The session host (`LocalHost`): runs the agent, owns queue, asks and settings, writes the session file
- maki-ui: Uses ratatui for an interactive UI (elm like architecture). A client, builds without maki-server
- maki-providers: Integration with LLM providers via APIs (e.g. Anthropic, Z.AI, xAI)
- maki-agent: An async agent loop that runs on tokio
- maki-interpreter: code_execution tool implementation using pydantic/monty (a minimal python sandbox)
- maki-storage: Persistent state across runs (e.g. sessions, auth)
- maki-config: User config
- maki-lua: Lua plugin system (API mirrored from neovim for plugin compatibility), built-in plugins in ./plugins dir
- maki-acp: The wires: ACP ndjson stdio server, the native wire between maki processes with its client `RemoteHost`, and the background host per folder
- maki-features: No code, only dependency features, so that `-p CRATE` and the whole workspace share what is compiled. `scripts/check_features.py` says what is missing

Every frontend is a client of `SessionApi`: TUI, `-p`, SDK and ACP. `maki-protocol/DECISIONS.md` explains the whole (what lives where, what is stored when) and why it is so.

Built-in lua plugins live in ./plugins, one directory each; list the directory for the current set. Not obvious from the names: index (return a compact skeleton of a source file using tree-sitter), languages (Wasm grammars and index specs for the languages not compiled in, loaded lazily), code_execution (python sandbox).

Invariant: requests are append-only. Never rebuild `system`/`tools` or edit earlier messages mid-session: it voids the prompt cache everywhere and invalidates (or 400s) Anthropic thinking blocks bound to the prefix. Use a context update (`context_update` in `maki-agent/src/agent/frame.rs`) or an announced new frame. Contract tests: `assert_append_only` in `maki-agent/src/agent/run.rs`.

Invariant: the serde of `Message`, `ContentBlock`, `FactsUpdate` and `PromptFacts` is public API (session files, `maki session export`, Lua). Fields are only added, with defaults. Variants are only added. Content an older build must not lose goes in a new `ContentBlock` variant, never a field. Only `ContentBlock` keeps a variant it does not know, so a new variant of any other enum in them (`Role`, `MessageKind`, `PlanChange`) needs a `LOG_FORMAT_VERSION` bump, or an older build drops the whole message.

Invariant: a session is the fold of its events. What a client can see of it changes by a `SessionEvent`, and only the host writes its file.

Invariant: both sides of the native wire have the same schema. Protocol types change freely, with the schema snapshot and `WIRE` in `maki-acp/src/native/mod.rs` (its test says what to paste).

Invariant: no `Drop` in maki-lua touches the Lua VM. Anything Lua owns can be dropped inside a Luau GC sweep, where any `Lua` call aborts the process: a `UserData` field, a closure capture, or a local held across an `.await` in a Lua-callable async fn. Such a type holds no `Lua` (move the `Drop` onto a field, like `ScopeEnd`), takes no lock that is ever held across a Lua call, and leaves VM work for a safe point (like `JobReaper`). Dropping a `RegistryKey` is fine, because `collect_turn_garbage` frees its value at turn end. Run Lua callbacks with `Function::call_async` (clippy bans `Thread::into_async`), so a dropped call ends at once instead of waiting for the GC. Each such type gets a case in `dropped_by_collector_releases_its_hold` (`maki-lua/src/runtime.rs`).

## Docs

Homepage: ./site/. User docs: ./site/docs/.

Generated by `maki-docgen` (`just gen-docs` / `just gen-docs-check`): tools, providers, configuration, lua-api, plugins, keybindings, commands, folder-trust.

Hand-written: everything else under `site/docs/content`, including the docs index.

Style, tone, and structure rules: `site/docs/AGENTS.md`. Read it before writing any docs.
