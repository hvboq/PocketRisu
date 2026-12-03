/**
 * Independent synthetic Node -> Rust -> Node backup parity gate.
 *
 * Flow:
 *   synthetic seed (chats + settings + binary assets)
 *     -> Node A (isolated throwaway loopback server) import & export (.bin)
 *     -> external Rust CLI (`$POCKETRISU_RUST_BACKUP_BIN roundtrip INPUT OUTPUT`)
 *     -> assert input unchanged & lossless archive contract
 *     -> Node B (second isolated throwaway loopback server) import & re-export
 *     -> assert normalized chat/settings parity & exact asset SHA-256 hashes
 *
 * Activation:
 *   - Absent `POCKETRISU_RUST_BACKUP_BIN`: skipped in default `pnpm run test:compat`.
 *   - Present `POCKETRISU_RUST_BACKUP_BIN`: runs strictly against the configured
 *     absolute binary path; missing, non-absolute, non-file, or failing binaries
 *     fail RED with no fallback to any mock.
 */
import { describe, test, expect, afterAll } from 'vitest'
import { spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { constants as fsConstants } from 'node:fs'
import { access, mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { spawnServer, type ServerHandle } from './helpers/spawnServer.js'
import { createClient } from './helpers/client.js'
import { createSeedBackup } from './helpers/seed.js'
import { normalizeBackup, fingerprintAssets } from './helpers/normalize.js'
import { decodeBackup } from './helpers/decode.js'
import { encodeBackup } from './helpers/encode.js'

const RUST_BACKUP_BIN_ENV = 'POCKETRISU_RUST_BACKUP_BIN'
const RUST_CLI_TIMEOUT_MS = 20_000
const MAX_CAPTURE_BYTES = 256 * 1024
const FORBIDDEN_PORT = 6001

const LOOPBACK_PRELOAD = fileURLToPath(
  new URL('./helpers/rust-loopback-preload.cjs', import.meta.url),
)

const hasRustBinEnv = Object.prototype.hasOwnProperty.call(process.env, RUST_BACKUP_BIN_ENV)

const servers: ServerHandle[] = []
const tempDirs: string[] = []

afterAll(async () => {
  await Promise.allSettled([
    ...servers.map(s => s.cleanup()),
    ...tempDirs.map(dir => rm(dir, { recursive: true, force: true })),
  ])
})

function sha256Hex(buf: Buffer): string {
  return createHash('sha256').update(buf).digest('hex')
}

async function createWorkDir(): Promise<string> {
  const dir = await mkdtemp(path.join(tmpdir(), 'risu-rust-parity-'))
  tempDirs.push(dir)
  return dir
}

async function spawnConfinedServer(): Promise<ServerHandle> {
  const existingNodeOptions = process.env.NODE_OPTIONS?.trim()
  const preloadFlag = `--require ${JSON.stringify(LOOPBACK_PRELOAD)}`
  const nodeOptions = existingNodeOptions
    ? `${existingNodeOptions} ${preloadFlag}`
    : preloadFlag

  const srv = await spawnServer({
    env: {
      NODE_OPTIONS: nodeOptions,
      RISU_UPDATE_CHECK: 'false',
      RISU_TUNNEL_DISABLED: 'true',
    },
  })
  servers.push(srv)

  if (srv.port === FORBIDDEN_PORT) {
    throw new Error(`Spawned compat test server unexpectedly bound forbidden port ${FORBIDDEN_PORT}`)
  }

  return srv
}

/**
 * Resolve and validate the externally built Rust CLI binary path.
 * Never falls back to a mock or default binary.
 */
async function resolveRustBackupBin(): Promise<string> {
  const raw = process.env[RUST_BACKUP_BIN_ENV]
  if (raw === undefined) {
    throw new Error(`${RUST_BACKUP_BIN_ENV} is not set`)
  }
  const binPath = raw.trim()
  if (binPath.length === 0) {
    throw new Error(`${RUST_BACKUP_BIN_ENV} is set but empty`)
  }
  if (!path.isAbsolute(binPath)) {
    throw new Error(
      `${RUST_BACKUP_BIN_ENV} must be an absolute path to the externally built Rust binary (got: ${JSON.stringify(binPath)})`,
    )
  }

  let info
  try {
    info = await stat(binPath)
  } catch (err) {
    const code = (err as NodeJS.ErrnoException).code ?? 'UNKNOWN'
    throw new Error(`${RUST_BACKUP_BIN_ENV} binary not accessible (${code}): ${binPath}`)
  }
  if (!info.isFile()) {
    throw new Error(`${RUST_BACKUP_BIN_ENV} must point to a regular file, not a directory/special path: ${binPath}`)
  }

  if (process.platform !== 'win32') {
    try {
      await access(binPath, fsConstants.X_OK)
    } catch (err) {
      const code = (err as NodeJS.ErrnoException).code ?? 'UNKNOWN'
      throw new Error(`${RUST_BACKUP_BIN_ENV} is not executable (${code}): ${binPath}`)
    }
  }

  return binPath
}

interface CliRunResult {
  exitCode: number | null
  signal: NodeJS.Signals | null
  stdout: string
  stderr: string
  timedOut: boolean
  spawnError?: NodeJS.ErrnoException
}

function runRustBackupCli(binPath: string, args: string[]): Promise<CliRunResult> {
  return new Promise((resolve) => {
    const child = spawn(binPath, args, {
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
    })

    const stdoutChunks: Buffer[] = []
    const stderrChunks: Buffer[] = []
    let stdoutLen = 0
    let stderrLen = 0
    let timedOut = false
    let settled = false

    const appendCapped = (chunks: Buffer[], currentLen: number, chunk: Buffer): number => {
      if (currentLen >= MAX_CAPTURE_BYTES) return currentLen
      const remaining = MAX_CAPTURE_BYTES - currentLen
      chunks.push(chunk.length > remaining ? chunk.subarray(0, remaining) : chunk)
      return currentLen + Math.min(chunk.length, remaining)
    }

    child.stdout?.on('data', (chunk: Buffer) => {
      stdoutLen = appendCapped(stdoutChunks, stdoutLen, chunk)
    })
    child.stderr?.on('data', (chunk: Buffer) => {
      stderrLen = appendCapped(stderrChunks, stderrLen, chunk)
    })

    const timer = setTimeout(() => {
      timedOut = true
      child.kill('SIGTERM')
      setTimeout(() => {
        if (!settled) child.kill('SIGKILL')
      }, 2_000).unref()
    }, RUST_CLI_TIMEOUT_MS)

    const finish = (result: CliRunResult) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      resolve(result)
    }

    child.on('error', (err: NodeJS.ErrnoException) => {
      finish({
        exitCode: null,
        signal: null,
        stdout: Buffer.concat(stdoutChunks).toString('utf-8'),
        stderr: Buffer.concat(stderrChunks).toString('utf-8'),
        timedOut,
        spawnError: err,
      })
    })

    child.on('close', (exitCode, signal) => {
      finish({
        exitCode,
        signal,
        stdout: Buffer.concat(stdoutChunks).toString('utf-8'),
        stderr: Buffer.concat(stderrChunks).toString('utf-8'),
        timedOut,
      })
    })
  })
}

function formatCliFailure(label: string, result: CliRunResult): string {
  const details = [
    `exitCode=${String(result.exitCode)}`,
    `signal=${String(result.signal)}`,
    `timedOut=${String(result.timedOut)}`,
  ]
  if (result.spawnError) {
    details.push(`spawnError=${result.spawnError.code ?? 'ERR'}: ${result.spawnError.message}`)
  }
  if (result.stdout.trim()) details.push(`stdout=${result.stdout.trim()}`)
  if (result.stderr.trim()) details.push(`stderr=${result.stderr.trim()}`)
  return `${label} (${details.join(', ')})`
}

interface NormalizedChatTranscript {
  chaId: string
  name: string
  chats: Array<{
    name: string
    messages: Array<{ role: string; data: string }>
  }>
}

function extractChatTranscripts(rawDb: Record<string, unknown>): NormalizedChatTranscript[] {
  const chars = Array.isArray(rawDb.characters) ? rawDb.characters : []
  return chars
    .filter((c): c is Record<string, unknown> => Boolean(c) && typeof c === 'object')
    .map((c) => {
      const chats = Array.isArray(c.chats) ? c.chats : []
      return {
        chaId: String(c.chaId ?? ''),
        name: String(c.name ?? ''),
        chats: chats.map((chat: any) => {
          const msgs = Array.isArray(chat?.message) ? chat.message : []
          return {
            name: String(chat?.name ?? ''),
            messages: msgs.map((m: any) => ({
              role: String(m?.role ?? ''),
              data: String(m?.data ?? ''),
            })),
          }
        }),
      }
    })
    .sort((a, b) => a.chaId.localeCompare(b.chaId))
}

const CORE_SETTING_KEYS = [
  'apiType',
  'mainPrompt',
  'jailbreak',
  'globalNote',
  'temperature',
  'maxContext',
  'maxResponse',
  'frequencyPenalty',
  'PresensePenalty',
  'selectedCharacter',
  'personas',
] as const

function extractCoreSettings(rawDb: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {}
  for (const key of CORE_SETTING_KEYS) {
    out[key] = rawDb[key]
  }
  return out
}

function buildSyntheticParitySeed(): {
  seed: Buffer
  binaryAssetName: string
  binaryAssetSha256: string
} {
  const baseSeed = createSeedBackup({
    characterCount: 2,
    chatsPerCharacter: 2,
    messagesPerChat: 4,
    includeAssets: true,
  })

  // Synthetic non-UTF8 binary payload covering PNG magic, NUL bytes, and full 0x00..0xff range.
  const binaryPayload = Buffer.from([
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
    0x00, 0x01, 0x02, 0x7f, 0x80, 0xfe, 0xff,
    ...Array.from({ length: 256 }, (_, i) => i),
  ])
  const binaryAssetName = Buffer.from('synthetic-binary-asset.png').toString('hex')

  return {
    seed: Buffer.concat([
      baseSeed,
      encodeBackup([{ name: binaryAssetName, data: binaryPayload }]),
    ]),
    binaryAssetName,
    binaryAssetSha256: sha256Hex(binaryPayload),
  }
}

describe.skipIf(!hasRustBinEnv)('Node -> Rust -> Node backup parity gate', () => {
  test('roundtrips synthetic chats, settings, and binary assets losslessly between two isolated Node servers', async () => {
    const rustBinPath = await resolveRustBackupBin()

    // 1. Spawn Node A in complete isolation (loopback-confined, no update check or tunnel).
    const srvA = await spawnConfinedServer()
    const clientA = await createClient(srvA.port, srvA.password)

    const { seed, binaryAssetName, binaryAssetSha256 } = buildSyntheticParitySeed()
    const seedAssets = fingerprintAssets(seed)
    expect(seedAssets.length).toBe(3)

    const importA = await clientA.importBackup(seed)
    expect(importA.ok).toBe(true)
    expect(importA.error).toBeUndefined()

    const exportA = await clientA.exportBackup()
    expect(exportA.byteLength).toBeGreaterThan(0)

    const exportAEntries = decodeBackup(exportA)
    const exportANorm = normalizeBackup(exportA)
    const exportAAssets = fingerprintAssets(exportA)
    expect(exportAAssets).toEqual(seedAssets)
    expect(exportAAssets).toContainEqual({ name: binaryAssetName, hash: binaryAssetSha256 })
    expect(extractCoreSettings(exportANorm.raw)).toMatchObject({
      apiType: 'openai',
      temperature: 80,
      maxContext: 4000,
      maxResponse: 300,
      frequencyPenalty: 70,
      PresensePenalty: 70,
    })

    // 2. Write Node A's actual .bin export and invoke externally built Rust CLI:
    //    `<POCKETRISU_RUST_BACKUP_BIN> roundtrip INPUT OUTPUT`
    const workDir = await createWorkDir()
    const inputPath = path.join(workDir, 'node-a-export.bin')
    const outputPath = path.join(workDir, 'rust-roundtrip.bin')
    await writeFile(inputPath, exportA)

    const inputSha256Before = sha256Hex(exportA)
    const inputBytesBefore = exportA.byteLength

    const cliResult = await runRustBackupCli(rustBinPath, ['roundtrip', inputPath, outputPath])
    expect(
      cliResult.spawnError === undefined && !cliResult.timedOut && cliResult.exitCode === 0,
      formatCliFailure('Rust CLI `roundtrip INPUT OUTPUT` failed', cliResult),
    ).toBe(true)

    // 3. Assert INPUT file was left completely unchanged on disk.
    const inputAfter = await readFile(inputPath)
    expect(inputAfter.byteLength).toBe(inputBytesBefore)
    expect(sha256Hex(inputAfter)).toBe(inputSha256Before)
    expect(inputAfter.equals(exportA)).toBe(true)

    // 4. Assert OUTPUT file exists and satisfies the lossless archive contract.
    const outputStat = await stat(outputPath)
    expect(outputStat.isFile()).toBe(true)
    expect(outputStat.size).toBeGreaterThan(0)

    const rustOutput = await readFile(outputPath)
    expect(rustOutput.byteLength).toBeGreaterThan(0)

    const rustEntries = decodeBackup(rustOutput)
    // Canonical .bin framing with no trailing garbage bytes.
    expect(encodeBackup(rustEntries).equals(rustOutput)).toBe(true)

    // Entry name set must be lossless with no drops, additions, or duplicates.
    const exportAEntryNames = exportAEntries.map(e => e.name)
    const rustEntryNames = rustEntries.map(e => e.name)
    expect(new Set(rustEntryNames).size).toBe(rustEntryNames.length)
    expect([...rustEntryNames].sort()).toEqual([...exportAEntryNames].sort())
    expect(rustEntryNames).toContain('database.risudat')

    // Non-database entries (binary assets) must match SHA-256 byte-for-byte.
    const rustAssets = fingerprintAssets(rustOutput)
    expect(rustAssets).toEqual(exportAAssets)

    // Database payload in Rust output must decode losslessly.
    const rustNorm = normalizeBackup(rustOutput)
    expect(rustNorm.normalized.characterCount).toBe(exportANorm.normalized.characterCount)
    expect(rustNorm.normalized.characters).toEqual(exportANorm.normalized.characters)
    expect(rustNorm.normalized.personaCount).toBe(exportANorm.normalized.personaCount)
    for (const key of exportANorm.normalized.settingKeys) {
      expect(rustNorm.normalized.settingKeys).toContain(key)
    }
    expect(extractChatTranscripts(rustNorm.raw)).toEqual(extractChatTranscripts(exportANorm.raw))
    expect(extractCoreSettings(rustNorm.raw)).toEqual(extractCoreSettings(exportANorm.raw))

    // 5. Spawn a second isolated throwaway Node B, import Rust output, re-export, and verify parity.
    const srvB = await spawnConfinedServer()
    expect(srvB.port).not.toBe(srvA.port)
    expect(srvB.cwd).not.toBe(srvA.cwd)
    const clientB = await createClient(srvB.port, srvB.password)

    const importB = await clientB.importBackup(rustOutput)
    expect(importB.ok).toBe(true)
    expect(importB.error).toBeUndefined()
    expect(importB.coldStorageFailed ?? 0).toBe(0)

    const exportB = await clientB.exportBackup()
    expect(exportB.byteLength).toBeGreaterThan(0)

    const exportBNorm = normalizeBackup(exportB)
    const exportBAssets = fingerprintAssets(exportB)

    // Normalized DB, full chat transcripts, and core settings parity.
    expect(exportBNorm.normalized.characterCount).toBe(exportANorm.normalized.characterCount)
    expect(exportBNorm.normalized.characters).toEqual(exportANorm.normalized.characters)
    expect(exportBNorm.normalized.personaCount).toBe(exportANorm.normalized.personaCount)
    for (const key of exportANorm.normalized.settingKeys) {
      expect(exportBNorm.normalized.settingKeys).toContain(key)
    }
    expect(extractChatTranscripts(exportBNorm.raw)).toEqual(extractChatTranscripts(exportANorm.raw))
    expect(extractCoreSettings(exportBNorm.raw)).toEqual(extractCoreSettings(exportANorm.raw))

    // Exact asset SHA-256 hashes on Node B re-export.
    expect(exportBAssets).toEqual(exportAAssets)
    expect(exportBAssets).toContainEqual({ name: binaryAssetName, hash: binaryAssetSha256 })
  })

  test('fails cleanly when Rust CLI receives a missing input path (never falls back to a mock)', async () => {
    const rustBinPath = await resolveRustBackupBin()
    const workDir = await createWorkDir()
    const missingInput = path.join(workDir, 'does-not-exist.bin')
    const outputPath = path.join(workDir, 'should-not-succeed.bin')

    const result = await runRustBackupCli(rustBinPath, ['roundtrip', missingInput, outputPath])
    expect(result.spawnError, formatCliFailure('Failed to spawn Rust CLI', result)).toBeUndefined()
    expect(result.timedOut, formatCliFailure('Rust CLI timed out', result)).toBe(false)
    expect(result.exitCode).not.toBe(0)
    expect(result.exitCode).not.toBeNull()
  })

  test('fails cleanly when Rust CLI receives a truncated .bin archive', async () => {
    const rustBinPath = await resolveRustBackupBin()
    const workDir = await createWorkDir()
    const truncatedInput = path.join(workDir, 'truncated.bin')
    const outputPath = path.join(workDir, 'truncated-out.bin')
    const truncatedBytes = Buffer.from([0x05, 0x00, 0x00])
    await writeFile(truncatedInput, truncatedBytes)

    const result = await runRustBackupCli(rustBinPath, ['roundtrip', truncatedInput, outputPath])
    expect(result.spawnError, formatCliFailure('Failed to spawn Rust CLI', result)).toBeUndefined()
    expect(result.timedOut, formatCliFailure('Rust CLI timed out', result)).toBe(false)
    expect(result.exitCode).not.toBe(0)
    expect(result.exitCode).not.toBeNull()

    // Truncated input itself must also remain untouched.
    const afterBytes = await readFile(truncatedInput)
    expect(afterBytes.equals(truncatedBytes)).toBe(true)
  })
})
