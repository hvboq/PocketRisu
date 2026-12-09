# PocketRisu Rust 풀 백엔드 포팅 핸드오프 (`HANDOFF.md`)

다른 환경이나 다음 세션에서 `feat/rust-full-backend` 브랜치 작업을 바로 이어갈 수 있도록 현재 상태, 완료 내역, 검증 결과, 실행 방법, 남은 후속 작업을 정리한 문서입니다.

---

## 1. 브랜치 및 현재 상태

- **원격 저장소 / 브랜치**: `origin` (`https://github.com/hvboq/PocketRisu.git`) / `feat/rust-full-backend` (기반: `origin/main` `26863e54`)
- **패리티 범위**: Node 백엔드(`server/node/{server,model-jobs,request-logs}.cjs`)의 활성 HTTP/WS 라우트 **116 / 116개**가 Rust 백엔드(`server/rust`)에 구현됨 (`server/rust` 서버 + `server/rust/backup` 오프라인 백업 CLI + `src-tauri` 데스크톱 브리지)
- **로컬 데이터/툴체인 참고**:
  - 저장소의 `save/`, `backups/`, `dist/`, `server/rust/target/`, `src-tauri/target/`, `node_modules/`는 `.gitignore`로 추적 제외되어 있음
  - Windows 크로스/로컬 환경에서 시스템 기본 Node 버전과 `better-sqlite3` 네이티브 모듈 ABI가 다를 경우 **Node 24** 사용 권장 (CI 기준 Node 24 / `pnpm@10.34.1`)

---

## 2. 커밋별 · 영역별 완료 내역

### 기존 단계별 Rust 포팅 커밋
- **Phase 1 (`2d8ff665`)**: 인증, 세션 락, SQLite KV/엔티티, 채팅/스토리지, 프록시, 모델 잡 구현
- **Phase 2 (`8520add4`)**: 백업 임포트/익스포트, 에셋 매니페스트, 캐릭터 아카이브, 스냅샷, DB 유지보수 구현
- **Phase 3a (`ffd59b16`)**: 구 세이브 폴더 마이그레이션, 로그/요청 로그 DB, `proxy-stream` WebSocket, Google SA, WebP 인레이 구현
- **Phase 3b (`60cc1499`)**: Risu 계정 임포트, ops/터널/셀프 업데이트 라우트, HTTPS TLS 지원 구현

### 통합 하드닝 · 패리티 · 컷오버 커밋
1. **Tauri 데스크톱 커스텀 CA TLS/WSS 검증**
   - `src-tauri/src/bridge.rs`, `src-tauri/src/probe.rs`, `src-tauri/tests/fixtures/backend-*.pem`: 커스텀 백엔드 CA 인증서 기반 HTTPS 및 WSS 검증(`tokio_tungstenite::connect_async_tls_with_config`)과 테스트 픽스처 추가
2. **백엔드 보안 · 데이터 무결성 하드닝**
   - `server/rust/src/risu_save.rs`, `server/node/utils.cjs`, `server/node/server.cjs`: MessagePack `0xc1` 마커 및 비객체 최상위 루트 거부, 백업 임포트 진행 중 유지보수/매니페스트/아카이브/쓰기 라우트 `409 Conflict` 차단
   - `server/rust/tests/model_jobs_concurrency.rs`, `server/node/model-jobs.test.ts`: 모델 잡 동시성 및 백엔드 하드닝 회귀 테스트 추가
3. **대규모 히스토리 · 동기화 · 멀티 캐릭터 제어 평면 · 부팅 안정화**
   - 서버/클라이언트 지문 캐시 및 델타 동기화: `server/rust/src/chat_fingerprint.rs`, `server/node/chatFingerprint.cjs`, `src/ts/storage/chatBodyDigest.ts`, `src/ts/storage/chatDeltaSync.ts`
   - 멀티 캐릭터 제어 평면 및 비파괴 충돌 복구 UX: `src/ts/status/chatSyncConflict.ts`, `src/lib/UI/GUI/chatConflictRecovery.ts`, `src/lib/UI/GUI/ConversationActivity*`, `src/lib/ChatScreens/composerDraft.svelte.ts`, `src/lang/*`
   - 부팅 시 `DBState.db.modules` 미초기화 크래시 방어: `src/ts/process/modules.ts`, `src/ts/stores.svelte.ts`, `src/ts/process/modules.test.ts`
