# PocketRisu Desktop (Tauri 2)

Tauri 2 desktop shell for PocketRisu's existing Svelte 5 frontend.

## Architecture & Real Startup Dependencies

PocketRisu's frontend boots directly into Node-server mode (`globalThis.__NODE__ = true`, `globalThis.__PATCH_SYNC__ = true`) and relies on same-origin relative routes on the self-hosted backend:

- Auth & session lifecycle: `/api/test_auth`, `/api/crypto`, `/api/set_password`, `/api/login`, `/api/token/refresh`, `/api/session` (`HttpOnly; SameSite=Strict` `risu-session` cookie), `/api/session/lock-status`
- SQLite KV, patch sync & assets: `/api/read`, `/api/write`, `/api/patch`, `/api/list`, `/api/remove`, `/api/db/flush`, `/api/asset/:hexKey`, `/api/chat-content/*`, `/api/backup/*`, `/api/db/*`
- Streaming, relays & WebSockets: `/api/model-jobs*`, `/proxy`, `/proxy2`, `/hub-proxy/*`, `/proxy-stream-jobs*` (including `/proxy-stream-jobs/:jobId/ws`)

The experimental Rust server prototype (`server/rust` on the `rust-backend` branch) currently only serves `/healthz` and static files, returning `404` for `/api/*`. Until a Rust backend implements the full PocketRisu API, connect PocketRisu Desktop to an existing PocketRisu Node backend (`server/node/server.cjs`, default `http://127.0.0.1:6001`) or a remote self-hosted instance.

### How the Desktop Shell Works

- **Packaged Frontend**: `tauri.conf.json` bundles `../dist` directly into the Tauri binary (`frontendDist: "../dist"`). In `tauri dev`, frontend requests proxy to Vite (`http://127.0.0.1:5174`) with HMR support.
- **Stable Per-Backend Loopback Origins & Cookie Isolation**: On startup, `src-tauri` assigns each normalized backend URL a deterministic, persisted loopback port (`127.0.0.1:31000..46999`) so WebView `localStorage` (ToS acceptance, plugin metadata, UI state) and IndexedDB survive relaunches and stay isolated across different servers. Because RFC 6265 scopes browser cookies by host rather than port, the bridge also namespaces `Set-Cookie` headers per backend (`__pr_<hash>_<name>`) and filters incoming `Cookie` headers on both HTTP and WebSocket requests so session cookies from one backend can never be forwarded to another.
  - Serves the packaged frontend assets and injects `globalThis.__NODE__ = true; globalThis.__PATCH_SYNC__ = true; globalThis.__POCKETRISU_DESKTOP__ = true;` into `index.html`.
  - Reverse-proxies `/api/*`, `/proxy`, `/proxy2`, `/hub-proxy/*`, and `/proxy-stream-jobs*` (including 1.18.0 routes such as `/api/asset-manifests/*`, `/api/risu-account/*`, `/api/characters/*/archive`, streaming SSE/NDJSON bodies, binary assets, isolated cookies, and WebSocket upgrades) to the pinned self-hosted backend.
- **Backend Setup & Failure Handling**: Before serving `/`, the bridge probes `<backend>/api/test_auth`. If the backend is unreachable, misconfigured, or is the limited Rust prototype (`/healthz` ok + `/api/test_auth` 404), it redirects to the isolated Desktop Control Origin's built-in Backend Setup & Diagnostics page (`/__desktop/setup`). App origins return `404` for `/__desktop/*`. Users can also open **PocketRisu → Backend Settings…** from the native menu at any time.
- **Minimal Native Permissions**: `withGlobalTauri: false`, no filesystem/shell/http/dialog/process plugins, no remote IPC URLs, and only `"core:default"` in `capabilities/default.json`. Desktop setup mutations are served on an isolated loopback control origin and require a per-process random `X-Desktop-Token` plus explicit same-origin loopback `Origin` verification.

## Entry Points

Start your PocketRisu Node backend (in your desired data directory, or default workspace `save/`):

```sh
corepack pnpm run runserver
```

Run desktop development mode (Vite HMR + Tauri window):

```sh
corepack pnpm run tauri:dev
```

Build the packaged desktop binary (and installers):

```sh
corepack pnpm run tauri:build
# Or executable only without installers:
corepack pnpm run tauri:build:nobundle
```

Run Rust bridge & config tests (full desktop build, or headless without WebView/GTK system libraries):

```sh
cargo test --manifest-path src-tauri/Cargo.toml
cargo test --no-default-features --manifest-path src-tauri/Cargo.toml
```

## Optional Environment Variables

- `POCKETRISU_BACKEND_URL` — Override the target backend URL on launch (for example `http://127.0.0.1:6123`).
- `POCKETRISU_BACKEND_CA_CERT` — Path to a PEM-encoded CA certificate to trust for self-hosted/LAN HTTPS backends (applied to both backend probes and HTTP proxy requests).
- `POCKETRISU_DESKTOP_CONFIG_DIR` — Override where `backend.json` is stored (useful for isolated testing).
- `POCKETRISU_DESKTOP_WEBVIEW_DATA_DIR` — Override WebView profile storage directory (useful for isolated testing).
- `POCKETRISU_DESKTOP_BRIDGE_PORT` — Override the deterministic persisted per-backend origin port (`31000..46999`) with an explicit fixed loopback port.
- `POCKETRISU_DESKTOP_BRIDGE_ADDR_FILE` — Write the active loopback bridge URL to a file once listening.
