# caix-collector

Source code of `caix`, the collector for the [Allowance Index](https://allowanceindex.tech). It is public so you can check what it reads and what it sends.

- Reads: Claude Code, Codex and Antigravity session files, which also hold your conversations. CAIX keeps only the fields named in `crates/caix-core/src/codex.rs`, `claude.rs`, `antigravity.rs` and `status.rs`, and skips the rest without decoding it.
- Sends: only the records encoded in `crates/caix-core/src/inbox.rs`, `inbox/checkins.rs` and `health.rs`. Every request is a `curl` call in `request_with_timeout()` in `crates/caix-pilot/src/inbox.rs`.

Build: `cargo build --release`. Install: [allowanceindex.tech/download](https://allowanceindex.tech/download/). Privacy: [PRIVACY.md](PRIVACY.md). Licence: [LICENSE](LICENSE).