4. **교차 세션 캐시 CAS · 인레이 드래프트 검사 · 스트림 소켓 해제 · 셀프 업데이트 패리티**
   - 교차 세션 LLM 번역 캐시 CAS: `x-kv-etag` / `x-if-match` → `409 KV_ETAG_MISMATCH` (`server/rust/src/storage_routes.rs`, `src/ts/storage/persistentKv.ts` 경량 임포트 분리)
   - 드래프트 참조 검사 인레이 삭제(`/api/inlays/create`, `/api/inlays/remove-with-draft-check`) 및 멈춘 업스트림 소켓 즉시 해제(`DELETE /proxy-stream-jobs/:jobId`)
   - `server/rust/tests/phase3a_parity.rs` 통합 테스트 3종 추가
   - `/api/self-update` 5건 패리티/데이터 보호 수정 (`server/rust/src/ops_routes.rs`, `server/rust/src/backup.rs`): `save/__backup_path` 커스텀 백업 디렉터리 보존, `.installed-manifest` 기반 사용자 충돌 파일 `backups/update-conflict-v{ver}/` 대피, `dist/index.html` 검증, `scripts/` 동기화, Windows `.update-tmp\new-bin` → `bin\` 교체/롤백 및 순수 ASCII 배치 재시작
5. **실행 스크립트 · 런처 · CI · 호환성 테스트 연동**
   - `package.json`: `build:rust`, `runserver:rust`, `test:rust` 스크립트 추가
   - `scripts/portable/launcher.c`: `bin\pocketrisu-server.exe` 우선 기동 (`POCKETRISU_BACKEND=node` 설정 시 Node 폴백)
   - `.github/workflows/pr-check.yml`: Rust 서버 워크스페이스 빌드 후 `POCKETRISU_SERVER_BIN` 및 `POCKETRISU_RUST_BACKUP_BIN`으로 `pnpm test:compat` 실행
   - `test/compat/chat-store-cold-load.test.ts`, `test/compat/session-claim.test.ts`, `test/compat/snapshot-key-collision.test.ts`: Node `NODE_OPTIONS=--require` 결함 주입 서브테스트 `skipIf(Boolean(process.env.POCKETRISU_SERVER_BIN))` 처리
   - `test/compat/session-write-cap.test.ts`: 백업 임포트 중 활성 임포트 `409 Another import is already in progress` 가드와 잠금 복구(`423` vs `409`) 검증 및 `try/finally` 스트림 정리

---

## 3. 검증 완료 현황

- `cargo clippy --locked --manifest-path server/rust/Cargo.toml --workspace --all-targets -- -D warnings`: 통과 (`0` warnings)
- `cargo test --locked --manifest-path server/rust/Cargo.toml --workspace`: **88 / 88 통과**
- `cargo test --locked --no-default-features --manifest-path src-tauri/Cargo.toml` & `clippy`: **32 / 32 통과** (`0` warnings)
- `svelte-check --tsconfig ./tsconfig.json`: **`0 errors and 0 warnings`**
- 프론트엔드 Vitest (`vitest run`): **152 / 152 파일** (`2,227 passed | 3 skipped`)
- 서버 Vitest (`vitest run --config vitest.config.server.ts`): **19 / 19 파일** (`261 / 261 통과`)
- `node scripts/check-help-keys.mjs` (431 EN / 431 KO 키), `node scripts/portable/gen-server-deps.cjs`, `vite build --sourcemap`: 통과
- `test/compat/session-write-cap.test.ts`: 수정 후 **Rust / Node 양쪽 3 / 3 통과** (`test:compat` 30개 파일 전체는 `session-write-cap.test.ts` 수정 직전 기준 29개 파일 Rust/Node 통과; 새 환경에서 아래 전체 재실행 명령으로 한 번에 재확인 권장)

---

## 4. 다른 환경에서 작업 이어가기 (Quick Start)

### 4-1. 체크아웃 및 의존성 설치
```bash
git fetch origin
git checkout feat/rust-full-backend
pnpm install --frozen-lockfile
```

### 4-2. 빌드 및 Rust 서버 실행
```bash
pnpm build
pnpm build:rust
cargo run --release --locked --manifest-path server/rust/Cargo.toml -- --port 6001 --dist dist
```

### 4-3. 전체 검증 실행 (Linux / macOS bash 기준)
```bash
pnpm check
pnpm test
pnpm test:rust
cargo clippy --locked --manifest-path server/rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --locked --no-default-features --manifest-path src-tauri/Cargo.toml

