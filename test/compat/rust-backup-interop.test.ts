/**
 * Independent synthetic Node -> Rust -> Node backup parity gate.
 *
 * Skips in default `pnpm run test:compat` when POCKETRISU_RUST_BACKUP_BIN is
 * absent; fails RED (never falls back to a mock) when set to an invalid,
 * non-absolute, missing, or failing binary.
 */
import { describe, test, expect, afterAll } from 'vitest'
import { execFile } from 'node:child_process'
import { createHash } from 'node:crypto'
import { constants as fsConstants } from 'node:fs'
import { access, mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'
import { normalizeBackup, fingerprintAssets } from './helpers/normalize.js'
import { encodeBackup } from './helpers/encode.js'

const execFileAsync = promisify(execFile)
const ENV_KEY = 'POCKETRISU_RUST_BACKUP_BIN'
const CLI_TIMEOUT_MS = 20_000
const LOOPBACK_PRELOAD = fileURLToPath(new URL('./helpers/rust-loopback-preload.cjs', import.meta.url))
const CORE_SETTINGS = [
  'apiType', 'mainPrompt', 'jailbreak', 'globalNote', 'temperature',
  'maxContext', 'maxResponse', 'frequencyPenalty', 'PresensePenalty',
  'selectedCharacter', 'personas',
] as const

const hasRustBinEnv = Object.prototype.hasOwnProperty.call(process.env, ENV_KEY)
const servers: ServerHandle[] = []
const tempDirs: string[] = []

afterAll(async () => {
  await Promise.allSettled([
    ...servers.map(s => s.cleanup()),
    ...tempDirs.map(d => rm(d, { recursive: true, force: true })),
  ])
})

async function createWorkDir(): Promise<string> {
  const dir = await mkdtemp(path.join(tmpdir(), 'risu-rust-parity-'))
  tempDirs.push(dir)
  return dir
}

async function spawnConfinedServer(): Promise<ServerHandle> {
  const preloadFlag = `--require ${JSON.stringify(LOOPBACK_PRELOAD)}`
  const existing = process.env.NODE_OPTIONS?.trim()
  const srv = await spawnServer({
    env: {
      NODE_OPTIONS: existing ? `${existing} ${preloadFlag}` : preloadFlag,
      RISU_UPDATE_CHECK: 'false',
      RISU_TUNNEL_DISABLED: 'true',
    },
  })
  servers.push(srv)
  expect(srv.port).not.toBe(6001)
  return srv
}

async function resolveRustBin(): Promise<string> {
  const binPath = (process.env[ENV_KEY] ?? '').trim()
  if (!binPath) throw new Error(`${ENV_KEY} is set but empty`)
  if (!path.isAbsolute(binPath)) throw new Error(`${ENV_KEY} must be an absolute path: ${binPath}`)
  const info = await stat(binPath)
  if (!info.isFile()) throw new Error(`${ENV_KEY} must point to a regular file: ${binPath}`)
  if (process.platform !== 'win32') await access(binPath, fsConstants.X_OK)
  return binPath
}

async function expectCliRejection(binPath: string, inputPath: string, outputPath: string): Promise<void> {
  let err: (NodeJS.ErrnoException & { killed?: boolean; signal?: string | null }) | undefined
  try {
    await execFileAsync(binPath, ['roundtrip', inputPath, outputPath], {
      timeout: CLI_TIMEOUT_MS,
      windowsHide: true,
    })
  } catch (e) {
    err = e as NodeJS.ErrnoException & { killed?: boolean; signal?: string | null }
  }
  expect(err, 'Expected Rust CLI to reject bad input').toBeDefined()
  expect(err?.killed).toBeFalsy()
  expect(typeof err?.code === 'number' && err.code !== 0, `Expected non-zero exit code, got ${String(err?.code)}`).toBe(true)
  await expect(stat(outputPath)).rejects.toMatchObject({ code: 'ENOENT' })
}

const projectTranscripts = (raw: Record<string, unknown>) =>
  (Array.isArray(raw.characters) ? raw.characters : [])
    .map((c: any) => ({
      chaId: String(c?.chaId ?? ''),
      name: String(c?.name ?? ''),
      chats: (Array.isArray(c?.chats) ? c.chats : []).map((chat: any) => ({
        name: String(chat?.name ?? ''),
        messages: (Array.isArray(chat?.message) ? chat.message : []).map((m: any) => ({
          role: String(m?.role ?? ''),
          data: String(m?.data ?? ''),
        })),
      })),
    }))
    .sort((a, b) => a.chaId.localeCompare(b.chaId))

const projectSettings = (raw: Record<string, unknown>) =>
  Object.fromEntries(CORE_SETTINGS.map(k => [k, raw[k]]))

describe.skipIf(!hasRustBinEnv)('Node -> Rust -> Node backup parity gate', () => {
  test('roundtrips synthetic chats, settings, and binary assets losslessly between two isolated Node servers', async () => {
    const rustBin = await resolveRustBin()

    // Synthetic seed with chats, settings, default assets, plus a non-UTF8 0x00..0xff binary blob.
    const binaryPayload = Buffer.from([
      0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
      0x00, 0x7f, 0x80, 0xfe, 0xff,
      ...Array.from({ length: 256 }, (_, i) => i),
    ])
    const binaryAssetName = Buffer.from('synthetic-binary-asset.png').toString('hex')
    const binaryAssetHash = createHash('sha256').update(binaryPayload).digest('hex')
    const seed = Buffer.concat([
      createSeedBackup({ characterCount: 2, chatsPerCharacter: 2, messagesPerChat: 4, includeAssets: true }),
      encodeBackup([{ name: binaryAssetName, data: binaryPayload }]),
    ])

    // 1. Node A imports synthetic seed and exports actual .bin.
    const srvA = await spawnConfinedServer()
    const clientA = await createClient(srvA.port, srvA.password)
    expect((await clientA.importBackup(seed)).ok).toBe(true)

    const exportA = await clientA.exportBackup()
    expect(exportA.byteLength).toBeGreaterThan(0)
    const normA = normalizeBackup(exportA)
    const assetsA = fingerprintAssets(exportA)
    expect(assetsA).toEqual(fingerprintAssets(seed))
    expect(assetsA).toContainEqual({ name: binaryAssetName, hash: binaryAssetHash })
    expect(projectSettings(normA.raw)).toMatchObject({
      apiType: 'openai',
      temperature: 80,
      maxContext: 4000,
      maxResponse: 300,
      frequencyPenalty: 70,
      PresensePenalty: 70,
    })

    // 2. External Rust CLI roundtrip: `roundtrip INPUT OUTPUT`.
    const workDir = await createWorkDir()
    const inputPath = path.join(workDir, 'node-a-export.bin')
    const outputPath = path.join(workDir, 'rust-roundtrip.bin')
    await writeFile(inputPath, exportA)

    await execFileAsync(rustBin, ['roundtrip', inputPath, outputPath], {
      timeout: CLI_TIMEOUT_MS,
      windowsHide: true,
    })

    // Input must remain untouched and Rust output must be an exact lossless archive match.
    expect((await readFile(inputPath)).equals(exportA)).toBe(true)
    const rustOutput = await readFile(outputPath)
    expect(rustOutput.equals(exportA)).toBe(true)

    // 3. Isolated Node B imports Rust output, re-exports, and verifies full parity.
    const srvB = await spawnConfinedServer()
    expect(srvB.port).not.toBe(srvA.port)
    expect(srvB.cwd).not.toBe(srvA.cwd)
    const clientB = await createClient(srvB.port, srvB.password)

    const importB = await clientB.importBackup(rustOutput)
    expect(importB.ok).toBe(true)
    expect(importB.coldStorageFailed ?? 0).toBe(0)

    const exportB = await clientB.exportBackup()
    const normB = normalizeBackup(exportB)
    expect(normB.normalized.characterCount).toBe(normA.normalized.characterCount)
    expect(normB.normalized.characters).toEqual(normA.normalized.characters)
    expect(normB.normalized.personaCount).toBe(normA.normalized.personaCount)
    for (const key of normA.normalized.settingKeys) {
      expect(normB.normalized.settingKeys).toContain(key)
    }
    expect(projectTranscripts(normB.raw)).toEqual(projectTranscripts(normA.raw))
    expect(projectSettings(normB.raw)).toEqual(projectSettings(normA.raw))
    expect(fingerprintAssets(exportB)).toEqual(assetsA)
  })

  test('rejects missing input with non-zero exit and writes no output', async () => {
    const rustBin = await resolveRustBin()
    const workDir = await createWorkDir()
    await expectCliRejection(
      rustBin,
      path.join(workDir, 'missing.bin'),
      path.join(workDir, 'missing-out.bin'),
    )
  })

  test('rejects truncated archive with non-zero exit, no output, and input untouched', async () => {
    const rustBin = await resolveRustBin()
    const workDir = await createWorkDir()
    const inputPath = path.join(workDir, 'truncated.bin')
    const outputPath = path.join(workDir, 'truncated-out.bin')
    const truncated = Buffer.from([0x05, 0x00, 0x00])
    await writeFile(inputPath, truncated)

    await expectCliRejection(rustBin, inputPath, outputPath)
    expect((await readFile(inputPath)).equals(truncated)).toBe(true)
  })
})
