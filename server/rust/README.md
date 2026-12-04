# PocketRisu Rust backend prototype

This branch keeps the Svelte frontend and existing Node backend unchanged. The Rust HTTP server is not a drop-in replacement: it does not open a SQLite database, implement PocketRisu application routes, or enable Node-mode frontend behavior. The offline backup CLI is a separate binary.

## Local smoke test

From the repository root, use a Rust toolchain with a working native linker:

```sh
cargo run --locked --manifest-path server/rust/Cargo.toml
```

The server binds only `127.0.0.1:16177` by default. `GET /healthz` returns `{"status":"ok"}`. To use an OS-selected port and serve an explicit frontend build directory:

```sh
pnpm install --frozen-lockfile
pnpm build
cargo run --locked --manifest-path server/rust/Cargo.toml -- --port 0 --dist dist
```

Use the listening address printed at startup. Pass only a trusted frontend build directory. Static serving is only a smoke test and accepts canonical portable paths; it never serves `/api` or `/healthz` content from `dist`. Unported routes return `404`.

## Offline backup checks

See [the backup CLI documentation](backup/README.md) for its supported unencrypted `.bin` format and limits. Use a backup **copy** and a new output path in a private directory. `inspect` validates the outer container only; `roundtrip` preserves the inner save bytes without decoding them or writing anything to an app database.

```sh
cargo test --locked --manifest-path server/rust/Cargo.toml
cargo test --locked --manifest-path server/rust/backup/Cargo.toml
cargo build --locked --manifest-path server/rust/backup/Cargo.toml
```

With Node.js 22.12+ (CI runs 24) and the pnpm dependencies installed, set `POCKETRISU_RUST_BACKUP_BIN` to the **absolute path** to `server/rust/backup/target/debug/pocketrisu-backup` (append `.exe` on Windows). Then run:

```sh
pnpm exec vitest run --config vitest.config.compat.ts test/compat/rust-backup-interop.test.ts
```

The test exports a synthetic backup from a temporary Node server, checks byte equality across the Rust CLI, then imports and re-exports it with a second temporary Node server. It compares chat transcripts, selected setting values, and asset digests. The gate skips when the variable is unset and fails if the configured executable does not work.
