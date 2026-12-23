Maki is an AI coding agent (like Claude Code and opencode), that is built bottom up to optimize costs and number of tokens used, while not sacrificing performance too much.

## Code guidelines

- No trivial comments
- Minimal bloat (KISS, DRY, SRP)
- No unnecessary state (variables, fields, arguments)
- Each line of code should justify its existence
- Follow Rust idioms and best practices
- Latest Rust features can be used
- Descriptive variable and function names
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
- Provide helpful error messages
- Use #[test_case] when writing tests, and use snake_case for naming the tests
- No need for bullshit tests (e.g. tautology)
- Make sure tests are not flaky (no weird sleeps)
- No inline magic numbers or strings
- In tests const error/status messages and assert against the shared constant
- Add #[derive(Copy)] only on structs with 1 primitive field
- NO TRIVIAL COMMENTS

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

- maki-ui: Uses ratatui for an interactive UI (elm like architecture)
- maki-providers: Integration with LLM providers via APIs (e.g. Anthropic, Z.AI, xAI)
- maki-agent: An async agent loop that runs on tokio
- maki-interpreter: code_execution tool implementation using pydantic/monty (a minimal python sandbox)
- maki-storage: Persistent state across runs (e.g. sessions, auth)
- maki-config: User config
- maki-lua: Lua plugin system (API mirrored from neovim for plugin compatibility), built-in plugins in ./plugins dir
- maki-fs: Leaf crate owning the `FsBackend` trait, `FsError`, the shared grep types, and the glob/grep walks. Both backends implement it (`HostFs` in maki-agent, `SandboxFs` in maki-sandbox) so sandboxed and host tools agree byte-for-byte. Depends on no other workspace crate.
- maki-sandbox: Filesystem and process sandboxing using Linux user/mount/pid namespaces with pivot_root. Forks a supervisor in the host PID namespace and a PID 1 below it that runs inside an isolated filesystem (workspace bind-mounted to `/home/maki/workspace`) with a fresh `/proc`, so host processes stay hidden. The project's `.maki` folder is masked with an empty tmpfs, and a missing one is created empty so the sandbox cannot plant it. Profiles can mask further paths (e.g. `~/.cargo/credentials.toml`), with missing files skipped. The child communicates with the parent over a Unix socket IPC. Command execution uses raw `fork()+execve()` instead of `std::process::Command` because `posix_spawnp` fails inside user+mount namespaces. The child answers glob/grep by calling `maki_fs::search` directly. `sandbox-shell` binary provides an interactive CLI for testing sandbox behavior.
- maki-acp: ACP ndjson stdio server

The sandbox needs maki's AppArmor profile loaded whenever AppArmor restricts unprivileged user namespaces. With `kernel.apparmor_restrict_unprivileged_userns=1` AppArmor confines an unconfined process to `unprivileged_userns` on `unshare(CLONE_NEWUSER)`, denying the `CAP_SYS_ADMIN` that `unshare(CLONE_NEWNS)`/`mount`/`pivot_root` need inside the new namespace. Do not tell users to set the sysctl to 0: `bwrap` works with it at 1 because of `/etc/apparmor.d/bwrap-userns-restrict`. `maki-sandbox/src/apparmor.rs` renders the equivalent profile and prints the install commands.

Built-in lua plugins in ./plugins: index (return a compact skeleton of a source file using tree-sitter), languages (Wasm grammars and index specs for the languages not compiled in, loaded lazily), bash, glob, question, skill, memory, webfetch, websearch, todo_write, read, write, edit, task, code_execution (python sandbox), batch.

Invariant: requests are append-only. Never rebuild `system`/`tools` or edit earlier messages mid-session: it voids the prompt cache everywhere and invalidates (or 400s) Anthropic thinking blocks bound to the prefix. Use a context update (`context_update` in `maki-agent/src/agent/frame.rs`) or an announced new frame. Contract tests: `assert_append_only` in `maki-agent/src/agent/run.rs`.

Invariant: the serde of `Message`, `ContentBlock`, `FactsUpdate` and `PromptFacts` is public API (session files, `maki session export`, Lua). Fields are only added, with defaults. Variants are only added. Content an older build must not lose goes in a new `ContentBlock` variant, never a field. Only `ContentBlock` keeps a variant it does not know, so a new variant of any other enum in them (`Role`, `MessageKind`, `PlanChange`) needs a `LOG_FORMAT_VERSION` bump, or an older build drops the whole message.

Invariant: no `Drop` in maki-lua touches the Lua VM. Anything Lua owns can be dropped inside a Luau GC sweep, where any `Lua` call aborts the process: a `UserData` field, a closure capture, or a local held across an `.await` in a Lua-callable async fn. Such a type holds no `Lua` (move the `Drop` onto a field, like `ScopeEnd`), takes no lock that is ever held across a Lua call, and leaves VM work for a safe point (like `JobReaper`). Dropping a `RegistryKey` is fine, because `collect_turn_garbage` frees its value at turn end. Run Lua callbacks with `Function::call_async` (clippy bans `Thread::into_async`), so a dropped call ends at once instead of waiting for the GC. Each such type gets a case in `dropped_by_collector_releases_its_hold` (`maki-lua/src/runtime.rs`).

## Docs

Homepage: ./site/. User docs: ./site/docs/.

Generated by `maki-docgen` (`just gen-docs` / `just gen-docs-check`): tools, providers, configuration, lua-api, plugins, keybindings, commands, folder-trust.

Hand-written: quick-start, permissions, skills, mcp, cli, headless, acp, token-economy, context, language-packs, and the docs index.

Style, tone, and structure rules: `site/docs/AGENTS.md`. Read it before writing any docs.
