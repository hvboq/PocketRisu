# PocketRisu Rust backend

The Rust HTTP server serves the existing Svelte frontend and implements the PocketRisu API for authentication, SQLite-backed chat and asset storage, model streaming, and backups. The offline backup CLI is a separate binary.

## Local smoke test

From the repository root, use a Rust toolchain with a working native linker:

```sh
cargo run --locked --manifest-path server/rust/Cargo.toml
```

The server binds to `127.0.0.1` and uses `PORT` or port `6001` by default. `GET /healthz` returns `{"status":"ok"}`. To use an OS-selected port and serve an explicit frontend build directory:

```sh
pnpm install --frozen-lockfile
pnpm build
cargo run --locked --manifest-path server/rust/Cargo.toml -- --port 0 --dist dist
```

Open the listening address printed at startup to set the server password and load the frontend. The server stores data under `save/` and defaults to `backups/` for backups, both relative to its working directory. For a clean test instance, start from a separate directory and pass absolute paths to the Cargo manifest and the frontend build.

## Offline backup checks

See [the backup CLI documentation](backup/README.md) for its supported unencrypted `.bin` format and limits. Use a backup **copy** and a new output path in a private directory. `inspect` validates the outer container only; `roundtrip` preserves the inner save bytes without decoding them or writing anything to an app database.

```sh
cargo test --locked --manifest-path server/rust/Cargo.toml --workspace
cargo build --locked --manifest-path server/rust/Cargo.toml -p pocketrisu-backup
```

With Node.js 22.12+ (CI runs 24) and the pnpm dependencies installed, set `POCKETRISU_RUST_BACKUP_BIN` to the **absolute path** to `server/rust/target/debug/pocketrisu-backup` (append `.exe` on Windows). Then run:

```sh
pnpm exec vitest run --config vitest.config.compat.ts test/compat/rust-backup-interop.test.ts
```

The test exports a synthetic backup from a temporary Node server, checks byte equality across the Rust CLI, then imports and re-exports it with a second temporary Node server. It compares chat transcripts, selected setting values, and asset digests. The gate skips when the variable is unset and fails if the configured executable does not work.

## Porting status & handoff

See [HANDOFF.md](HANDOFF.md) for the full porting summary, verification results, cross-environment setup commands, and remaining deployment cutover checklist.
