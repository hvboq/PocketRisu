# PocketRisu Desktop

The Tauri 2 desktop app includes the PocketRisu Svelte frontend and connects to a self-hosted PocketRisu server for authentication, chat data, assets and model requests.

## Run the app

Start your existing PocketRisu Node server. To use the server in this checkout, run the following from the repository root using Node 22.12 or later.

```sh
corepack pnpm install --frozen-lockfile
corepack pnpm run runserver
```

Launch the desktop executable. It connects to `http://127.0.0.1:6001` by default. Use **PocketRisu → Backend Settings** to connect to another server. The setup screen also opens if the server is offline or cannot provide the PocketRisu API. The current Rust server provides health checks and static files only.

## Develop and build

Install Rust and the Tauri desktop prerequisites for your operating system. Windows builds use Visual Studio C++ Build Tools, the Windows SDK and the WebView2 runtime. Run the following from the repository root after installing the JavaScript dependencies.

```sh
corepack pnpm run tauri:dev
corepack pnpm run tauri:build
```

For an executable without an installer, run `corepack pnpm run tauri:build:nobundle`. The Windows executable is written to `src-tauri/target/release/pocketrisu-desktop.exe`. Run the native tests with `cargo test --locked --manifest-path src-tauri/Cargo.toml`.

The desktop bridge serves the packaged frontend on loopback and forwards API calls, binary responses, streaming requests and WebSockets to the selected backend. Development mode serves frontend assets through Vite on port 5174. Each backend normally gets its own persistent loopback port and cookie namespace so its WebView storage survives relaunches. Desktop setup and control endpoints (`/__desktop/*`) run on a separate ephemeral loopback origin isolated from the web app's origin and support port reassignment if a saved local port becomes busy.

## Configuration

| Environment variable | Effect |
| --- | --- |
| `POCKETRISU_BACKEND_URL` | Select a backend URL at startup. |
| `POCKETRISU_DESKTOP_CONFIG_DIR` | Set the directory for the saved backend and port assignments. |
| `POCKETRISU_DESKTOP_WEBVIEW_DATA_DIR` | Set the WebView profile directory for isolated testing. |
| `POCKETRISU_DESKTOP_BRIDGE_PORT` | Pin a port for single-backend development. With a fixed port the WebView shares one storage origin across backend changes. |
| `POCKETRISU_DESKTOP_BRIDGE_ADDR_FILE` | Write the active loopback URL to a file. |
