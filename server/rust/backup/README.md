# `pocketrisu-backup`

Standalone offline Rust library and CLI for validating, inspecting, and losslessly roundtripping unencrypted PocketRisu `.bin` backup containers.

> Scope: offline `.bin` container format support only. This crate performs no network I/O, makes no SQLite writes, never constructs filesystem paths from entry names, and does not perform an app storage migration.

## Wire Format

An unencrypted PocketRisu `.bin` backup is a flat concatenation of entries until EOF, with no outer header or footer:

```text
[name_len: u32 LE][name: name_len bytes UTF-8][data_len: u32 LE][data: data_len raw bytes]
```

- Matches `encodeBackupEntry` / `parseBackupChunk` in `server/node/server.cjs` and `test/compat/helpers/{encode,decode}.ts`.
- Inner save framing (`database.risudat` raw/compressed/stream/RisuSave v2), assets, archived cold-storage entries, inlays, inlay metadata, and unknown entry types are preserved byte-for-byte without rewriting.

## CLI Contract

```text
pocketrisu-backup inspect <INPUT>
pocketrisu-backup roundtrip <INPUT> <OUTPUT>
```

- **`inspect <INPUT>`**: validates the full container in bounded memory, exits `0` for a supported complete unencrypted backup, and prints aggregate counts and byte totals only (never keys, entry names, contents, or file paths).
- **`roundtrip <INPUT> <OUTPUT>`**: validates and streams all entries (including unknown entry types) losslessly to a temporary sibling file, syncs it, and publishes it to `<OUTPUT>` using a hard link without overwriting an existing path. The destination filesystem must support hard links; otherwise it fails rather than publishing a partial file. It never modifies `<INPUT>` and attempts to remove the temporary file when it returns. Use a private local output directory, especially on Windows where a new file inherits directory permissions.
- Publication exposes only a complete file during normal operation. The directory entry is not guaranteed to survive power loss; keep the input and verify the output before relying on it. An interruption can leave an unpublished sibling temporary file.
- Error messages written to `stderr` never echo entry names, keys, payloads, or filesystem paths.

## Validation Rules

Rejects:

- Empty files, truncated headers, truncated names/payloads, and malformed trailing bytes.
- Unsupported outer containers (e.g. ZIP, gzip, zstd, SQLite, raw RisuSave `database.bin`, PNG) and encrypted outer containers (e.g. OpenSSL `Salted__`, `age-encryption.org/`, PGP).
- Encrypted upstream backups carrying an `encryption.risudat` marker entry.
- Missing, empty (`0`-byte), or duplicate required `database.risudat` entries.
- Any duplicate entry name, empty entry name, NUL byte in an entry name, or invalid UTF-8 entry name.
- Existing destination paths (files, directories, or symlinks) during `roundtrip`.

## Documented Supported Limits

All lengths are validated before allocation:

| Limit | Default | Notes |
| --- | --- | --- |
| `MAX_ENTRY_NAME_BYTES` | `1,024` bytes | Matches upstream `BACKUP_ENTRY_NAME_MAX_BYTES = 1024`. |
| `MAX_ENTRY_DATA_BYTES` | `4,294,967,295` bytes (`u32::MAX`) | Inherent wire format per-entry limit; streamed in fixed chunks without allocating entry size. |
| `MAX_ENTRY_COUNT` | `1,000,000` entries | Bounds in-memory duplicate-name tracking. |
| `MAX_TOTAL_NAME_BYTES` | `64 MiB` (`67,108,864` bytes) | Bounds cumulative name bytes retained for duplicate detection. |
| `STREAM_BUFFER_BYTES` | `64 KiB` (`65,536` bytes) | Fixed streaming read/write buffer size. |

Total backup size is tracked in `u64` with checked arithmetic so multi-GiB containers remain bounded in memory while preventing integer overflow.