# Node 기준 호환성 테스트
POCKETRISU_RUST_BACKUP_BIN="$PWD/server/rust/target/release/pocketrisu-backup" \
  pnpm test:compat

# Rust 서버 기준 호환성 테스트
POCKETRISU_SERVER_BIN="$PWD/server/rust/target/release/pocketrisu-server" \
POCKETRISU_RUST_BACKUP_BIN="$PWD/server/rust/target/release/pocketrisu-backup" \
  pnpm test:compat
```

### 4-4. Windows PowerShell 참고
```powershell
# better-sqlite3 ABI 일치를 위해 Node 24를 PATH 선두에 추가
$env:PATH = "C:\path\to\node-v24.x-win-x64;" + $env:PATH
pnpm build
cargo build --release --locked --manifest-path server/rust/Cargo.toml --workspace
$env:POCKETRISU_SERVER_BIN = "$PWD\server\rust\target\release\pocketrisu-server.exe"
$env:POCKETRISU_RUST_BACKUP_BIN = "$PWD\server\rust\target\release\pocketrisu-backup.exe"
pnpm test:compat
```

> **Windows 툴체인 메모**: MSVC SDK(`windows-msvc`)가 없는 환경에서는 `+stable-x86_64-pc-windows-gnullvm` + LLVM `lld` 타깃이 필요할 수 있습니다. 표준 Windows SDK 또는 Linux/macOS 환경에서는 기본 `cargo` 툴체인으로 바로 빌드됩니다.

---

## 5. 남은 후속 작업 (Next Steps)

1. **전체 `test:compat` 및 Tauri 데스크톱 feature 빌드 확인**
   - 최신 `session-write-cap.test.ts` 포함 30개 파일 전체를 `pnpm test:compat` (Rust/Node 양쪽)로 한 번에 재실행
   - 데스크톱 타깃 환경에서 `cargo test --locked --manifest-path src-tauri/Cargo.toml` (WebView/desktop feature 포함) 확인
2. **배포 · 패키징 파이프라인 Rust 전환 정책 확정 및 반영**
   - [`.github/workflows/release.yml`](../../.github/workflows/release.yml): 포터블 패키지에 플랫폼별 `pocketrisu-server` / `pocketrisu-backup` 바이너리 빌드·동봉 여부 결정 및 `scripts/portable/launcher.c` Windows MSYS2 빌드 통합 확인
   - [`Dockerfile`](../../Dockerfile), [`server.sh`](../../server.sh), [`server.bat`](../../server.bat): 기본 런타임을 Rust 서버로 전환할지 또는 병행 유지할지 확정 후 반영
3. **실사용 DB E2E 스모크 테스트**
   - 격리/복사본 실사용 DB로 로그인, 캐릭터/채팅 로드, 모델 스트리밍(`proxy-stream` WS), 백업 익스포트/임포트, `/api/self-update` 스테이징 플로우 및 브라우저 콘솔 점검
4. **(선택) 캐릭터 패키지 임포트 durability 보강 검토**
   - `src/ts/characterPackage.ts`에서 임포트 성공 알림 전 `flushSaves()` / `requestImmediateSave()` 대기 여부를 별도 작업으로 검토
5. **업스트림 동기화 및 PR 오픈**
   - `upstream/main` 최신 커밋 병합/리베이스 필요 여부 확인 후 PR 생성 및 `pr-check.yml` CI 전체 통과 확인
