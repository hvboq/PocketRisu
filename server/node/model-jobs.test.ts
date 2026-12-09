import { describe, it, expect, beforeAll, afterAll, vi } from 'vitest'
import { spawn, type ChildProcess } from 'node:child_process'
import crypto from 'node:crypto'
import http from 'node:http'
import net from 'node:net'
import express from 'express'
import fs from 'node:fs'
import zlib from 'node:zlib'
import path from 'node:path'
import os from 'node:os'
import pkg from './model-jobs.cjs'

const utils = require('./utils.cjs') as typeof import('./utils.cjs')
const { messageFingerprints, prefixFingerprint, chatMetadataFingerprint } = require('./chatFingerprint.cjs') as typeof import('./chatFingerprint.cjs')
const BetterSqlite3 = require('better-sqlite3') as any
const SERVER_PATH = path.resolve(__dirname, 'server.cjs')

const { createModelJobs, requestUpstreamStream } = pkg as {
    createModelJobs: (opts: { saveDir: string; logger?: unknown }) => any
    requestUpstreamStream: (targetUrl: string, arg: any) => Promise<{ status: number; body: http.IncomingMessage }>
}

const AUTH_TOKEN = 'test-token'
const SECRET_KEY = 'sk-secret-DO-NOT-PERSIST-1234567890'

// Stub with the same contract as server.cjs checkProxyAuth: sends its own
// error response and returns false when the risu-auth header is missing/wrong.
async function stubAuth(req: any, res: any) {
    if (req.headers['risu-auth'] === AUTH_TOKEN) return true
    res.status(400).send({ error: 'No auth header' })
    return false
}

function listen(server: http.Server): Promise<number> {
    return new Promise((resolve) => {
        server.listen(0, '127.0.0.1', () => {
            resolve((server.address() as any).port)
        })
    })
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

async function readAll(res: Response): Promise<Buffer> {
    const parts: Buffer[] = []
    for await (const chunk of res.body as any) {
        parts.push(Buffer.from(chunk))
    }
    return Buffer.concat(parts)
}

async function waitForStatus(base: string, jobId: string, statuses: string[], timeoutMs = 10_000) {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
        const res = await fetch(`${base}/api/model-jobs/${jobId}`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const meta = await res.json()
        if (statuses.includes(meta.status)) return meta
        await sleep(50)
    }
    throw new Error(`job ${jobId} did not reach ${statuses.join('/')} in time`)
}

describe('model-jobs', () => {
    let saveDir: string
    let store: any
    let appServer: http.Server
    let base: string

    // Mock upstream SSE server: emits `chunks` with `delayMs` between them.
    // Controlled per-test through the shared `upstream` config object.
    let upstreamServer: http.Server
    let upstreamUrl: string
    const upstream: {
        chunks: string[]
        delayMs: number
        hang: boolean
        contentType: string
        status: number
        lastReq: http.IncomingMessage | null
        lastBody: Buffer | null
        closed: boolean
    } = {
        chunks: [],
        delayMs: 20,
        hang: false,
        contentType: 'text/event-stream',
        status: 200,
        lastReq: null,
        lastBody: null,
        closed: false,
    }

    beforeAll(async () => {
        saveDir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-test-'))
        store = createModelJobs({ saveDir })

        const app = express()
        app.use(express.json({ limit: '10mb' }))
        store.registerRoutes(app, { auth: stubAuth })
        appServer = http.createServer(app)
        base = `http://127.0.0.1:${await listen(appServer)}`

        upstreamServer = http.createServer((req, res) => {
            upstream.lastReq = req
            upstream.closed = false
            const bodyParts: Buffer[] = []
            req.on('data', (c) => bodyParts.push(c))
            req.on('end', async () => {
                upstream.lastBody = Buffer.concat(bodyParts)
                res.writeHead(upstream.status, { 'content-type': upstream.contentType })
                res.on('close', () => {
                    upstream.closed = true
                })
                for (const chunk of upstream.chunks) {
                    res.write(chunk)
                    await sleep(upstream.delayMs)
                }
                if (!upstream.hang) res.end()
            })
        })
        upstreamUrl = `http://127.0.0.1:${await listen(upstreamServer)}`
    })

    afterAll(async () => {
        store.close()
        upstreamServer.close()
        appServer.close()
        fs.rmSync(saveDir, { recursive: true, force: true })
    })

    async function createJob(overrides: Record<string, unknown> = {}) {
        const res = await fetch(`${base}/api/model-jobs`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({
                targetUrl: upstreamUrl,
                method: 'POST',
                headers: {
                    authorization: `Bearer ${SECRET_KEY}`,
                    'x-api-key': SECRET_KEY,
                    'content-type': 'application/json',
                    'accept-encoding': 'gzip, deflate',
                },
                // Body is pre-serialized by the client (jobFetch) — the server
                // only accepts string bodies.
                body: JSON.stringify({ messages: [{ role: 'user', content: 'hi' }] }),
                chatId: `chat-${Math.random().toString(36).slice(2)}`,
                generationId: 'gen-1',
                adapterKind: 'openai',
                streaming: true,
                ...overrides,
            }),
        })
        return { status: res.status, json: await res.json() }
    }

    it('rejects unauthenticated requests', async () => {
        const res = await fetch(`${base}/api/model-jobs`, { method: 'POST' })
        expect(res.status).toBe(400)
    })

    it('live stream delivers exact upstream bytes and journal matches', async () => {
        upstream.chunks = ['data: {"a":1}\n\n', 'data: {"b":2}\n\n', 'data: [DONE]\n\n']
        upstream.delayMs = 60
        upstream.hang = false
        const expected = upstream.chunks.join('')

        const { status, json } = await createJob({
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        })
        expect(status).toBe(200)
        const jobId = json.jobId as string
        expect(jobId).toBeTruthy()

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(streamRes.status).toBe(200)
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)

        const meta = await waitForStatus(base, jobId, ['done'])
        expect(meta.upstreamStatus).toBe(200)
        expect(meta.contentType).toBe('text/event-stream')
        expect(meta.bytes).toBe(Buffer.byteLength(expected))
        expect(meta).toMatchObject({
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        })

        // Header capture: upstream status + content-type mirrored on the stream.
        expect(streamRes.headers.get('x-model-job-upstream-status')).toBe('200')
        expect(streamRes.headers.get('content-type')).toContain('text/event-stream')

        const journal = fs.readFileSync(path.join(saveDir, 'model-jobs', `${jobId}.journal`))
        expect(journal.toString('utf-8')).toBe(expected)

        // Recorder contract: upstream is asked for identity encoding and never
        // sees the risu-auth header; provider auth passes through untouched.
        expect(upstream.lastReq!.headers['accept-encoding']).toBe('identity')
        expect(upstream.lastReq!.headers['risu-auth']).toBeUndefined()
        expect(upstream.lastReq!.headers['authorization']).toBe(`Bearer ${SECRET_KEY}`)
    })

    it.each(['write', 'close'] as const)('fails a job on an asynchronous journal %s error', async (operation) => {
        upstream.chunks = ['data: {"choices":[{"delta":{"content":"answer"}}]}\n\n']
        upstream.delayMs = 0
        upstream.hang = operation === 'write'
        const diskFull = Object.assign(new Error(`Journal ${operation} ran out of space`), { code: 'ENOSPC' })
        const createWriteStream = fs.createWriteStream
        const stream = vi.spyOn(fs, 'createWriteStream').mockImplementationOnce((file, options) => (
            createWriteStream(file, {
                ...options as fs.WriteStreamOptions,
                fs: {
                    write: operation === 'write'
                        ? (_fd, _buffer, _offset, _length, _position, callback) => setImmediate(() => callback(diskFull))
                        : fs.write,
                    close: (fd: number, callback: fs.NoParamCallback) => {
                        fs.close(fd, (error) => callback(error ?? (operation === 'close' ? diskFull : null)))
                    },
                },
            })
        ))
        try {
            const { status, json } = await createJob({ timeoutMs: 12_000 })
            expect(status).toBe(200)
            // The failed write must end the stalled upstream without waiting for its timeout.
            const job = await waitForStatus(base, json.jobId, ['done', 'failed'], 2000)
            expect(job).toMatchObject({ status: 'failed', error: diskFull.message })
        } finally {
            stream.mockRestore()
        }
    })

    it('detached job completes and replays the full journal afterwards', async () => {
        upstream.chunks = ['data: one\n\n', 'data: two\n\n', 'data: three\n\n']
        upstream.delayMs = 30
        upstream.hang = false
        const expected = upstream.chunks.join('')

        const { json } = await createJob()
        const jobId = json.jobId as string
        // No reader attached — the server must consume upstream on its own.
        await waitForStatus(base, jobId, ['done'])

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)
    })

    it('replay-then-tail: attaching mid-generation receives all bytes exactly', async () => {
        upstream.chunks = Array.from({ length: 8 }, (_, i) => `data: chunk-${i}\n\n`)
        upstream.delayMs = 120
        upstream.hang = false
        const expected = upstream.chunks.join('')

        const { json } = await createJob()
        const jobId = json.jobId as string
        // Let a few chunks land in the journal before attaching.
        await sleep(350)

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)
        await waitForStatus(base, jobId, ['done'])
    })

    it('DELETE aborts a running job and marks it aborted', async () => {
        upstream.chunks = ['data: first\n\n']
        upstream.delayMs = 20
        upstream.hang = true // upstream never ends on its own

        const { json } = await createJob()
        const jobId = json.jobId as string
        await sleep(200)

        const delRes = await fetch(`${base}/api/model-jobs/${jobId}`, {
            method: 'DELETE',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(delRes.status).toBe(200)
        expect((await delRes.json()).aborted).toBe(true)

        const meta = await waitForStatus(base, jobId, ['aborted'])
        expect(meta.status).toBe('aborted')
        // Upstream connection was torn down by the abort.
        const deadline = Date.now() + 3000
        while (!upstream.closed && Date.now() < deadline) await sleep(50)
        expect(upstream.closed).toBe(true)
        upstream.hang = false
    })

    it('enforces one running job per chat (409) and allows a new one after', async () => {
        upstream.chunks = ['data: x\n\n']
        upstream.delayMs = 20
        upstream.hang = true

        const chatId = 'chat-guard'
        const first = await createJob({ chatId })
        expect(first.status).toBe(200)
        const second = await createJob({ chatId })
        expect(second.status).toBe(409)
        expect(second.json.jobId).toBe(first.json.jobId)

        // Different chat is unaffected.
        const other = await createJob({ chatId: 'chat-guard-other' })
        expect(other.status).toBe(200)

        // After the first terminates, the chat can start a new job.
        // (hang stays true until both aborts land, so neither job can slip
        // into 'done' and get DELETEd away before the status poll sees it.)
        for (const id of [first.json.jobId, other.json.jobId]) {
            await fetch(`${base}/api/model-jobs/${id}`, {
                method: 'DELETE',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            await waitForStatus(base, id, ['aborted'])
        }
        upstream.hang = false
        const third = await createJob({ chatId })
        expect(third.status).toBe(200)
        await waitForStatus(base, third.json.jobId, ['done'])
    })

    it('claim flow: unclaimed listing, claim, then excluded', async () => {
        upstream.chunks = ['data: claimable\n\n']
        upstream.delayMs = 10
        upstream.hang = false

        const { json } = await createJob()
        const jobId = json.jobId as string
        await waitForStatus(base, jobId, ['done'])

        const listRes = await fetch(`${base}/api/model-jobs?unclaimed=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const { jobs } = await listRes.json()
        expect(jobs.some((j: any) => j.id === jobId)).toBe(true)

        const claimRes = await fetch(`${base}/api/model-jobs/${jobId}/claim`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(claimRes.status).toBe(200)

        const meta = await waitForStatus(base, jobId, ['done'])
        expect(meta.claimed).toBe(true)
        const listRes2 = await fetch(`${base}/api/model-jobs?unclaimed=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const after = await listRes2.json()
        expect(after.jobs.some((j: any) => j.id === jobId)).toBe(false)
    })

    it('claiming a running job returns 409', async () => {
        upstream.chunks = ['data: y\n\n']
        upstream.hang = true
        const { json } = await createJob()
        const claimRes = await fetch(`${base}/api/model-jobs/${json.jobId}/claim`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(claimRes.status).toBe(409)
        upstream.hang = false
        await fetch(`${base}/api/model-jobs/${json.jobId}`, {
            method: 'DELETE',
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        await waitForStatus(base, json.jobId, ['aborted'])
    })

    it('server restart marks running jobs failed', async () => {
        upstream.chunks = ['data: stale\n\n']
        upstream.hang = true
        const { json } = await createJob()
        const jobId = json.jobId as string
        await sleep(100)

        // A second store on the same save dir simulates a process restart:
        // its boot-time sweep must fail the stale 'running' row.
        const store2 = createModelJobs({ saveDir })
        const meta = store2.getJob(jobId)
        expect(meta.status).toBe('failed')
        expect(meta.error).toBe('server restart')
        store2.close()

        // Clean up the still-live in-memory job from store 1.
        upstream.hang = false
        store.deleteJob(jobId)
    })

    it('relays a non-streaming JSON body and replays it', async () => {
        upstream.chunks = [JSON.stringify({ choices: [{ message: { content: 'hello world' } }] })]
        upstream.delayMs = 0
        upstream.hang = false
        upstream.contentType = 'application/json'
        const expected = upstream.chunks.join('')

        const { json } = await createJob({ streaming: false })
        const jobId = json.jobId as string
        await waitForStatus(base, jobId, ['done'])

        const streamRes = await fetch(`${base}/api/model-jobs/${jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(streamRes.headers.get('content-type')).toContain('application/json')
        const received = await readAll(streamRes)
        expect(received.toString('utf-8')).toBe(expected)

        // Request body reached upstream as serialized JSON.
        expect(JSON.parse(upstream.lastBody!.toString('utf-8'))).toEqual({
            messages: [{ role: 'user', content: 'hi' }],
        })
        upstream.contentType = 'text/event-stream'
    })

    it('never persists auth headers to SQLite or disk', async () => {
        // Checkpoint WAL so all rows are in the main db file, then scan every
        // file under the save dir for the secret used in every job above.
        const raw = require('better-sqlite3')
        const db = new raw(path.join(saveDir, 'model-jobs.db'))
        db.pragma('wal_checkpoint(TRUNCATE)')
        db.close()

        const files: string[] = []
        const walk = (dir: string) => {
            for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
                const p = path.join(dir, entry.name)
                if (entry.isDirectory()) walk(p)
                else files.push(p)
            }
        }
        walk(saveDir)
        expect(files.length).toBeGreaterThan(0)
        for (const file of files) {
            const content = fs.readFileSync(file)
            expect(content.includes(SECRET_KEY), `secret found in ${file}`).toBe(false)
            expect(content.includes('risu-auth'), `risu-auth found in ${file}`).toBe(false)
        }
    })

    it('rejects invalid target URLs and missing chatId', async () => {
        const bad = await createJob({ targetUrl: 'ftp://example.com/x' })
        expect(bad.status).toBe(400)
        const noChat = await createJob({ chatId: '' })
        expect(noChat.status).toBe(400)
    })

    it('rejects non-POST methods and non-string bodies', async () => {
        for (const method of ['GET', 'PUT', 'DELETE', 'PATCH']) {
            const res = await createJob({ method })
            expect(res.status, `method ${method}`).toBe(400)
        }
        const objBody = await createJob({ body: { messages: [] } })
        expect(objBody.status).toBe(400)
        // No body at all is fine (buffered upstream request without payload).
        upstream.chunks = ['data: nobody\n\n']
        upstream.hang = false
        const noBody = await createJob({ body: undefined })
        expect(noBody.status).toBe(200)
        await waitForStatus(base, noBody.json.jobId, ['done'])
    })

    it('GET /api/model-jobs requires an active or unclaimed filter', async () => {
        const res = await fetch(`${base}/api/model-jobs`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(res.status).toBe(400)
        const active = await fetch(`${base}/api/model-jobs?active=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(active.status).toBe(200)
        expect(Array.isArray((await active.json()).jobs)).toBe(true)
    })

    it('aux jobs skip the per-chat guard and never appear in the active list', async () => {
        upstream.chunks = ['data: long\n\n']
        upstream.delayMs = 20
        upstream.hang = true // keep both jobs running
        const chatId = 'chat-aux-guard'

        const main = await createJob({ chatId })
        expect(main.status).toBe(200)
        // Aux on the SAME chat is allowed (relay-only, not a generation) …
        const aux = await createJob({ chatId, kind: 'aux' })
        expect(aux.status).toBe(200)
        // … while a second main still trips the guard.
        const main2 = await createJob({ chatId })
        expect(main2.status).toBe(409)

        const activeRes = await fetch(`${base}/api/model-jobs?active=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const activeJobs = (await activeRes.json()).jobs as { id: string }[]
        expect(activeJobs.some((j) => j.id === main.json.jobId)).toBe(true)
        expect(activeJobs.some((j) => j.id === aux.json.jobId)).toBe(false)

        for (const jobId of [main.json.jobId, aux.json.jobId]) {
            await fetch(`${base}/api/model-jobs/${jobId}`, {
                method: 'DELETE',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            await waitForStatus(base, jobId, ['aborted'])
        }
        upstream.hang = false
    })

    it('pending sends register (upsert per chat), list, and clear over HTTP', async () => {
        const reg = await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-ps-1', generationId: 'gen-a' }),
        })
        expect(reg.status).toBe(200)
        // Same chat again → upsert replaces, not duplicates.
        await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-ps-1', generationId: 'gen-b' }),
        })
        const listRes = await fetch(`${base}/api/pending-sends`, { headers: { 'risu-auth': AUTH_TOKEN } })
        const listed = (await listRes.json()).pendingSends as { chatId: string, generationId: string }[]
        const mine = listed.filter((p) => p.chatId === 'chat-ps-1')
        expect(mine).toHaveLength(1)
        expect(mine[0].generationId).toBe('gen-b')

        const del = await fetch(`${base}/api/pending-sends/chat-ps-1`, {
            method: 'DELETE', headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect(del.status).toBe(200)
        const after = await fetch(`${base}/api/pending-sends`, { headers: { 'risu-auth': AUTH_TOKEN } })
        expect(((await after.json()).pendingSends as { chatId: string }[])
            .some((p) => p.chatId === 'chat-ps-1')).toBe(false)
        // Missing chatId rejected; unauthenticated rejected.
        const bad = await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({}),
        })
        expect(bad.status).toBe(400)
        const noAuth = await fetch(`${base}/api/pending-sends`)
        expect(noAuth.status).toBe(400)
    })

    it('claim is atomic: exactly one claimer wins', async () => {
        await fetch(`${base}/api/pending-sends`, {
            method: 'POST',
            headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
            body: JSON.stringify({ chatId: 'chat-claim-1', generationId: 'g' }),
        })
        const first = await fetch(`${base}/api/pending-sends/chat-claim-1/claim`, {
            method: 'POST', headers: { 'risu-auth': AUTH_TOKEN },
        })
        const second = await fetch(`${base}/api/pending-sends/chat-claim-1/claim`, {
            method: 'POST', headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect((await first.json()).claimed).toBe(true)
        expect((await second.json()).claimed).toBe(false)
    })

    it('expired pending sends are swept by the cleanup pass', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-ps-'))
        const localStore = createModelJobs({ saveDir: dir })
        localStore.registerPendingSend({ chatId: 'old-chat', generationId: 'g' })
        // Backdate past the 48h window.
        const raw = require('better-sqlite3')
        const db = new raw(path.join(dir, 'model-jobs.db'))
        db.prepare(`UPDATE pending_sends SET created_at = ?`).run(Date.now() - 3 * 24 * 60 * 60 * 1000)
        db.close()
        localStore.registerPendingSend({ chatId: 'fresh-chat', generationId: 'g' })
        localStore.cleanupTerminalJobs()
        const left = localStore.listPendingSends().map((p: { chatId: string }) => p.chatId)
        expect(left).toEqual(['fresh-chat'])
        localStore.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('a completed aux job stays streamable but is excluded from the unclaimed list', async () => {
        upstream.chunks = ['data: aux-result\n\n']
        upstream.delayMs = 5
        upstream.hang = false

        const aux = await createJob({ kind: 'aux' })
        expect(aux.status).toBe(200)
        const meta = await waitForStatus(base, aux.json.jobId, ['done'])
        expect(meta.kind).toBe('aux')

        // Relay contract: the journal still replays (a reconnecting client
        // resumes from it) …
        const streamRes = await fetch(`${base}/api/model-jobs/${aux.json.jobId}/stream`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        expect((await readAll(streamRes)).toString('utf-8')).toBe('data: aux-result\n\n')

        // … but recovery never sees it: an aux journal is not a chat message.
        const unclaimedRes = await fetch(`${base}/api/model-jobs?unclaimed=1`, {
            headers: { 'risu-auth': AUTH_TOKEN },
        })
        const unclaimedJobs = (await unclaimedRes.json()).jobs as { id: string }[]
        expect(unclaimedJobs.some((j) => j.id === aux.json.jobId)).toBe(false)
    })
})

// Rotation policy is exercised on a dedicated store so seeded rows cannot
// interfere with (or be evicted by) the HTTP tests above.
describe('model-jobs rotation', () => {
    const DAY = 24 * 60 * 60 * 1000

    function seedTerminal(
        saveDir: string,
        rows: { id: string; claimed: number; endedAt: number; kind?: string; status?: string }[],
    ) {
        const raw = require('better-sqlite3')
        const db = new raw(path.join(saveDir, 'model-jobs.db'))
        const stmt = db.prepare(`
            INSERT INTO model_jobs (id, chat_id, kind, streaming, status, created_at, ended_at, bytes, claimed)
            VALUES (?, ?, ?, 0, ?, ?, ?, 0, ?)
        `)
        for (const row of rows) {
            stmt.run(row.id, `chat-${row.id}`, row.kind ?? 'main', row.status ?? 'done', row.endedAt - 1000, row.endedAt, row.claimed)
        }
        db.close()
    }

    it('age expiry deletes only claimed terminal jobs', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const old = Date.now() - 8 * DAY
        seedTerminal(dir, [
            { id: 'old-claimed', claimed: 1, endedAt: old },
            { id: 'old-unclaimed', claimed: 0, endedAt: old },
            { id: 'fresh-claimed', claimed: 1, endedAt: Date.now() },
        ])
        store.cleanupTerminalJobs()
        expect(store.getJob('old-claimed')).toBeNull()
        // An unclaimed response is never age-expired — an offline client must
        // still be able to recover it after more than 7 days.
        expect(store.getJob('old-unclaimed')).not.toBeNull()
        expect(store.getJob('fresh-claimed')).not.toBeNull()
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('age expiry also deletes unclaimed AUX jobs — nothing ever recovers them', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const old = Date.now() - 8 * DAY
        seedTerminal(dir, [
            { id: 'old-unclaimed-aux', claimed: 0, endedAt: old, kind: 'aux' },
            { id: 'old-unclaimed-main', claimed: 0, endedAt: old },
        ])
        store.cleanupTerminalJobs()
        expect(store.getJob('old-unclaimed-aux')).toBeNull()
        expect(store.getJob('old-unclaimed-main')).not.toBeNull()
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('age expiry deletes unclaimed aborted MAIN jobs — the user stopped them', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const old = Date.now() - 8 * DAY
        seedTerminal(dir, [
            { id: 'old-aborted', claimed: 0, endedAt: old, status: 'aborted' },
            { id: 'old-failed', claimed: 0, endedAt: old, status: 'failed' },
            { id: 'fresh-aborted', claimed: 0, endedAt: Date.now(), status: 'aborted' },
        ])
        store.cleanupTerminalJobs()
        expect(store.getJob('old-aborted')).toBeNull()
        expect(store.getJob('old-failed')).not.toBeNull()
        expect(store.getJob('fresh-aborted')).not.toBeNull()
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('overflow eviction removes unclaimed aborted jobs before unclaimed done ones', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const now = Date.now()
        const rows: { id: string; claimed: number; endedAt: number; status?: string }[] = []
        // Aborted rows are the newest: without the fix the keep order (unclaimed
        // main first, then newest) evicts the oldest done rows instead.
        for (let i = 0; i < 40; i++) rows.push({ id: `done-${i}`, claimed: 0, endedAt: now - 100_000 - i * 1000 })
        for (let i = 0; i < 20; i++) rows.push({ id: `aborted-${i}`, claimed: 0, endedAt: now - i * 1000, status: 'aborted' })
        seedTerminal(dir, rows)
        store.cleanupTerminalJobs()
        // 60 terminal jobs, cap 50 → 10 evicted, all of them aborted.
        for (let i = 0; i < 40; i++) {
            expect(store.getJob(`done-${i}`), `done-${i}`).not.toBeNull()
        }
        for (let i = 0; i < 10; i++) {
            expect(store.getJob(`aborted-${i}`), `aborted-${i}`).not.toBeNull()
        }
        for (let i = 10; i < 20; i++) {
            expect(store.getJob(`aborted-${i}`), `aborted-${i}`).toBeNull()
        }
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })

    it('overflow eviction removes claimed jobs before unclaimed ones', () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-rot-'))
        const store = createModelJobs({ saveDir: dir })
        const now = Date.now()
        const rows: { id: string; claimed: number; endedAt: number }[] = []
        for (let i = 0; i < 30; i++) {
            rows.push({ id: `unclaimed-${i}`, claimed: 0, endedAt: now - i * 1000 })
            rows.push({ id: `claimed-${i}`, claimed: 1, endedAt: now - i * 1000 })
        }
        seedTerminal(dir, rows)
        store.cleanupTerminalJobs()
        // 60 terminal jobs, cap 50 → 10 evicted. Keep order is unclaimed-first
        // then newest, so ALL 30 unclaimed survive and the 10 oldest claimed go.
        for (let i = 0; i < 30; i++) {
            expect(store.getJob(`unclaimed-${i}`), `unclaimed-${i}`).not.toBeNull()
        }
        for (let i = 0; i < 20; i++) {
            expect(store.getJob(`claimed-${i}`), `claimed-${i}`).not.toBeNull()
        }
        for (let i = 20; i < 30; i++) {
            expect(store.getJob(`claimed-${i}`), `claimed-${i}`).toBeNull()
        }
        store.close()
        fs.rmSync(dir, { recursive: true, force: true })
    })
})

// PR #95: Node 24's global agent turns on TCP keepalive with a 1s idle and
// 1s probe interval; a middlebox that stops answering probes while the model
// is still thinking kills the socket with ETIMEDOUT (~38s) long before the
// request timeout. The upstream socket must have keepalive turned off before
// the response starts.
describe('model-jobs upstream socket', () => {
    it('disables TCP keepalive on the upstream socket while waiting for headers', async () => {
        const calls: { socket: net.Socket; enable: boolean | undefined }[] = []
        const original = net.Socket.prototype.setKeepAlive
        const spy = vi.spyOn(net.Socket.prototype, 'setKeepAlive').mockImplementation(function (this: net.Socket, enable?: boolean, delay?: number) {
            calls.push({ socket: this, enable })
            return original.call(this, enable, delay)
        })
        let disabledBeforeHeaders = false
        const upstream = http.createServer((req, res) => {
            const clientPort = req.socket.remotePort
            const clientCalls = calls.filter((c) => c.socket.localPort === clientPort)
            disabledBeforeHeaders = clientCalls.length > 0 && clientCalls[clientCalls.length - 1].enable === false
            res.end('ok')
        })
        const port = await listen(upstream)
        try {
            const result = await requestUpstreamStream(`http://127.0.0.1:${port}/`, {
                method: 'GET',
                headers: {},
                timeoutMs: 5_000,
            })
            result.body.resume()
            expect(result.status).toBe(200)
            expect(disabledBeforeHeaders).toBe(true)
        } finally {
            spy.mockRestore()
            await new Promise((r) => upstream.close(r))
        }
    })
})

describe('model-jobs claim durability, generation lookup & cancel', () => {
    it('keeps a job unclaimed when flushBeforeClaim rejects, then claims once flush succeeds', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-claim-'))
        let shouldFail = true
        const store = (pkg as any).createModelJobs({
            saveDir: dir,
            flushBeforeClaim: async () => {
                if (shouldFail) throw new Error('disk full')
            },
        })
        const app = express()
        app.use(express.json())
        store.registerRoutes(app, { auth: stubAuth })
        const server = http.createServer(app)
        const base = `http://127.0.0.1:${await listen(server)}`
        const upstream = http.createServer((_req, res) => {
            res.setHeader('content-type', 'text/plain')
            res.end('ok')
        })
        const upstreamUrl = `http://127.0.0.1:${await listen(upstream)}/`
        try {
            const createRes = await fetch(`${base}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, chatId: 'chat-1', generationId: 'gen-1', kind: 'main' }),
            })
            const { jobId } = await createRes.json()
            await waitForStatus(base, jobId, ['done'])

            const failedClaim = await fetch(`${base}/api/model-jobs/${jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            expect(failedClaim.status).toBe(500)
            expect(store.getJob(jobId).claimed).toBe(false)

            shouldFail = false
            const okClaim = await fetch(`${base}/api/model-jobs/${jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN },
            })
            expect(okClaim.status).toBe(200)
            expect(store.getJob(jobId).claimed).toBe(true)
        } finally {
            await new Promise((r) => server.close(r))
            await new Promise((r) => upstream.close(r))
            store.close()
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('looks up main and aux jobs by generationId and cancels running aux without deleting terminal journals', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-gen-'))
        const store = createModelJobs({ saveDir: dir })
        const app = express()
        app.use(express.json())
        store.registerRoutes(app, { auth: stubAuth })
        const server = http.createServer(app)
        const base = `http://127.0.0.1:${await listen(server)}`
        const hangingResponses: http.ServerResponse[] = []
        const upstream = http.createServer((req, res) => {
            if (req.url === '/hold') {
                hangingResponses.push(res)
                return
            }
            res.setHeader('content-type', 'text/plain')
            res.end('finished')
        })
        const upstreamPort = await listen(upstream)
        try {
            const mainRes = await fetch(`${base}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({
                    targetUrl: `http://127.0.0.1:${upstreamPort}/fast`,
                    chatId: 'chat-m',
                    ownerCharId: 'char-m',
                    generationId: 'gen-main',
                    kind: 'main',
                }),
            })
            const { jobId: mainId } = await mainRes.json()
            await waitForStatus(base, mainId, ['done'])

            const auxRes = await fetch(`${base}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({
                    targetUrl: `http://127.0.0.1:${upstreamPort}/hold`,
                    chatId: 'aux-1',
                    ownerCharId: 'char-a',
                    generationId: 'gen-aux',
                    kind: 'aux',
                }),
            })
            const { jobId: auxId } = await auxRes.json()

            const lookupAux = await fetch(`${base}/api/model-jobs?generationId=gen-aux&chatId=aux-1`, {
                headers: { 'risu-auth': AUTH_TOKEN },
            }).then((r) => r.json())
            expect(lookupAux.jobs).toHaveLength(1)
            expect(lookupAux.jobs[0]).toMatchObject({ id: auxId, kind: 'aux', status: 'running' })

            const lookupMain = await fetch(`${base}/api/model-jobs?generationId=gen-main&chatId=chat-m`, {
                headers: { 'risu-auth': AUTH_TOKEN },
            }).then((r) => r.json())
            expect(lookupMain.jobs).toHaveLength(1)
            expect(lookupMain.jobs[0]).toMatchObject({ id: mainId, kind: 'main', status: 'done' })

            const cancelAux = await fetch(`${base}/api/model-jobs/cancel`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'gen-aux', chatId: 'aux-1', ownerCharId: 'char-a' }),
            }).then((r) => r.json())
            expect(cancelAux).toMatchObject({ success: true, aborted: 1, abortedIds: [auxId] })
            expect(store.getJob(auxId).status).toBe('aborted')

            const cancelMain = await fetch(`${base}/api/model-jobs/cancel`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'gen-main', chatId: 'chat-m', ownerCharId: 'char-m' }),
            }).then((r) => r.json())
            expect(cancelMain).toMatchObject({ success: true, aborted: 0, abortedIds: [] })
            expect(store.getJob(mainId).status).toBe('done')
            expect(fs.existsSync(store.journalPath(mainId))).toBe(true)
        } finally {
            for (const r of hangingResponses) { try { r.destroy() } catch {} }
            await new Promise((r) => server.close(r))
            await new Promise((r) => upstream.close(r))
            store.close()
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('records an out-of-order generation cancel tombstone that blocks late aux admission', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-tombstone-'))
        const store = createModelJobs({ saveDir: dir })
        const app = express()
        app.use(express.json())
        store.registerRoutes(app, { auth: stubAuth })
        const server = http.createServer(app)
        const base = `http://127.0.0.1:${await listen(server)}`
        let upstreamHits = 0
        const upstream = http.createServer((_req, res) => {
            upstreamHits += 1
            res.end('should not run')
        })
        const upstreamPort = await listen(upstream)
        try {
            const earlyCancel = await fetch(`${base}/api/model-jobs/cancel`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'gen-early', chatId: 'aux-early', ownerCharId: 'char-e' }),
            }).then((r) => r.json())
            expect(earlyCancel).toMatchObject({ success: true, aborted: 0, abortedIds: [] })

            const lateCreate = await fetch(`${base}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                body: JSON.stringify({
                    targetUrl: `http://127.0.0.1:${upstreamPort}/late`,
                    chatId: 'aux-early',
                    ownerCharId: 'char-e',
                    generationId: 'gen-early',
                    kind: 'aux',
                }),
            })
            expect(lateCreate.status).toBe(409)
            expect(await lateCreate.json()).toMatchObject({ aborted: true })
            await sleep(50)
            expect(upstreamHits).toBe(0)
        } finally {
            await new Promise((r) => server.close(r))
            await new Promise((r) => upstream.close(r))
            store.close()
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })

    it('keeps cancelled generation tombstones when looked up at full capacity 512', async () => {
        const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-jobs-cap-'))
        const store = createModelJobs({ saveDir: dir })
        const app = express()
        app.use(express.json())
        store.registerRoutes(app, { auth: stubAuth })
        const server = http.createServer(app)
        const base = `http://127.0.0.1:${await listen(server)}`
        let upstreamHits = 0
        const upstream = http.createServer((_req, res) => {
            upstreamHits += 1
            res.end('should not run')
        })
        const upstreamUrl = `http://127.0.0.1:${await listen(upstream)}/`
        try {
            for (let i = 0; i < 512; i += 1) {
                const res = await fetch(`${base}/api/model-jobs/cancel`, {
                    method: 'POST',
                    headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                    body: JSON.stringify({ generationId: `gen-${i}`, chatId: 'chat-cap', ownerCharId: 'char-c' }),
                })
                expect(res.status).toBe(200)
            }

            // Repeated lookups at capacity 512 must never evict live entries.
            for (let attempt = 0; attempt < 2; attempt += 1) {
                const blocked = await fetch(`${base}/api/model-jobs`, {
                    method: 'POST',
                    headers: { 'risu-auth': AUTH_TOKEN, 'content-type': 'application/json' },
                    body: JSON.stringify({
                        targetUrl: upstreamUrl,
                        chatId: 'chat-cap',
                        ownerCharId: 'char-c',
                        generationId: 'gen-0',
                        kind: 'aux',
                    }),
                })
                expect(blocked.status).toBe(409)
                expect(await blocked.json()).toMatchObject({ aborted: true })
            }
            await sleep(50)
            expect(upstreamHits).toBe(0)
        } finally {
            await new Promise((r) => server.close(r))
            await new Promise((r) => upstream.close(r))
            store.close()
            fs.rmSync(dir, { recursive: true, force: true })
        }
    })
})

describe('server.cjs real claim durability integration', () => {
    it('refuses main claim for unlisted chats and warm persist guard invalidation until durable', async () => {
        const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'risu-jobs-srv-'))
        fs.mkdirSync(path.join(tempDir, 'save'), { recursive: true })
        fs.mkdirSync(path.join(tempDir, 'backups'), { recursive: true })
        fs.writeFileSync(path.join(tempDir, 'save', '__password'), 'srv-pass', 'utf8')

        const srvSock = net.createServer()
        const port = await listen(srvSock)
        await new Promise((r) => srvSock.close(r))

        const upstream = http.createServer((_req, res) => {
            res.setHeader('content-type', 'text/plain')
            res.end('ok')
        })
        const upstreamUrl = `http://127.0.0.1:${await listen(upstream)}/`

        const child: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
            cwd: tempDir,
            env: {
                ...process.env,
                PORT: String(port),
                NODE_ENV: 'test',
                RISU_TUNNEL_DISABLED: 'true',
                RISU_UPDATE_CHECK: 'false',
            },
            stdio: ['ignore', 'pipe', 'pipe'],
        })
        let stderrBuf = ''
        child.stderr?.on('data', (c: Buffer) => { stderrBuf += c.toString() })
        try {
            await new Promise<void>((resolve, reject) => {
                const t = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
                child.stdout?.on('data', (c: Buffer) => {
                    if (c.toString().includes('server is running')) { clearTimeout(t); resolve() }
                })
                child.once('exit', (code) => { clearTimeout(t); reject(new Error(`Exited ${code}: ${stderrBuf}`)) })
            })
            const secret = fs.readFileSync(path.join(tempDir, 'save', '__jwt_secret'), 'utf8').trim()
            const now = Math.floor(Date.now() / 1000)
            const h = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
            const p = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
            const sig = crypto.createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')
            const jwt = `${h}.${p}.${sig}`
            const baseUrl = `http://127.0.0.1:${port}`
            const dbKey = Buffer.from('database/database.bin', 'utf8').toString('hex')

            const sess = await fetch(`${baseUrl}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'x-session-id': 'claim-int' },
            })
            expect(sess.status).toBe(200)
            const cookie = (sess.headers.get('set-cookie') ?? '').match(/(risu-session=[^;]+)/)?.[1] ?? ''

            const chat = (id: string, data: string) => ({ id, name: id, message: [{ role: 'char', data }] })
            const initialDb = { characters: [{ chaId: 'A', name: 'A', chats: [chat('a1', 'first')] }] }
            const write1 = await fetch(`${baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(initialDb)),
            })
            expect(write1.status).toBe(200)

            const read1 = await fetch(`${baseUrl}/api/read`, { headers: { 'risu-auth': jwt, 'file-path': dbKey } })
            expect(read1.status).toBe(200)

            // 1) Unlisted chat body posted before root DB lists a2 -> main claim returns 409.
            const postUnlisted = await fetch(`${baseUrl}/api/chat-content/A/1`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'x-chat-id': 'a2', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a2', 'unlisted-msg')),
            })
            expect(postUnlisted.status).toBe(200)

            const jobUnlisted = await fetch(`${baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, chatId: 'a2', ownerCharId: 'A', generationId: 'g-unlisted', kind: 'main' }),
            }).then((r) => r.json())
            const deadline1 = Date.now() + 5000
            while (Date.now() < deadline1) {
                const st = await fetch(`${baseUrl}/api/model-jobs/${jobUnlisted.jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
                if (st.status === 'done') break
                await sleep(30)
            }
            const refuseUnlisted = await fetch(`${baseUrl}/api/model-jobs/${jobUnlisted.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': jwt },
            })
            expect(refuseUnlisted.status).toBe(409)

            // Root write lists a2 stub -> carries a2's body -> claim now succeeds.
            const listedDb = { characters: [{ chaId: 'A', name: 'A', chats: [{ id: 'a1', name: 'a1', _stub: true }, { id: 'a2', name: 'a2', _stub: true }] }] }
            const write2 = await fetch(`${baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(listedDb)),
            })
            expect(write2.status).toBe(200)
            const claimOk1 = await fetch(`${baseUrl}/api/model-jobs/${jobUnlisted.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': jwt },
            })
            expect(claimOk1.status).toBe(200)

            // 2) Warm persist guard failure (stub-flag-loss) drops timer & dbCache -> claim still refuses 500.
            const read2 = await fetch(`${baseUrl}/api/read`, { headers: { 'risu-auth': jwt, 'file-path': dbKey } })
            const dbObj = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await read2.arrayBuffer()))) as any
            const h2 = utils.calculateHash(dbObj).toString(16)
            const patchLoss = await fetch(`${baseUrl}/api/patch`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': dbKey, 'content-type': 'application/json' },
                body: JSON.stringify({
                    patch: [{ op: 'replace', path: '/characters/0/chats/0', value: { id: 'a1', name: 'a1' } }],
                    expectedHash: h2,
                }),
            })
            expect(patchLoss.status).toBe(200)
            const flushFail = await fetch(`${baseUrl}/api/db/flush`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie },
            })
            expect(flushFail.status).toBe(500)
            const flushWithoutTimer = await fetch(`${baseUrl}/api/db/flush`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie },
            })
            expect(flushWithoutTimer.status).toBe(500)
            expect(await flushWithoutTimer.json()).toEqual({ error: expect.stringContaining('lost _stub flag') })

            const jobWarm = await fetch(`${baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, chatId: 'a1', ownerCharId: 'A', generationId: 'g-warm', kind: 'main' }),
            }).then((r) => r.json())
            const deadline2 = Date.now() + 5000
            while (Date.now() < deadline2) {
                const st = await fetch(`${baseUrl}/api/model-jobs/${jobWarm.jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
                if (st.status === 'done') break
                await sleep(30)
            }
            const refuseWarm = await fetch(`${baseUrl}/api/model-jobs/${jobWarm.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': jwt },
            })
            expect(refuseWarm.status).toBe(500)
            const checkWarm = await fetch(`${baseUrl}/api/model-jobs/${jobWarm.jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
            expect(checkWarm.claimed).toBe(false)

            // Failing then succeeding on an unrelated generic key must not clear root persist failure.
            const otherKey = Buffer.from('other/file.bin', 'utf8').toString('hex')
            const writeOther = await fetch(`${baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': otherKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ ok: true })),
            })
            expect(writeOther.status).toBe(200)
            const readOther = await fetch(`${baseUrl}/api/read`, { headers: { 'risu-auth': jwt, 'file-path': otherKey } })
            expect(readOther.status).toBe(200)
            const otherObj = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readOther.arrayBuffer()))) as any
            const otherHash = utils.calculateHash(otherObj).toString(16)

            // Induce failure on the first generic-key debounce save.
            const trigDb1 = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            trigDb1.pragma('busy_timeout = 5000')
            trigDb1.exec("CREATE TRIGGER fail_other_ins BEFORE INSERT ON kv WHEN NEW.key = 'other/file.bin' BEGIN SELECT RAISE(ABORT, 'generic disk full'); END; CREATE TRIGGER fail_other_upd BEFORE UPDATE ON kv WHEN NEW.key = 'other/file.bin' BEGIN SELECT RAISE(ABORT, 'generic disk full'); END;")
            trigDb1.close()

            const patchOtherFail = await fetch(`${baseUrl}/api/patch`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': otherKey, 'content-type': 'application/json' },
                body: JSON.stringify({
                    patch: [{ op: 'replace', path: '/ok', value: 'fail-step' }],
                    expectedHash: otherHash,
                }),
            })
            expect(patchOtherFail.status).toBe(200)
            await sleep(5300)

            const trigDb2 = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            trigDb2.pragma('busy_timeout = 5000')
            trigDb2.exec('DROP TRIGGER fail_other_ins; DROP TRIGGER fail_other_upd;')
            trigDb2.close()

            const otherHash2 = utils.calculateHash(utils.normalizeJSON({ ...otherObj, ok: 'fail-step' })).toString(16)
            const patchOtherOk = await fetch(`${baseUrl}/api/patch`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': otherKey, 'content-type': 'application/json' },
                body: JSON.stringify({
                    patch: [{ op: 'replace', path: '/ok', value: false }],
                    expectedHash: otherHash2,
                }),
            })
            expect(patchOtherOk.status).toBe(200)
            await sleep(5300)
            const refuseAfterOther = await fetch(`${baseUrl}/api/model-jobs/${jobWarm.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': jwt },
            })
            expect(refuseAfterOther.status).toBe(500)

            // Valid write clears rootPersistFailure -> retry claim succeeds.
            const write3 = await fetch(`${baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'A', name: 'A', chats: [chat('a1', 'fixed'), chat('a2', 'unlisted-msg')] }] })),
            })
            expect(write3.status).toBe(200)
            const flushRepaired = await fetch(`${baseUrl}/api/db/flush`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'cookie': cookie },
            })
            expect(flushRepaired.status).toBe(200)
            expect(await flushRepaired.json()).toMatchObject({ success: true })
            const claimOk2 = await fetch(`${baseUrl}/api/model-jobs/${jobWarm.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': jwt },
            })
            expect(claimOk2.status).toBe(200)
        } finally {
            child.kill('SIGTERM')
            await new Promise<void>((resolve) => {
                const t = setTimeout(() => { try { child.kill('SIGKILL') } catch {} resolve() }, 3000)
                child.once('exit', () => { clearTimeout(t); resolve() })
            })
            await new Promise((r) => upstream.close(r))
            fs.rmSync(tempDir, { recursive: true, force: true })
        }
    }, 45_000)

    it('persists unlisted-chat obligations across restart and keeps pending activation claims blocked until root commits', async () => {
        const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'risu-jobs-restart-'))
        fs.mkdirSync(path.join(tempDir, 'save'), { recursive: true })
        fs.mkdirSync(path.join(tempDir, 'backups'), { recursive: true })
        fs.writeFileSync(path.join(tempDir, 'save', '__password'), 'srv-pass', 'utf8')

        const upstream = http.createServer((_req, res) => {
            res.setHeader('content-type', 'text/plain')
            res.end('ok')
        })
        const upstreamUrl = `http://127.0.0.1:${await listen(upstream)}/`

        async function startServer() {
            const sock = net.createServer()
            const port = await listen(sock)
            await new Promise((r) => sock.close(r))
            const proc: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
                cwd: tempDir,
                env: {
                    ...process.env,
                    PORT: String(port),
                    NODE_ENV: 'test',
                    RISU_TUNNEL_DISABLED: 'true',
                    RISU_UPDATE_CHECK: 'false',
                },
                stdio: ['ignore', 'pipe', 'pipe'],
            })
            let stderrBuf = ''
            proc.stderr?.on('data', (c: Buffer) => { stderrBuf += c.toString() })
            await new Promise<void>((resolve, reject) => {
                const t = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
                proc.stdout?.on('data', (c: Buffer) => {
                    if (c.toString().includes('server is running')) { clearTimeout(t); resolve() }
                })
                proc.once('exit', (code) => { clearTimeout(t); reject(new Error(`Exited ${code}: ${stderrBuf}`)) })
            })
            const secret = fs.readFileSync(path.join(tempDir, 'save', '__jwt_secret'), 'utf8').trim()
            const now = Math.floor(Date.now() / 1000)
            const h = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
            const p = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
            const sig = crypto.createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')
            const jwt = `${h}.${p}.${sig}`
            const baseUrl = `http://127.0.0.1:${port}`
            const sess = await fetch(`${baseUrl}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'x-session-id': 'restart-int' },
            })
            const cookie = (sess.headers.get('set-cookie') ?? '').match(/(risu-session=[^;]+)/)?.[1] ?? ''
            return { proc, baseUrl, jwt, cookie }
        }

        async function stopServer(proc: ChildProcess | null) {
            if (!proc) return
            proc.kill('SIGTERM')
            await new Promise<void>((resolve) => {
                const t = setTimeout(() => { try { proc.kill('SIGKILL') } catch {} resolve() }, 3000)
                proc.once('exit', () => { clearTimeout(t); resolve() })
            })
        }

        async function waitJobDone(baseUrl: string, jwt: string, jobId: string) {
            const deadline = Date.now() + 5000
            while (Date.now() < deadline) {
                const st = await fetch(`${baseUrl}/api/model-jobs/${jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
                if (st.status === 'done') return
                await sleep(30)
            }
            throw new Error(`Timed out waiting for job ${jobId}`)
        }

        let proc1: ChildProcess | null = null
        let proc2: ChildProcess | null = null
        try {
            const s1 = await startServer()
            proc1 = s1.proc
            const dbKey = Buffer.from('database/database.bin', 'utf8').toString('hex')
            const chat = (id: string, data: string) => ({ id, name: id, message: [{ role: 'char', data }] })
            const initialDb = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [chat('a1', 'first')] },
                    { chaId: 'B', name: 'B', chats: [chat('b1', 'b-first')] },
                ],
            }
            expect((await fetch(`${s1.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(initialDb)),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/read`, { headers: { 'risu-auth': s1.jwt, 'file-path': dbKey } })).status).toBe(200)

            // Archive B, drop B from root characters, then activate B (pendingActivations).
            const archRes = await fetch(`${s1.baseUrl}/api/characters/B/archive`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'content-type': 'application/json' },
                body: '{}',
            })
            expect(archRes.status).toBe(200)
            const { stub: bStub } = await archRes.json()
            const archivedDb = {
                characters: [{ chaId: 'A', name: 'A', chats: [chat('a1', 'first')] }],
                nodeOnlyArchivedCharacters: [bStub],
            }
            expect((await fetch(`${s1.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(archivedDb)),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/characters/B/activate`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'content-type': 'application/json' },
                body: JSON.stringify({ archivedAt: bStub.archivedAt }),
            })).status).toBe(200)

            // Post chat-content for pending-activation B and for unlisted A and C.
            expect((await fetch(`${s1.baseUrl}/api/chat-content/B/1`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'x-chat-id': 'b-act', 'content-type': 'application/json' },
                body: JSON.stringify(chat('b-act', 'ram-only-activation')),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/chat-content/A/1`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'x-chat-id': 'a-keep', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a-keep', 'unlisted-keep')),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/chat-content/C/0`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'x-chat-id': 'c-del', 'content-type': 'application/json' },
                body: JSON.stringify(chat('c-del', 'unlisted-del')),
            })).status).toBe(200)

            const jobB = await fetch(`${s1.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, chatId: 'b-act', ownerCharId: 'B', generationId: 'g-b', kind: 'main' }),
            }).then((r) => r.json())
            const jobA = await fetch(`${s1.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, chatId: 'a-keep', ownerCharId: 'A', generationId: 'g-a', kind: 'main' }),
            }).then((r) => r.json())
            const jobC = await fetch(`${s1.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, chatId: 'c-del', ownerCharId: 'C', generationId: 'g-c', kind: 'main' }),
            }).then((r) => r.json())
            await Promise.all([
                waitJobDone(s1.baseUrl, s1.jwt, jobB.jobId),
                waitJobDone(s1.baseUrl, s1.jwt, jobA.jobId),
                waitJobDone(s1.baseUrl, s1.jwt, jobC.jobId),
            ])

            // Unrelated root write rebuilds store (carryPendingActivations) — b-act must stay 409!
            expect((await fetch(`${s1.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(archivedDb)),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/model-jobs/${jobB.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt },
            })).status).toBe(409)
            expect((await fetch(`${s1.baseUrl}/api/model-jobs/${jobA.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt },
            })).status).toBe(409)

            await stopServer(proc1)
            proc1 = null

            // Restart against the same directory: obligations must survive restart.
            const s2 = await startServer()
            proc2 = s2.proc
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobA.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt },
            })).status).toBe(409)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobA.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'missing-chat' }),
            })).status).toBe(409)

            // Explicit chat-deleted clears c-del obligation.
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobC.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted' }),
            })).status).toBe(200)

            // Root commit including A (a-keep) and B (b-act) clears obligations -> 200.
            const committedDb = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [chat('a1', 'first'), chat('a-keep', 'unlisted-keep')] },
                    { chaId: 'B', name: 'B', chats: [chat('b1', 'b-first'), chat('b-act', 'ram-only-activation')] },
                ],
            }
            expect((await fetch(`${s2.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(committedDb)),
            })).status).toBe(200)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobA.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt },
            })).status).toBe(200)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobB.jobId}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt },
            })).status).toBe(200)
        } finally {
            await stopServer(proc1)
            await stopServer(proc2)
            await new Promise((r) => upstream.close(r))
            fs.rmSync(tempDir, { recursive: true, force: true })
        }
    }, 45_000)

    it('covers patch ordering, missing-chat evidence, rollback on obligation/remove errors, and corrupt row fail-closed across server.cjs', async () => {
        const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-node-phase8-'))
        let reqCount = 0
        const upstream = http.createServer((_req, res) => {
            reqCount += 1
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            res.end(`data: {"choices":[{"delta":{"content":"r-${reqCount}"}}]}\n\ndata: [DONE]\n\n`)
        })
        const uPort = await listen(upstream)
        const upstreamUrl = `http://127.0.0.1:${uPort}/v1/chat/completions`

        const port = await new Promise<number>((resolve, reject) => {
            const probe = net.createServer()
            probe.listen(0, '127.0.0.1', () => {
                const addr = probe.address()
                probe.close(() => resolve(typeof addr === 'object' && addr ? addr.port : 0))
            })
            probe.once('error', reject)
        })

        async function startServer(extraEnv: Record<string, string> = {}) {
            const proc: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
                cwd: tempDir,
                env: {
                    ...process.env,
                    PORT: String(port),
                    NODE_ENV: 'test',
                    RISU_TUNNEL_DISABLED: 'true',
                    RISU_UPDATE_CHECK: 'false',
                    ...extraEnv,
                },
                stdio: ['ignore', 'pipe', 'pipe'],
            })
            let stderrBuf = ''
            proc.stderr?.on('data', (c: Buffer) => { stderrBuf += c.toString() })
            await new Promise<void>((resolve, reject) => {
                const t = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
                proc.stdout?.on('data', (c: Buffer) => {
                    if (c.toString().includes('server is running')) { clearTimeout(t); resolve() }
                })
                proc.once('exit', (code) => { clearTimeout(t); reject(new Error(`Exited ${code}: ${stderrBuf}`)) })
            })
            const secret = fs.readFileSync(path.join(tempDir, 'save', '__jwt_secret'), 'utf8').trim()
            const now = Math.floor(Date.now() / 1000)
            const h = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
            const p = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
            const sig = crypto.createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')
            const jwt = `${h}.${p}.${sig}`
            const baseUrl = `http://127.0.0.1:${port}`
            const sess = await fetch(`${baseUrl}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'x-session-id': 'phase8-int' },
            })
            const cookie = (sess.headers.get('set-cookie') ?? '').match(/(risu-session=[^;]+)/)?.[1] ?? ''
            return { proc, baseUrl, jwt, cookie }
        }

        async function stopServer(proc: ChildProcess | null) {
            if (!proc) return
            proc.kill('SIGTERM')
            await new Promise<void>((resolve) => {
                const t = setTimeout(() => { try { proc.kill('SIGKILL') } catch {} resolve() }, 3000)
                proc.once('exit', () => { clearTimeout(t); resolve() })
            })
        }

        async function waitJobDone(baseUrl: string, jwt: string, jobId: string) {
            const deadline = Date.now() + 5000
            while (Date.now() < deadline) {
                const st = await fetch(`${baseUrl}/api/model-jobs/${jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
                if (st.status === 'done') return
                await sleep(30)
            }
            throw new Error(`Timed out waiting for job ${jobId}`)
        }

        let proc1: ChildProcess | null = null
        let proc2: ChildProcess | null = null
        let proc3: ChildProcess | null = null
        let proc4: ChildProcess | null = null
        try {
            const s1 = await startServer()
            proc1 = s1.proc
            const dbKey = Buffer.from('database/database.bin', 'utf8').toString('hex')
            const chat = (id: string, data: string) => ({ id, name: id, message: [{ role: 'char', data }] })
            const initialDb = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [chat('a1', 'a-first')] },
                    { chaId: 'B', name: 'B', chats: [chat('b1', 'b-first')] },
                    { chaId: 'C', name: 'C', chats: [chat('c1', 'c-first')] },
                ],
            }
            expect((await fetch(`${s1.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(initialDb)),
            })).status).toBe(200)
            const readRes = await fetch(`${s1.baseUrl}/api/read`, { headers: { 'risu-auth': s1.jwt, 'file-path': dbKey } })
            const dbObj = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readRes.arrayBuffer()))) as any
            const hash1 = utils.calculateHash(dbObj).toString(16)

            // Blocker 1: PATCH before POST + POST before PATCH across A & B.
            const patchA = await fetch(`${s1.baseUrl}/api/patch`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/json' },
                body: JSON.stringify({
                    patch: [{ op: 'add', path: '/characters/0/chats/-', value: { id: 'a-new', name: 'a-new', _stub: true } }],
                    expectedHash: hash1,
                }),
            })
            expect(patchA.status).toBe(200)
            const { serverHash: _unused, ..._ } = await patchA.json()
            dbObj.characters[0].chats.push({ id: 'a-new', name: 'a-new', _stub: true })
            const hash2 = utils.calculateHash(utils.normalizeJSON(dbObj)).toString(16)
            expect((await fetch(`${s1.baseUrl}/api/chat-content/A/1`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'x-chat-id': 'a-new', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a-new', 'body-a-new')),
            })).status).toBe(200)

            expect((await fetch(`${s1.baseUrl}/api/chat-content/B/1`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'x-chat-id': 'b-new', 'content-type': 'application/json' },
                body: JSON.stringify(chat('b-new', 'body-b-new')),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/patch`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/json' },
                body: JSON.stringify({
                    patch: [{ op: 'add', path: '/characters/1/chats/-', value: { id: 'b-new', name: 'b-new', _stub: true } }],
                    expectedHash: hash2,
                }),
            })).status).toBe(200)

            const startDoneJob = async (baseUrl: string, jwt: string, chatId: string, ownerCharId: string, generationId: string) => {
                const { jobId } = await fetch(`${baseUrl}/api/model-jobs`, {
                    method: 'POST',
                    headers: { 'risu-auth': jwt, 'content-type': 'application/json' },
                    body: JSON.stringify({ targetUrl: upstreamUrl, chatId, ownerCharId, generationId, kind: 'main' }),
                }).then((r) => r.json())
                await waitJobDone(baseUrl, jwt, jobId)
                return jobId as string
            }

            const jobA = await startDoneJob(s1.baseUrl, s1.jwt, 'a-new', 'A', 'g-a-new')
            const jobB = await startDoneJob(s1.baseUrl, s1.jwt, 'b-new', 'B', 'g-b-new')

            // Crash before debounce timer flushes, restart, and verify both stay 409.
            await stopServer(proc1)
            proc1 = null
            const s2 = await startServer()
            proc2 = s2.proc
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobA}/claim`, { method: 'POST', headers: { 'risu-auth': s2.jwt } })).status).toBe(409)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobB}/claim`, { method: 'POST', headers: { 'risu-auth': s2.jwt } })).status).toBe(409)

            // Commit a-new + b-new via root write -> bare claims succeed; also archive C.
            const archC = await fetch(`${s2.baseUrl}/api/characters/C/archive`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            const afterArchDb = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [chat('a1', 'a-first'), chat('a-new', 'body-a-new')] },
                    { chaId: 'B', name: 'B', chats: [chat('b1', 'b-first'), chat('b-new', 'body-b-new')] },
                ],
                nodeOnlyArchivedCharacters: [archC.stub],
            }
            expect((await fetch(`${s2.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(afterArchDb)),
            })).status).toBe(200)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobA}/claim`, { method: 'POST', headers: { 'risu-auth': s2.jwt } })).status).toBe(200)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobB}/claim`, { method: 'POST', headers: { 'risu-auth': s2.jwt } })).status).toBe(200)

            // Blocker 2: missing-chat rejects committed (a1), archived (c1), unknown, and allows only after deletion evidence.
            const jobA1 = await startDoneJob(s2.baseUrl, s2.jwt, 'a1', 'A', 'g-a1')
            const jobC1 = await startDoneJob(s2.baseUrl, s2.jwt, 'c1', 'C', 'g-c1')
            const jobUnk = await startDoneJob(s2.baseUrl, s2.jwt, 'unk', 'A', 'g-unk')
            const jobB1 = await startDoneJob(s2.baseUrl, s2.jwt, 'b1', 'B', 'g-b1')
            for (const jid of [jobA1, jobC1, jobUnk, jobB1]) {
                expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jid}/claim`, {
                    method: 'POST',
                    headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                    body: JSON.stringify({ reason: 'missing-chat' }),
                })).status).toBe(409)
            }
            // Delete B via root commit -> missing-chat for b1 succeeds; c1 & a1 still stay 409.
            const afterDeleteB = {
                characters: [{ chaId: 'A', name: 'A', chats: [chat('a1', 'a-first')] }],
                nodeOnlyArchivedCharacters: [archC.stub],
            }
            expect((await fetch(`${s2.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(afterDeleteB)),
            })).status).toBe(200)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobB1}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'missing-chat' }),
            })).status).toBe(200)
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobC1}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'missing-chat' }),
            })).status).toBe(409)

            // Blocker 3: failed deleted-chat write keeps unlisted marker; failed /api/remove preserves db + marker.
            expect((await fetch(`${s2.baseUrl}/api/chat-content/A/1`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'x-chat-id': 'a-fail', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a-fail', 'unlisted-body')),
            })).status).toBe(200)
            const jobFail = await startDoneJob(s2.baseUrl, s2.jwt, 'a-fail', 'A', 'g-afail')
            const sql1 = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sql1.pragma('busy_timeout = 5000')
            sql1.exec("CREATE TRIGGER fail_del_ins BEFORE INSERT ON kv WHEN NEW.key = 'config/deleted-chat-ids' BEGIN SELECT RAISE(ABORT, 'deleted fail'); END; CREATE TRIGGER fail_del_upd BEFORE UPDATE ON kv WHEN NEW.key = 'config/deleted-chat-ids' BEGIN SELECT RAISE(ABORT, 'deleted fail'); END; CREATE TRIGGER fail_rm_unlisted BEFORE DELETE ON kv WHEN OLD.key = 'config/unlisted-chat-posts' BEGIN SELECT RAISE(ABORT, 'remove blocked'); END;")
            sql1.close()

            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobFail}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted' }),
            })).status).toBe(500)
            expect((await fetch(`${s2.baseUrl}/api/remove`, {
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'file-path': dbKey },
            })).status).toBe(500)

            const sql2 = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sql2.pragma('busy_timeout = 5000')
            sql2.exec('DROP TRIGGER fail_del_ins; DROP TRIGGER fail_del_upd; DROP TRIGGER fail_rm_unlisted;')
            sql2.close()
            // Unlisted marker survived both failed calls -> bare claim still 409!
            expect((await fetch(`${s2.baseUrl}/api/model-jobs/${jobFail}/claim`, { method: 'POST', headers: { 'risu-auth': s2.jwt } })).status).toBe(409)

            // Blocker 4: corrupt config/unlisted-chat-posts fails closed across restart without wiping corrupt bytes.
            await stopServer(proc2)
            proc2 = null
            const sql3 = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sql3.pragma('busy_timeout = 5000')
            sql3.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run('config/unlisted-chat-posts', Buffer.from('{corrupt', 'utf8'), Date.now())
            sql3.close()

            const s3 = await startServer()
            proc3 = s3.proc
            expect((await fetch(`${s3.baseUrl}/api/model-jobs/${jobA1}/claim`, { method: 'POST', headers: { 'risu-auth': s3.jwt } })).status).toBe(500)
            expect((await fetch(`${s3.baseUrl}/api/chat-content/A/0`, {
                method: 'POST',
                headers: { 'risu-auth': s3.jwt, 'cookie': s3.cookie, 'x-chat-id': 'a1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a1', 'corrupt-write')),
            })).status).toBe(500)

            const sqlVerify = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            const row = sqlVerify.prepare('SELECT value FROM kv WHERE key = ?').get('config/unlisted-chat-posts')
            expect(Buffer.from(row.value).toString('utf8')).toBe('{corrupt')
            // Restore valid JSON and verify queued claim retries ReadError directly and succeeds.
            sqlVerify.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run('config/unlisted-chat-posts', Buffer.from('[]', 'utf8'), Date.now())
            expect((await fetch(`${s3.baseUrl}/api/model-jobs/${jobA1}/claim`, { method: 'POST', headers: { 'risu-auth': s3.jwt } })).status).toBe(200)

            // Also verify root /api/write fails closed on corrupt deleted-chat-ids across restart without wiping bytes, then recovers.
            await stopServer(proc3)
            proc3 = null
            sqlVerify.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run('config/deleted-chat-ids', Buffer.from('{corrupt-del', 'utf8'), Date.now())
            const s4 = await startServer()
            proc4 = s4.proc
            expect((await fetch(`${s4.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s4.jwt, 'cookie': s4.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(afterDeleteB)),
            })).status).toBe(500)
            const delRow = sqlVerify.prepare('SELECT value FROM kv WHERE key = ?').get('config/deleted-chat-ids')
            expect(Buffer.from(delRow.value).toString('utf8')).toBe('{corrupt-del')
            sqlVerify.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run('config/deleted-chat-ids', Buffer.from('[]', 'utf8'), Date.now())
            sqlVerify.close()
            expect((await fetch(`${s4.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s4.jwt, 'cookie': s4.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(afterDeleteB)),
            })).status).toBe(200)
        } finally {
            await stopServer(proc1)
            await stopServer(proc2)
            await stopServer(proc3)
            await stopServer(proc4)
            await new Promise((r) => upstream.close(r))
            fs.rmSync(tempDir, { recursive: true, force: true })
        }
    }, 60_000)

    it('rejects archive-forged committed ids, ownerless deletion wildcards, and reserved save-folder migrate keys in server.cjs', async () => {
        const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-node-phase9-'))
        let reqCount = 0
        const upstream = http.createServer((_req, res) => {
            reqCount += 1
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            res.end(`data: {"choices":[{"delta":{"content":"p9-${reqCount}"}}]}\n\ndata: [DONE]\n\n`)
        })
        const uPort = await listen(upstream)
        const upstreamUrl = `http://127.0.0.1:${uPort}/v1/chat/completions`

        const port = await new Promise<number>((resolve, reject) => {
            const probe = net.createServer()
            probe.listen(0, '127.0.0.1', () => {
                const addr = probe.address()
                probe.close(() => resolve(typeof addr === 'object' && addr ? addr.port : 0))
            })
            probe.once('error', reject)
        })

        async function startServer(extraEnv: Record<string, string> = {}) {
            const proc: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
                cwd: tempDir,
                env: {
                    ...process.env,
                    PORT: String(port),
                    NODE_ENV: 'test',
                    RISU_TUNNEL_DISABLED: 'true',
                    RISU_UPDATE_CHECK: 'false',
                    ...extraEnv,
                },
                stdio: ['ignore', 'pipe', 'pipe'],
            })
            let stderrBuf = ''
            proc.stderr?.on('data', (c: Buffer) => { stderrBuf += c.toString() })
            await new Promise<void>((resolve, reject) => {
                const t = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
                proc.stdout?.on('data', (c: Buffer) => {
                    if (c.toString().includes('server is running')) { clearTimeout(t); resolve() }
                })
                proc.once('exit', (code) => { clearTimeout(t); reject(new Error(`Exited ${code}: ${stderrBuf}`)) })
            })
            const secret = fs.readFileSync(path.join(tempDir, 'save', '__jwt_secret'), 'utf8').trim()
            const now = Math.floor(Date.now() / 1000)
            const h = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
            const p = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
            const sig = crypto.createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')
            const jwt = `${h}.${p}.${sig}`
            const baseUrl = `http://127.0.0.1:${port}`
            const sess = await fetch(`${baseUrl}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'x-session-id': 'phase9-int' },
            })
            const cookie = (sess.headers.get('set-cookie') ?? '').match(/(risu-session=[^;]+)/)?.[1] ?? ''
            return { proc, baseUrl, jwt, cookie }
        }

        async function stopServer(proc: ChildProcess | null) {
            if (!proc) return
            proc.kill('SIGTERM')
            await new Promise<void>((resolve) => {
                const t = setTimeout(() => { try { proc.kill('SIGKILL') } catch {} resolve() }, 3000)
                proc.once('exit', () => { clearTimeout(t); resolve() })
            })
        }

        async function waitJobDone(baseUrl: string, jwt: string, jobId: string) {
            const deadline = Date.now() + 5000
            while (Date.now() < deadline) {
                const st = await fetch(`${baseUrl}/api/model-jobs/${jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
                if (st.status === 'done') return
                await sleep(30)
            }
            throw new Error(`Timed out waiting for job ${jobId}`)
        }

        let proc1: ChildProcess | null = null
        let proc2: ChildProcess | null = null
        let proc3: ChildProcess | null = null
        try {
            const s1 = await startServer()
            proc1 = s1.proc
            const dbKey = Buffer.from('database/database.bin', 'utf8').toString('hex')
            const chat = (id: string, data: string) => ({ id, name: id, message: [{ role: 'char', data }] })

            // Finding 1: Write A with a1, archive A row, then put bodiless _stub root on disk before cold load.
            const dbWithA = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [chat('a1', 'v1-archive')] },
                    { chaId: 'B', name: 'B', chats: [chat('dup', 'b-dup')] },
                ],
            }
            expect((await fetch(`${s1.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(dbWithA)),
            })).status).toBe(200)
            expect((await fetch(`${s1.baseUrl}/api/characters/A/archive`, {
                method: 'POST',
                headers: { 'risu-auth': s1.jwt, 'cookie': s1.cookie, 'content-type': 'application/json' },
                body: '{}',
            })).status).toBe(200)
            await stopServer(proc1)
            proc1 = null

            // Replace root database.bin in SQLite with bodiless stub for a1 while archive/A row remains.
            const sqlPre = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            const stubbedDb = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [{ id: 'a1', name: 'a1', _stub: true }] },
                    { chaId: 'B', name: 'B', chats: [chat('dup', 'b-dup')] },
                ],
            }
            sqlPre.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'database/database.bin',
                Buffer.from(utils.encodeRisuSaveLegacy(stubbedDb)),
                Date.now(),
            )
            sqlPre.close()

            // Boot cold-load server -> POST newer reply v2-unlisted -> restart BEFORE flush -> still v2 & 409 -> root commit -> 200.
            const s2 = await startServer()
            proc2 = s2.proc
            const jobA1 = (await fetch(`${s2.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'a1', ownerCharId: 'A', generationId: 'g-a1', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s2.baseUrl, s2.jwt, jobA1)
            expect((await fetch(`${s2.baseUrl}/api/chat-content/A/0`, {
                method: 'POST',
                headers: { 'risu-auth': s2.jwt, 'cookie': s2.cookie, 'x-chat-id': 'a1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a1', 'v2-unlisted')),
            })).status).toBe(200)

            await stopServer(proc2)
            proc2 = null
            const s3 = await startServer()
            proc3 = s3.proc
            expect((await fetch(`${s3.baseUrl}/api/model-jobs/${jobA1}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3.jwt },
            })).status).toBe(409)

            // Case 1a: intervening stubbed /api/write with unrelated setting hydrates durable v2-unlisted (not v1-archive), freeing claim 200.
            const stubbedWithSetting = {
                temperature: 99,
                characters: [
                    { chaId: 'A', name: 'A', chats: [{ id: 'a1', name: 'a1', _stub: true }] },
                    { chaId: 'B', name: 'B', chats: [chat('dup', 'b-dup')] },
                ],
            }
            expect((await fetch(`${s3.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s3.jwt, 'cookie': s3.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(stubbedWithSetting)),
            })).status).toBe(200)
            const gotA1Res = await fetch(`${s3.baseUrl}/api/chat-content/A/0`, {
                headers: { 'risu-auth': s3.jwt, 'x-chat-id': 'a1' },
            })
            expect(gotA1Res.status).toBe(200)
            const gotA1After = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await gotA1Res.arrayBuffer()))) as any
            expect(gotA1After.message?.[0]?.data).toBe('v2-unlisted')
            expect((await fetch(`${s3.baseUrl}/api/model-jobs/${jobA1}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3.jwt },
            })).status).toBe(200)

            // Case 1b: content-hash defense-in-depth keeps obligation blocked 409 if an intervening stubbed write hydrates older v1-archive instead of v3-unlisted.
            const jobA1b = (await fetch(`${s3.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'a1', ownerCharId: 'A', generationId: 'g-a1b', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3.baseUrl, s3.jwt, jobA1b)
            await stopServer(proc3)
            proc3 = null
            const sql1b = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sql1b.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'database/database.bin',
                Buffer.from(utils.encodeRisuSaveLegacy(stubbedDb)),
                Date.now(),
            )
            sql1b.close()
            const s3b = await startServer()
            proc3 = s3b.proc
            expect((await fetch(`${s3b.baseUrl}/api/chat-content/A/0`, {
                method: 'POST',
                headers: { 'risu-auth': s3b.jwt, 'cookie': s3b.cookie, 'x-chat-id': 'a1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('a1', 'v3-unlisted')),
            })).status).toBe(200)
            await stopServer(proc3)
            proc3 = null
            const sqlDelBody = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlDelBody.prepare('DELETE FROM kv WHERE key = ?').run('config/unlisted-chat-body/A\0a1')
            sqlDelBody.close()
            const s3c = await startServer()
            proc3 = s3c.proc
            expect((await fetch(`${s3c.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s3c.jwt, 'cookie': s3c.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(stubbedWithSetting)),
            })).status).toBe(200)
            expect((await fetch(`${s3c.baseUrl}/api/model-jobs/${jobA1b}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3c.jwt },
            })).status).toBe(409)

            const committedA = {
                characters: [
                    { chaId: 'A', name: 'A', chats: [chat('a1', 'v3-unlisted'), chat('dup', 'a-dup')] },
                    { chaId: 'B', name: 'B', chats: [chat('dup', 'b-dup')] },
                ],
            }
            expect((await fetch(`${s3c.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s3c.jwt, 'cookie': s3c.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(committedA)),
            })).status).toBe(200)
            expect((await fetch(`${s3c.baseUrl}/api/model-jobs/${jobA1b}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3c.jwt },
            })).status).toBe(200)
            const s3Active = s3c

            // Finding 3: Ownerless chat-deleted does not create wildcards, fails closed on ambiguity, and A's deletion evidence does not cross to B.
            const jobOwnerless = (await fetch(`${s3Active.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'ghost', kind: 'main', generationId: 'g-ghost', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3Active.baseUrl, s3Active.jwt, jobOwnerless)
            expect((await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobOwnerless}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted' }),
            })).status).toBe(200)

            const jobBGhost = (await fetch(`${s3Active.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'ghost', ownerCharId: 'B', kind: 'main', generationId: 'g-bg', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3Active.baseUrl, s3Active.jwt, jobBGhost)
            expect((await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobBGhost}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'missing-chat' }),
            })).status).toBe(409)

            // Owner-qualified A chat-deleted on 'ghost2' does not cross to B missing-chat on 'ghost2'.
            const jobGhost2A = (await fetch(`${s3Active.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'ghost2', ownerCharId: 'A', kind: 'main', generationId: 'g-g2a', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3Active.baseUrl, s3Active.jwt, jobGhost2A)
            expect((await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobGhost2A}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted' }),
            })).status).toBe(200)
            const jobGhost2B = (await fetch(`${s3Active.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'ghost2', ownerCharId: 'B', kind: 'main', generationId: 'g-g2b', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3Active.baseUrl, s3Active.jwt, jobGhost2B)
            expect((await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobGhost2B}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'missing-chat' }),
            })).status).toBe(409)

            // Ambiguous dup across A & B: ownerless chat-deleted returns 409.
            const jobDupOwnerless = (await fetch(`${s3Active.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'dup', kind: 'main', generationId: 'g-dupo', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3Active.baseUrl, s3Active.jwt, jobDupOwnerless)
            expect((await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobDupOwnerless}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted' }),
            })).status).toBe(409)

            // Phase 10 Finding 2: when ONLY B/dup-solo exists on server, ownerCharId:'A' rejects with 409 CLAIM_OWNER_MISMATCH and B/dup-solo is NOT deleted.
            const onlyBDb = {
                characters: [{ chaId: 'B', name: 'B', chats: [chat('dup', 'b-dup'), chat('dup-solo', 'b-solo')] }],
            }
            expect((await fetch(`${s3Active.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'cookie': s3Active.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(onlyBDb)),
            })).status).toBe(200)
            const jobSoloB = (await fetch(`${s3Active.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'dup-solo', kind: 'main', generationId: 'g-solob', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(s3Active.baseUrl, s3Active.jwt, jobSoloB)
            const mismatchRes = await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobSoloB}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted', ownerCharId: 'A' }),
            })
            expect(mismatchRes.status).toBe(409)
            expect((await mismatchRes.json()).code).toBe('CLAIM_OWNER_MISMATCH')
            expect((await fetch(`${s3Active.baseUrl}/api/model-jobs/${jobSoloB}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ reason: 'chat-deleted', ownerCharId: 'B' }),
            })).status).toBe(200)

            // Phase 10 Finding 8: pending_sends persists ownerCharId + userMessageId and enforces owner match on claim.
            expect((await fetch(`${s3Active.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'dup', generationId: 'g-ps-a', ownerCharId: 'A', userMessageId: 'u-a' }),
            })).status).toBe(200)
            const psList = await fetch(`${s3Active.baseUrl}/api/pending-sends`, { headers: { 'risu-auth': s3Active.jwt } }).then((r) => r.json())
            expect(psList.pendingSends).toContainEqual(expect.objectContaining({
                chatId: 'dup',
                generationId: 'g-ps-a',
                ownerCharId: 'A',
                userMessageId: 'u-a',
            }))
            expect(await fetch(`${s3Active.baseUrl}/api/pending-sends/dup/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'g-ps-a', ownerCharId: 'B' }),
            }).then((r) => r.json())).toEqual({ claimed: false })
            expect(await fetch(`${s3Active.baseUrl}/api/pending-sends/dup/claim`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'g-ps-a', ownerCharId: 'A' }),
            }).then((r) => r.json())).toEqual({ claimed: true })

            // Finding 6: save-folder execute wipes existing body rows and skips reserved config/unlisted-chat-posts, config/deleted-chat-ids, and config/unlisted-chat-body/*.
            const sqlBeforeMigrate = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlBeforeMigrate.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/A\0old',
                Buffer.from('{"id":"old"}'),
                Date.now(),
            )
            sqlBeforeMigrate.close()

            const importDir = path.join(tempDir, 'migrate-src')
            fs.mkdirSync(importDir, { recursive: true })
            fs.writeFileSync(path.join(importDir, dbKey), Buffer.from(utils.encodeRisuSaveLegacy({ characters: [] })))
            fs.writeFileSync(
                path.join(importDir, Buffer.from('config/unlisted-chat-posts', 'utf8').toString('hex')),
                Buffer.from(JSON.stringify([{ chaId: 'X', chatId: 'x1' }])),
            )
            fs.writeFileSync(
                path.join(importDir, Buffer.from('config/deleted-chat-ids', 'utf8').toString('hex')),
                Buffer.from(JSON.stringify([{ chaId: 'X', chatId: 'x1' }])),
            )
            fs.writeFileSync(
                path.join(importDir, Buffer.from('config/unlisted-chat-body/X\0x1', 'utf8').toString('hex')),
                Buffer.from(JSON.stringify(chat('x1', 'forged'))),
            )
            const migRes = await fetch(`${s3Active.baseUrl}/api/migrate/save-folder/execute`, {
                method: 'POST',
                headers: { 'risu-auth': s3Active.jwt, 'cookie': s3Active.cookie, 'content-type': 'application/json' },
                body: JSON.stringify({ path: importDir }),
            })
            expect(migRes.status).toBe(200)
            const migJson = await migRes.json()
            expect(migJson.imported).toBe(1)

            const sqlAfter = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            expect(sqlAfter.prepare('SELECT value FROM kv WHERE key = ?').get('config/unlisted-chat-posts')).toBeUndefined()
            expect(sqlAfter.prepare('SELECT value FROM kv WHERE key = ?').get('config/deleted-chat-ids')).toBeUndefined()
            expect(sqlAfter.prepare('SELECT value FROM kv WHERE key LIKE ?').all('config/unlisted-chat-body/%')).toEqual([])
            sqlAfter.close()
        } finally {
            await stopServer(proc1)
            await stopServer(proc2)
            await stopServer(proc3)
            await new Promise((r) => upstream.close(r))
            fs.rmSync(tempDir, { recursive: true, force: true })
        }
    }, 60_000)

    it('enforces pending_sends composite PK, legacy upgrade isolation, reactivation snapshot overlay, hashless rejection, and metadata-stub root matching in server.cjs', async () => {
        const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-node-phase11-'))
        fs.mkdirSync(path.join(tempDir, 'save'), { recursive: true })
        const legacyCreatedAt = Date.now() - 10_000
        const legacyJobsDb = new BetterSqlite3(path.join(tempDir, 'save', 'model-jobs.db'))
        legacyJobsDb.exec(`
            CREATE TABLE pending_sends (
                chat_id TEXT PRIMARY KEY,
                generation_id TEXT,
                created_at INTEGER NOT NULL
            );
            INSERT INTO pending_sends (chat_id, generation_id, created_at) VALUES ('legacy', 'g-leg', ${legacyCreatedAt});
        `)
        legacyJobsDb.close()

        let reqCount = 0
        const upstream = http.createServer((_req, res) => {
            reqCount += 1
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            res.end(`data: {"choices":[{"delta":{"content":"p11-${reqCount}"}}]}\n\ndata: [DONE]\n\n`)
        })
        const uPort = await listen(upstream)
        const upstreamUrl = `http://127.0.0.1:${uPort}/v1/chat/completions`

        const port = await new Promise<number>((resolve, reject) => {
            const probe = net.createServer()
            probe.listen(0, '127.0.0.1', () => {
                const addr = probe.address()
                probe.close(() => resolve(typeof addr === 'object' && addr ? addr.port : 0))
            })
            probe.once('error', reject)
        })

        async function startServer(extraEnv: Record<string, string> = {}) {
            const proc: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
                cwd: tempDir,
                env: {
                    ...process.env,
                    PORT: String(port),
                    NODE_ENV: 'test',
                    RISU_TUNNEL_DISABLED: 'true',
                    RISU_UPDATE_CHECK: 'false',
                    ...extraEnv,
                },
                stdio: ['ignore', 'pipe', 'pipe'],
            })
            let stderrBuf = ''
            proc.stderr?.on('data', (c: Buffer) => { stderrBuf += c.toString() })
            await new Promise<void>((resolve, reject) => {
                const t = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
                proc.stdout?.on('data', (c: Buffer) => {
                    if (c.toString().includes('server is running')) { clearTimeout(t); resolve() }
                })
                proc.once('exit', (code) => { clearTimeout(t); reject(new Error(`Exited ${code}: ${stderrBuf}`)) })
            })
            const secret = fs.readFileSync(path.join(tempDir, 'save', '__jwt_secret'), 'utf8').trim()
            const now = Math.floor(Date.now() / 1000)
            const h = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
            const p = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
            const sig = crypto.createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')
            const jwt = `${h}.${p}.${sig}`
            const baseUrl = `http://127.0.0.1:${port}`
            const sess = await fetch(`${baseUrl}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'x-session-id': 'phase11-int' },
            })
            const cookie = (sess.headers.get('set-cookie') ?? '').match(/(risu-session=[^;]+)/)?.[1] ?? ''
            return { proc, baseUrl, jwt, cookie }
        }

        async function stopServer(proc: ChildProcess | null) {
            if (!proc) return
            proc.kill('SIGTERM')
            await new Promise<void>((resolve) => {
                const t = setTimeout(() => { try { proc.kill('SIGKILL') } catch {} resolve() }, 3000)
                proc.once('exit', () => { clearTimeout(t); resolve() })
            })
        }

        async function waitJobDone(baseUrl: string, jwt: string, jobId: string) {
            const deadline = Date.now() + 5000
            while (Date.now() < deadline) {
                const st = await fetch(`${baseUrl}/api/model-jobs/${jobId}`, { headers: { 'risu-auth': jwt } }).then((r) => r.json())
                if (st.status === 'done') return
                await sleep(30)
            }
            throw new Error(`Timed out waiting for job ${jobId}`)
        }

        let proc: ChildProcess | null = null
        try {
            let srv = await startServer()
            proc = srv.proc
            const dbKey = Buffer.from('database/database.bin', 'utf8').toString('hex')
            const chat = (id: string, data: string, name = id) => ({ id, name, message: [{ role: 'char', data }] })

            // Findings 2 & 3 (+ Table item 3): Legacy single-PK upgrade with EQUAL generationId + dual-owner concurrent rows + GET generationId/userMessageId filters + stale-message DELETE verification.
            const migratedList = await fetch(`${srv.baseUrl}/api/pending-sends`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(migratedList.pendingSends).toEqual([
                { chatId: 'legacy', generationId: 'g-leg', ownerCharId: null, userMessageId: null, createdAt: legacyCreatedAt },
            ])

            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'legacy', generationId: 'g-leg', ownerCharId: 'B', userMessageId: 'uB' }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends?chatId=legacy`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).pendingSends).toHaveLength(2)
            expect(await fetch(`${srv.baseUrl}/api/pending-sends/legacy/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'g-leg', ownerCharId: 'B', userMessageId: 'uB-wrong' }),
            }).then((r) => r.json())).toEqual({ claimed: false })
            // Stale-message DELETE removes 0 rows even with matching generationId and ownerCharId.
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/legacy?generationId=g-leg&ownerCharId=B&userMessageId=uB-wrong`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends?chatId=legacy`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).pendingSends).toHaveLength(2)
            // Empty-owner DELETE removes ONLY the legacy NULL-owner row, leaving B intact.
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/legacy?generationId=g-leg&ownerCharId=`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            const remainLegacy = await fetch(`${srv.baseUrl}/api/pending-sends?chatId=legacy`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(remainLegacy.pendingSends).toHaveLength(1)
            expect(remainLegacy.pendingSends[0]).toMatchObject({ chatId: 'legacy', generationId: 'g-leg', ownerCharId: 'B', userMessageId: 'uB' })

            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'dup', generationId: 'gA', ownerCharId: 'A', userMessageId: 'uA' }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'dup', generationId: 'gB', ownerCharId: 'B', userMessageId: 'uB' }),
            })).status).toBe(200)

            const filteredA = await fetch(`${srv.baseUrl}/api/pending-sends?ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(filteredA.pendingSends).toHaveLength(1)
            expect(filteredA.pendingSends[0]).toMatchObject({ chatId: 'dup', generationId: 'gA', ownerCharId: 'A', userMessageId: 'uA' })
            const filteredByGen = await fetch(`${srv.baseUrl}/api/pending-sends?generationId=gA`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(filteredByGen.pendingSends).toHaveLength(1)
            expect(filteredByGen.pendingSends[0]).toMatchObject({ chatId: 'dup', ownerCharId: 'A' })
            const filteredByMsg = await fetch(`${srv.baseUrl}/api/pending-sends?ownerCharId=B&userMessageId=uB`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(filteredByMsg.pendingSends.some((r: any) => r.chatId === 'dup' && r.generationId === 'gB')).toBe(true)
            const wrongMsgFilter = await fetch(`${srv.baseUrl}/api/pending-sends?ownerCharId=B&userMessageId=wrong-msg`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(wrongMsgFilter.pendingSends).toEqual([])

            // Phase 13 Finding 6: Delayed legacy DELETE with explicit empty filters & createdAt leaves newer replacement row intact, and invalid createdAt returns 400.
            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'leg-repl', ownerCharId: 'A' }),
            })).status).toBe(200)
            const legListed = await fetch(`${srv.baseUrl}/api/pending-sends?chatId=leg-repl&ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(legListed.pendingSends).toHaveLength(1)
            const legTs = legListed.pendingSends[0].createdAt
            await new Promise((r) => setTimeout(r, 20))
            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'leg-repl', generationId: 'g2', ownerCharId: 'A', userMessageId: 'u2' }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-repl?generationId=&ownerCharId=A&userMessageId=&createdAt=${legTs}`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            const afterLegDel = await fetch(`${srv.baseUrl}/api/pending-sends?chatId=leg-repl&ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(afterLegDel.pendingSends).toHaveLength(1)
            expect(afterLegDel.pendingSends[0]).toMatchObject({ chatId: 'leg-repl', generationId: 'g2', ownerCharId: 'A', userMessageId: 'u2' })
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-repl?createdAt=bad`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(400)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-repl/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ createdAt: -1 }),
            })).status).toBe(400)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-repl?generationId=g2&ownerCharId=A&userMessageId=u2`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)

            // Phase 14 Finding 6 + Table timestamp isolation: identical row replaced at newer createdAt survives older DELETE/claim, and legacy null-gen row replaced with same userMessageId survives claim with generationId="".
            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'leg-iso', generationId: 'g-same', ownerCharId: 'A', userMessageId: 'u-same' }),
            })).status).toBe(200)
            const isoTs1 = (await fetch(`${srv.baseUrl}/api/pending-sends?chatId=leg-iso&ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).pendingSends[0].createdAt
            await new Promise((r) => setTimeout(r, 20))
            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'leg-iso', generationId: 'g-same', ownerCharId: 'A', userMessageId: 'u-same' }),
            })).status).toBe(200)
            expect(await fetch(`${srv.baseUrl}/api/pending-sends/leg-iso/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'g-same', ownerCharId: 'A', userMessageId: 'u-same', createdAt: isoTs1 }),
            }).then((r) => r.json())).toEqual({ claimed: false })
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-iso?generationId=g-same&ownerCharId=A&userMessageId=u-same&createdAt=${isoTs1}`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends?chatId=leg-iso&ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).pendingSends).toHaveLength(1)
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-iso?generationId=g-same&ownerCharId=A&userMessageId=u-same`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)

            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'leg-ui', ownerCharId: 'A', userMessageId: 'u-same' }),
            })).status).toBe(200)
            const uiTs1 = (await fetch(`${srv.baseUrl}/api/pending-sends?chatId=leg-ui&ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).pendingSends[0].createdAt
            await new Promise((r) => setTimeout(r, 20))
            expect((await fetch(`${srv.baseUrl}/api/pending-sends`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ chatId: 'leg-ui', generationId: 'g2', ownerCharId: 'A', userMessageId: 'u-same' }),
            })).status).toBe(200)
            expect(await fetch(`${srv.baseUrl}/api/pending-sends/leg-ui/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: '', ownerCharId: 'A', userMessageId: 'u-same', createdAt: uiTs1 }),
            }).then((r) => r.json())).toEqual({ claimed: false })
            expect((await fetch(`${srv.baseUrl}/api/pending-sends?chatId=leg-ui&ownerCharId=A`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).pendingSends[0]).toMatchObject({ generationId: 'g2', userMessageId: 'u-same' })
            expect((await fetch(`${srv.baseUrl}/api/pending-sends/leg-ui?generationId=g2&ownerCharId=A`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)

            expect((await fetch(`${srv.baseUrl}/api/pending-sends/dup?generationId=gA&ownerCharId=A`, {
                method: 'DELETE',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            const remainDup = await fetch(`${srv.baseUrl}/api/pending-sends?chatId=dup`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())
            expect(remainDup.pendingSends).toHaveLength(1)
            expect(remainDup.pendingSends[0]).toMatchObject({ ownerCharId: 'B', generationId: 'gB', userMessageId: 'uB' })

            expect(await fetch(`${srv.baseUrl}/api/pending-sends/dup/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'gB', ownerCharId: 'B', userMessageId: 'uB-old' }),
            }).then((r) => r.json())).toEqual({ claimed: false })
            expect(await fetch(`${srv.baseUrl}/api/pending-sends/dup/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'gB', ownerCharId: 'B', userMessageId: 'uB' }),
            }).then((r) => r.json())).toEqual({ claimed: true })
            expect(await fetch(`${srv.baseUrl}/api/pending-sends/legacy/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ generationId: 'g-leg', ownerCharId: 'B', userMessageId: 'uB' }),
            }).then((r) => r.json())).toEqual({ claimed: true })

            // Finding 5: Archive C (v1) -> activate -> POST c1 (v2-unlisted) + brand-new c2 -> restart BEFORE active root -> reactivate serves v2 + c2.
            const dbC = { characters: [{ chaId: 'C', name: 'C', chats: [chat('c1', 'v1-archive')] }] }
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(dbC)),
            })).status).toBe(200)
            const archCRes = await fetch(`${srv.baseUrl}/api/characters/C/archive`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            })
            expect(archCRes.status).toBe(200)
            const archC = await archCRes.json()
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [], nodeOnlyArchivedCharacters: [archC.stub] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/characters/C/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/C/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'c1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('c1', 'v2-unlisted')),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/C/1`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'c2', 'content-type': 'application/json' },
                body: JSON.stringify(chat('c2', 'v2-brand-new')),
            })).status).toBe(200)

            await stopServer(proc)
            proc = null
            srv = await startServer()
            proc = srv.proc

            const actRes = await fetch(`${srv.baseUrl}/api/characters/C/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            })
            expect(actRes.status).toBe(200)
            const actJson = await actRes.json()
            expect(actJson.character?.chats?.map((c: any) => c.id)).toEqual(['c1', 'c2'])
            const readC1Res = await fetch(`${srv.baseUrl}/api/chat-content/C/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'c1' } })
            const readC1 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readC1Res.arrayBuffer()))) as any
            expect(readC1.message?.[0]?.data).toBe('v2-unlisted')
            const readC2Res = await fetch(`${srv.baseUrl}/api/chat-content/C/1`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'c2' } })
            const readC2 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readC2Res.arrayBuffer()))) as any
            expect(readC2.message?.[0]?.data).toBe('v2-brand-new')

            // Finding 6: Hashless legacy obligation in config/unlisted-chat-posts stays 409 across archive-hydrated root write until fresh chat POST + root commit.
            const dbD = { characters: [{ chaId: 'D', name: 'D', chats: [chat('d1', 'v1-archive')] }] }
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(dbD)),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/characters/D/archive`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            })).status).toBe(200)
            const jobD = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'd1', ownerCharId: 'D', generationId: 'g-d1', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobD)
            await stopServer(proc)
            proc = null

            const sqlD = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlD.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'database/database.bin',
                Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'D', name: 'D', chats: [{ id: 'd1', name: 'd1', _stub: true }] }] })),
                Date.now(),
            )
            sqlD.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-posts',
                Buffer.from(JSON.stringify([{ chaId: 'D', chatId: 'd1', at: 1234 }])),
                Date.now(),
            )
            sqlD.close()
            srv = await startServer()
            proc = srv.proc

            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ temperature: 55, characters: [{ chaId: 'D', name: 'D', chats: [{ id: 'd1', name: 'd1', _stub: true }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobD}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(409)

            expect((await fetch(`${srv.baseUrl}/api/chat-content/D/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'd1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('d1', 'v2-fresh')),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'D', name: 'D', chats: [chat('d1', 'v2-fresh')] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobD}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)

            // Finding 7: Renamed stub & nameless stub discharge body hash and nameless preserves original name.
            const jobE = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'e1', ownerCharId: 'E', generationId: 'g-e1', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobE)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'e1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('e1', 'body-e1', 'OrigName')),
            })).status).toBe(200)
            const jobF = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'f1', ownerCharId: 'F', generationId: 'g-f1', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobF)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/F/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'f1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('f1', 'body-f1', 'KeepMyName')),
            })).status).toBe(200)

            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [
                        { chaId: 'D', name: 'D', chats: [{ id: 'd1', name: 'd1', _stub: true }] },
                        { chaId: 'E', name: 'E', chats: [{ id: 'e1', name: 'Renamed', folderId: 'f2', lastDate: 9999, _stub: true }] },
                        { chaId: 'F', name: 'F', chats: [{ id: 'f1', _stub: true }] },
                    ],
                })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobE}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobF}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)

            const readERes = await fetch(`${srv.baseUrl}/api/chat-content/E/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'e1' } })
            const readE = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readERes.arrayBuffer()))) as any
            expect(readE.name).toBe('Renamed')
            expect(readE.folderId).toBe('f2')
            expect(readE.lastDate).toBe(9999)

            // Independent modules-only stub edit discharges body hash and preserves modules.
            const jobM = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'm1-chat', ownerCharId: 'M', generationId: 'g-m1', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobM)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/M/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'm1-chat', 'content-type': 'application/json' },
                body: JSON.stringify(chat('m1-chat', 'body-m1', 'ModChat')),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [
                        { chaId: 'D', name: 'D', chats: [{ id: 'd1', name: 'd1', _stub: true }] },
                        { chaId: 'E', name: 'E', chats: [{ id: 'e1', name: 'Renamed', folderId: 'f2', lastDate: 9999, _stub: true }] },
                        { chaId: 'F', name: 'F', chats: [{ id: 'f1', _stub: true }] },
                        { chaId: 'M', name: 'M', chats: [{ id: 'm1-chat', modules: ['mod-a'], _stub: true }] },
                    ],
                })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobM}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            const readMRes = await fetch(`${srv.baseUrl}/api/chat-content/M/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'm1-chat' } })
            const readM = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readMRes.arrayBuffer()))) as any
            expect(readM.modules).toEqual(['mod-a'])

            const readFRes = await fetch(`${srv.baseUrl}/api/chat-content/F/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'f1' } })
            const readF = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readFRes.arrayBuffer()))) as any
            expect(readF.name).toBe('KeepMyName')

            // Phase 12 Finding 1B: Shorter-prefix delta POST against 6-message chat returns 409 and preserves msg 6.
            const sixMsgs = Array.from({ length: 6 }, (_, i) => ({ role: i % 2 ? 'char' : 'user', data: `m-${i}`, chatId: `id-${i}` }))
            expect((await fetch(`${srv.baseUrl}/api/chat-content/M/1`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'delta-6', 'content-type': 'application/json' },
                body: JSON.stringify({ id: 'delta-6', name: 'Delta6', message: sixMsgs }),
            })).status).toBe(200)
            const fiveFp = prefixFingerprint(messageFingerprints(sixMsgs.slice(0, 5)), 5)
            for (const extraHeaders of [{}, { 'x-chat-base-total-count': '5', 'x-chat-base-total-fp': fiveFp }]) {
                const truncRes = await fetch(`${srv.baseUrl}/api/chat-content/M/1`, {
                    method: 'POST',
                    headers: {
                        'risu-auth': srv.jwt,
                        'cookie': srv.cookie,
                        'x-chat-id': 'delta-6',
                        'x-chat-base-count': '5',
                        'x-chat-base-fp': fiveFp,
                        ...extraHeaders,
                        'content-type': 'application/octet-stream',
                    },
                    body: Buffer.from(utils.encodeRisuSaveLegacy({ id: 'delta-6', name: 'Delta6', message: [] })),
                })
                expect(truncRes.status).toBe(409)
                expect((await truncRes.json()).code).toBe('CHAT_DELTA_BASE_MISMATCH')
            }
            const readDelta6Res = await fetch(`${srv.baseUrl}/api/chat-content/M/1`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'delta-6' } })
            const readDelta6 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readDelta6Res.arrayBuffer()))) as any
            expect(readDelta6.message).toHaveLength(6)
            expect(readDelta6.message[5].data).toBe('m-5')

            // Phase 12 Finding 2: Swapped scriptstate values produce distinct canonical SHA-256 hashes (never retire different body).
            const jobSwap = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'swap-1', ownerCharId: 'S', generationId: 'g-swap', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobSwap)
            const swapV2 = { id: 'swap-1', name: 'Swap', message: [{ role: 'char', data: 'same-msg' }], scriptstate: { mood: 'calm', location: 'cafe' } }
            const swapStale = { id: 'swap-1', name: 'Swap', message: [{ role: 'char', data: 'same-msg' }], scriptstate: { mood: 'cafe', location: 'calm' } }
            expect((await fetch(`${srv.baseUrl}/api/chat-content/S/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'swap-1', 'content-type': 'application/json' },
                body: JSON.stringify(swapV2),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'S', name: 'S', chats: [swapStale] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobSwap}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(409)
            const readSwapRes = await fetch(`${srv.baseUrl}/api/chat-content/S/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'swap-1' } })
            const readSwap = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readSwapRes.arrayBuffer()))) as any
            expect(readSwap.scriptstate).toEqual({ mood: 'calm', location: 'cafe' })
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'S', name: 'S', chats: [swapV2] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobSwap}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)

            // Phase 12 Findings 3 & 9: >10min TTL body survives stale root write on immediate GET, and Phase 10 full-object hash discharges cleanly via verified snapshot.
            const legacyNamedChat = { id: 'leg-h1', name: 'OldNamed', message: [{ role: 'char', data: 'v2-ttl' }] }
            const legacyFullHash = utils.calculateHash(utils.normalizeJSON(legacyNamedChat)).toString(16)
            const jobTtl = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'leg-h1', ownerCharId: 'H', generationId: 'g-ttl', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobTtl)
            await stopServer(proc)
            proc = null

            const sqlPhase12 = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            const oldAt = Date.now() - 15 * 60 * 1000
            sqlPhase12.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-posts',
                Buffer.from(JSON.stringify([{ chaId: 'H', chatId: 'leg-h1', at: oldAt, hash: legacyFullHash }])),
                Date.now(),
            )
            sqlPhase12.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/H\0leg-h1',
                Buffer.from(JSON.stringify(legacyNamedChat)),
                Date.now(),
            )
            sqlPhase12.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'database/database.bin',
                Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'H', name: 'H', chats: [chat('leg-h1', 'v1-stale', 'OldNamed')] }] })),
                Date.now(),
            )
            sqlPhase12.close()

            srv = await startServer()
            proc = srv.proc
            // Stale full root past 10min TTL keeps outstanding body v2-ttl on immediate GET (Finding 3).
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'H', name: 'H', chats: [chat('leg-h1', 'v1-stale', 'RenamedLater')] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobTtl}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(409)
            const immediateGetRes = await fetch(`${srv.baseUrl}/api/chat-content/H/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'leg-h1' } })
            const immediateGet = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await immediateGetRes.arrayBuffer()))) as any
            expect(immediateGet.message?.[0]?.data).toBe('v2-ttl')
            // Headerless GET resolves disk slot ID back to fullChatStore body (Table line 33).
            const headerlessGetRes = await fetch(`${srv.baseUrl}/api/chat-content/H/0`, { headers: { 'risu-auth': srv.jwt } })
            const headerlessGet = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await headerlessGetRes.arrayBuffer()))) as any
            expect(headerlessGet.message?.[0]?.data).toBe('v2-ttl')
            // Matching body with renamed name discharges Phase 10 full-object hash via verified snapshot (Finding 9).
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'H', name: 'H', chats: [{ ...legacyNamedChat, name: 'RenamedLater' }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobTtl}/claim`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(200)
            const sqlAfterLegacy = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            expect(sqlAfterLegacy.prepare('SELECT value FROM kv WHERE key = ?').get('config/unlisted-chat-body/H\0leg-h1')).toBeUndefined()
            sqlAfterLegacy.close()

            // Phase 12 Finding 8 + Table item 5: Colliding archived chat ID activates deterministically across restart without duplicating, and corrupt snapshot fails 500.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'ArchCol', name: 'ArchCol', chats: [chat('shared-col', 'v1-arch', 'ColChat')] }],
                })),
            })).status).toBe(200)
            const archCol = await fetch(`${srv.baseUrl}/api/characters/ArchCol/archive`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'LiveOwner', name: 'LiveOwner', chats: [chat('shared-col', 'live-data', 'Live')] }],
                    nodeOnlyArchivedCharacters: [archCol.stub],
                })),
            })).status).toBe(200)
            const actCol1 = await fetch(`${srv.baseUrl}/api/characters/ArchCol/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            const renamedColId = actCol1.character?.chats?.[0]?.id
            expect(typeof renamedColId).toBe('string')
            expect(renamedColId).not.toBe('shared-col')
            expect((await fetch(`${srv.baseUrl}/api/chat-content/ArchCol/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': renamedColId, 'content-type': 'application/json' },
                body: JSON.stringify(chat(renamedColId, 'v2-renamed-post', 'ColChat')),
            })).status).toBe(200)

            await stopServer(proc)
            proc = null
            srv = await startServer()
            proc = srv.proc
            const actCol2Res = await fetch(`${srv.baseUrl}/api/characters/ArchCol/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            })
            expect(actCol2Res.status).toBe(200)
            const actCol2 = await actCol2Res.json()
            expect(actCol2.character?.chats?.map((c: any) => c.id)).toEqual([renamedColId])
            const readColRes = await fetch(`${srv.baseUrl}/api/chat-content/ArchCol/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': renamedColId } })
            const readCol = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await readColRes.arrayBuffer()))) as any
            expect(readCol.message?.[0]?.data).toBe('v2-renamed-post')

            // Corrupt durable snapshot fails closed with 500 on activate.
            await stopServer(proc)
            proc = null
            const sqlCorrupt = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlCorrupt.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                `config/unlisted-chat-body/ArchCol\0${renamedColId}`,
                Buffer.from('{corrupt-json', 'utf8'),
                Date.now(),
            )
            sqlCorrupt.close()
            srv = await startServer()
            proc = srv.proc
            const actCorruptRes = await fetch(`${srv.baseUrl}/api/characters/ArchCol/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            })
            expect(actCorruptRes.status).toBe(500)

            // Phase 13 Table line 39: Legacy full-object hash refuses retirement on missing, malformed, and wrong-hash snapshot vectors.
            const vecChat = { id: 'leg-vec', name: 'VecOld', message: [{ role: 'char', data: 'vec-v2' }] }
            const vecFullHash = utils.computeLegacyFullChatHash(vecChat)
            const jobVec = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'leg-vec', ownerCharId: 'HV', generationId: 'g-vec', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobVec)
            await stopServer(proc)
            proc = null
            const sqlVec = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlVec.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-posts',
                Buffer.from(JSON.stringify([{ chaId: 'HV', chatId: 'leg-vec', at: Date.now() - 1000, hash: vecFullHash }])),
                Date.now(),
            )
            sqlVec.prepare('DELETE FROM kv WHERE key = ?').run('config/unlisted-chat-body/HV\0leg-vec')
            sqlVec.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'database/database.bin',
                Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'HV', name: 'HV', chats: [vecChat] }] })),
                Date.now(),
            )
            sqlVec.close()
            srv = await startServer()
            proc = srv.proc
            // (1) Missing snapshot refuses retirement (claim stays 409).
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'HV', name: 'HV', chats: [{ ...vecChat, name: 'VecRenamed1' }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobVec}/claim`, { method: 'POST', headers: { 'risu-auth': srv.jwt } })).status).toBe(409)
            // (2) Malformed JSON snapshot refuses retirement.
            await stopServer(proc); proc = null
            const sqlVecBad = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlVecBad.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run('config/unlisted-chat-body/HV\0leg-vec', Buffer.from('{bad-json'), Date.now())
            sqlVecBad.close()
            srv = await startServer(); proc = srv.proc
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'HV', name: 'HV', chats: [{ ...vecChat, name: 'VecRenamed2' }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobVec}/claim`, { method: 'POST', headers: { 'risu-auth': srv.jwt } })).status).toBe(409)
            // (3) Wrong-hash snapshot refuses retirement.
            await stopServer(proc); proc = null
            const sqlVecWrong = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlVecWrong.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/HV\0leg-vec',
                Buffer.from(JSON.stringify({ id: 'leg-vec', name: 'VecOld', message: [{ role: 'char', data: 'wrong-hash-body' }] })),
                Date.now(),
            )
            sqlVecWrong.close()
            srv = await startServer(); proc = srv.proc
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'HV', name: 'HV', chats: [{ ...vecChat, name: 'VecRenamed3' }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobVec}/claim`, { method: 'POST', headers: { 'risu-auth': srv.jwt } })).status).toBe(409)

            // Phase 13 Finding 3A: Empty-base (0) delta POST protection.
            const chatFp = require('./chatFingerprint.cjs')
            const emptyFp = chatFp.prefixFingerprint([], 0)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'empty-c', 'content-type': 'application/json' },
                body: JSON.stringify({ id: 'empty-c', name: 'E', message: [] }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'empty-c', 'content-type': 'application/json' },
                body: JSON.stringify({ id: 'empty-c', name: 'E', message: [{ role: 'user', data: 'remote-first', chatId: 'rf1' }] }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'empty-c', 'content-type': 'application/json',
                    'x-chat-base-count': '0', 'x-chat-base-fp': emptyFp, 'x-chat-base-total-count': '0', 'x-chat-base-total-fp': emptyFp,
                },
                body: JSON.stringify({ id: 'empty-c', name: 'E', message: [{ role: 'user', data: 'stale-empty', chatId: 'se1' }] }),
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'empty-c2', 'content-type': 'application/json' },
                body: JSON.stringify({ id: 'empty-c2', name: 'E2', message: [] }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'empty-c2', 'content-type': 'application/json',
                    'x-chat-base-count': '0', 'x-chat-base-fp': emptyFp, 'x-chat-base-total-count': '0', 'x-chat-base-total-fp': emptyFp,
                },
                body: JSON.stringify({ id: 'empty-c2', name: 'E2', message: [{ role: 'user', data: 'first-delta', chatId: 'fd1' }] }),
            })).status).toBe(200)
            const readEmpty2 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/E/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'empty-c2' },
            })).arrayBuffer()))) as any
            expect(readEmpty2.message?.map((m: any) => m.data)).toEqual(['first-delta'])

            // Phase 13 Finding 7: Shared fixed-vector SHA-256 parity + own __proto__ root-commit non-collision.
            const vec1 = JSON.parse('{"id":"v1","name":"Ignored","lastDate":123,"folderId":"f1","modules":["m"],"_stub":true,"message":[{"role":"char","data":"안녕😀"}],"scriptstate":{"10":1,"2":2,"안녕":"세상","😀":"emoji","neg":-0,"frac":1e-7}}')
            const protoObj = JSON.parse('{"id":"v2","message":[],"scriptstate":{"__proto__":"own"}}')
            const emptyState = JSON.parse('{"id":"v2","message":[],"scriptstate":{}}')
            const bigIntObj = JSON.parse('{"id":"v3","message":[],"big":9007199254740993}')
            const bigRounded = JSON.parse('{"id":"v3","message":[],"big":9007199254740992}')
            expect(utils.computeChatContentHash(vec1)).toBe('v2:f7e8c8fa984cde7a568e681db70b83ab13d49be7665062a124a34b25d9734c84')
            expect(utils.computeChatContentHash(protoObj)).toBe('v2:427bdd06e33c36ad810a4f49be12fd960e391b9979a069942a5c3e834b9ebd9b')
            expect(utils.computeChatContentHash(emptyState)).toBe('v2:97cc4d29a2c331b84ad644488eff3ab73364d91a3325dd4ccd9378d4f1525bac')
            expect(utils.computeChatContentHash(bigIntObj)).toBe('v2:793436249b026eb0925bf0cfd786c5bb9c5bada1f9cac357f12c1c5be3b317b8')
            expect(utils.computeChatContentHash(bigIntObj)).toBe(utils.computeChatContentHash(bigRounded))

            const jobProto = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'proto-1', ownerCharId: 'P', generationId: 'g-proto', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobProto)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/P/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'proto-1', 'content-type': 'application/json' },
                body: '{"id":"proto-1","name":"P","message":[{"role":"char","data":"p"}],"scriptstate":{"__proto__":"own"}}',
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'P', name: 'P', chats: [{ id: 'proto-1', name: 'P', message: [{ role: 'char', data: 'p' }], scriptstate: {} }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobProto}/claim`, { method: 'POST', headers: { 'risu-auth': srv.jwt } })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'P', name: 'P', chats: [{ id: 'proto-1', name: 'P', _stub: true }] }],
                })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobProto}/claim`, { method: 'POST', headers: { 'risu-auth': srv.jwt } })).status).toBe(200)

            // Phase 13 Finding 8: Archive retry where collision appears BETWEEN activation #1 and #2 migrates unlisted snapshot atomically.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'RetryCol', name: 'RetryCol', chats: [chat('x-col', 'v1-orig', 'XCol')] }],
                })),
            })).status).toBe(200)
            const retryArch = await fetch(`${srv.baseUrl}/api/characters/RetryCol/archive`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [],
                    nodeOnlyArchivedCharacters: [retryArch.stub],
                })),
            })).status).toBe(200)
            const actRetry1 = await fetch(`${srv.baseUrl}/api/characters/RetryCol/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            expect(actRetry1.character?.chats?.[0]?.id).toBe('x-col')
            expect((await fetch(`${srv.baseUrl}/api/chat-content/RetryCol/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'x-col', 'content-type': 'application/json' },
                body: JSON.stringify(chat('x-col', 'v2-uncommitted', 'XCol')),
            })).status).toBe(200)
            // Another live character claims x-col before RetryCol finishes committing root.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'Stealer', name: 'Stealer', chats: [chat('x-col', 'stealer-body', 'Stolen')] }],
                    nodeOnlyArchivedCharacters: [retryArch.stub],
                })),
            })).status).toBe(200)
            const actRetry2 = await fetch(`${srv.baseUrl}/api/characters/RetryCol/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            const migratedId = actRetry2.character?.chats?.[0]?.id
            expect(typeof migratedId).toBe('string')
            expect(migratedId).not.toBe('x-col')
            const migratedGet = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/RetryCol/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': migratedId },
            })).arrayBuffer()))) as any
            expect(migratedGet.message?.[0]?.data).toBe('v2-uncommitted')
            await stopServer(proc); proc = null
            const sqlMig = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            expect(sqlMig.prepare('SELECT value FROM kv WHERE key = ?').get('config/unlisted-chat-body/RetryCol\0x-col')).toBeUndefined()
            expect(sqlMig.prepare('SELECT value FROM kv WHERE key = ?').get(`config/unlisted-chat-body/RetryCol\0${migratedId}`)).toBeDefined()
            sqlMig.close()
            srv = await startServer(); proc = srv.proc
            const actRetry3 = await fetch(`${srv.baseUrl}/api/characters/RetryCol/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            expect(actRetry3.character?.chats?.map((c: any) => c.id)).toEqual([migratedId])
            const migratedGet3 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/RetryCol/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': migratedId },
            })).arrayBuffer()))) as any
            expect(migratedGet3.message?.[0]?.data).toBe('v2-uncommitted')

            // Phase 13 Finding 9: Cold start without database/database.bin serves acknowledged unlisted body.
            await stopServer(proc); proc = null
            const sqlClearDb = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlClearDb.prepare('DELETE FROM kv WHERE key = ?').run('database/database.bin')
            sqlClearDb.close()
            srv = await startServer(); proc = srv.proc
            expect((await fetch(`${srv.baseUrl}/api/chat-content/ColdNoDb/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'cold-1', 'content-type': 'application/json' },
                body: JSON.stringify(chat('cold-1', 'acknowledged-no-db', 'Cold')),
            })).status).toBe(200)
            await stopServer(proc); proc = null
            srv = await startServer(); proc = srv.proc
            const coldGetRes = await fetch(`${srv.baseUrl}/api/chat-content/ColdNoDb/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'cold-1' },
            })
            expect(coldGetRes.status).toBe(200)
            const coldGet = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await coldGetRes.arrayBuffer()))) as any
            expect(coldGet.message?.[0]?.data).toBe('acknowledged-no-db')

            // Phase 14 Finding 3 + Table line 35: x-chat-server-count/fp headers & strict decimal count grammar.
            const legacyNoIdChat = { id: 'leg-serv-ver', name: 'LegVer', message: [{ role: 'user', data: 'no-id-msg', time: 1 }] }
            expect((await fetch(`${srv.baseUrl}/api/chat-content/LSV/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'leg-serv-ver', 'content-type': 'application/json' },
                body: JSON.stringify(legacyNoIdChat),
            })).status).toBe(200)
            const verGetRes = await fetch(`${srv.baseUrl}/api/chat-content/LSV/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'leg-serv-ver' } })
            expect(verGetRes.status).toBe(200)
            const srvCountHdr = verGetRes.headers.get('x-chat-server-count')
            const srvFpHdr = verGetRes.headers.get('x-chat-server-fp')
            expect(srvCountHdr).toBe('1')
            expect(srvFpHdr).toBeTruthy()
            for (const badCount of ['', '1e2', '0x1', '+1', '-1']) {
                expect((await fetch(`${srv.baseUrl}/api/chat-content/LSV/0`, {
                    method: 'POST',
                    headers: {
                        'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'leg-serv-ver', 'content-type': 'application/json',
                        'x-chat-base-count': badCount, 'x-chat-base-fp': srvFpHdr!,
                    },
                    body: JSON.stringify({ ...legacyNoIdChat, note: 'bad-count', message: [] }),
                })).status).toBe(409)
                expect((await fetch(`${srv.baseUrl}/api/chat-content/LSV/0`, {
                    method: 'POST',
                    headers: {
                        'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'leg-serv-ver', 'content-type': 'application/json',
                        'x-chat-base-count': srvCountHdr!, 'x-chat-base-fp': srvFpHdr!,
                        'x-chat-base-total-count': badCount, 'x-chat-base-total-fp': srvFpHdr!,
                    },
                    body: JSON.stringify({ ...legacyNoIdChat, note: 'bad-total', message: [] }),
                })).status).toBe(409)
            }
            expect((await fetch(`${srv.baseUrl}/api/chat-content/LSV/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'leg-serv-ver', 'content-type': 'application/json',
                    'x-chat-base-count': srvCountHdr!, 'x-chat-base-fp': srvFpHdr!, 'x-chat-base-total-count': srvCountHdr!, 'x-chat-base-total-fp': srvFpHdr!,
                },
                body: JSON.stringify({ ...legacyNoIdChat, note: 'meta-ok', message: [] }),
            })).status).toBe(200)

            // Phase 14 Finding 7 & 8: Binary encode/decode preserves own __proto__ and __proto_, plus decimal 0.9007199254740993 & big int delta parity.
            const decObj = JSON.parse('{"id":"dec-1","message":[],"val":0.9007199254740993}')
            expect(utils.computeChatContentHash(decObj)).toBe('v2:5162737d866efc69b7d19184f19fceff6f28a56139eb4f2f6328890d4f9d8b2a')
            const binProto = JSON.parse('{"id":"proto-bin","name":"PB","message":[{"role":"char","data":"big","big":9007199254740993}],"scriptstate":{"__proto__":"s1","__proto_":"s2","ok":7}}')
            const bigMsg = JSON.parse('{"role":"char","data":"big","big":9007199254740993}')
            expect(chatFp.prefixFingerprint(chatFp.messageFingerprints([bigMsg]), 1)).toBe('827f27813f8f7e97')
            const jobProtoBin = (await fetch(`${srv.baseUrl}/api/model-jobs`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'content-type': 'application/json' },
                body: JSON.stringify({ targetUrl: upstreamUrl, method: 'POST', body: '{}', chatId: 'proto-bin', ownerCharId: 'PB', generationId: 'g-pb', kind: 'main', adapterKind: 'openai', streaming: true }),
            }).then((r) => r.json())).jobId
            await waitJobDone(srv.baseUrl, srv.jwt, jobProtoBin)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/PB/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'proto-bin', 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(binProto)),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'PB', name: 'PB', chats: [{ id: 'proto-bin', name: 'PB', _stub: true }] }] })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/model-jobs/${jobProtoBin}/claim`, { method: 'POST', headers: { 'risu-auth': srv.jwt } })).status).toBe(200)
            // Phase 15 F8 exact scenarios: decimal snapshot reload & conditioned delta POST using browser-decoded big integer fp.
            expect((await fetch(`${srv.baseUrl}/api/chat-content/F8Dec/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'dec-1', 'content-type': 'application/json' },
                body: '{"id":"dec-1","message":[],"val":0.9007199254740993}',
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/PB/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'proto-bin', 'content-type': 'application/json',
                    'x-chat-base-count': '1', 'x-chat-base-fp': '827f27813f8f7e97',
                    'x-chat-base-total-count': '1', 'x-chat-base-total-fp': '827f27813f8f7e97',
                },
                body: JSON.stringify({ id: 'proto-bin', name: 'PB', message: [{ role: 'user', data: 'delta-after-big', chatId: 'dab-1' }], scriptstate: binProto.scriptstate }),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/db/flush`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie },
            })).status).toBe(200)
            await stopServer(proc); proc = null
            srv = await startServer(); proc = srv.proc
            const f8DecGet = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/F8Dec/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'dec-1' },
            })).arrayBuffer()))) as any
            expect(f8DecGet.val).toBe(0.9007199254740993)
            expect(utils.computeChatContentHash(f8DecGet)).toBe('v2:5162737d866efc69b7d19184f19fceff6f28a56139eb4f2f6328890d4f9d8b2a')
            const pbGetRes = await fetch(`${srv.baseUrl}/api/chat-content/PB/0`, { headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'proto-bin' } })
            const pbDec = await utils.decodeRisuSave(Buffer.from(await pbGetRes.arrayBuffer())) as any
            expect(Object.getPrototypeOf(pbDec.scriptstate)).toBe(Object.prototype)
            expect(Object.getOwnPropertyDescriptor(pbDec.scriptstate, '__proto__')?.value).toBe('s1')
            expect(Object.getOwnPropertyDescriptor(pbDec.scriptstate, '__proto_')?.value).toBe('s2')
            expect(pbDec.message?.map((m: any) => m.data)).toEqual(['big', 'delta-after-big'])

            // Phase 14 Finding 9: Second collision X -> Y -> Z yields exactly ONE slot [Z] with updated body.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'ColXYZ', name: 'ColXYZ', chats: [chat('x0-xyz', 'v1-xyz', 'XYZ')] }] })),
            })).status).toBe(200)
            const archXYZ = await fetch(`${srv.baseUrl}/api/characters/ColXYZ/archive`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'Steal1', name: 'Steal1', chats: [chat('x0-xyz', 's1', 'S1')] }],
                    nodeOnlyArchivedCharacters: [archXYZ.stub],
                })),
            })).status).toBe(200)
            const actXYZ1 = await fetch(`${srv.baseUrl}/api/characters/ColXYZ/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            const idY = actXYZ1.character?.chats?.[0]?.id
            expect(idY).toBeTruthy()
            expect(idY).not.toBe('x0-xyz')
            expect((await fetch(`${srv.baseUrl}/api/chat-content/ColXYZ/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': idY, 'content-type': 'application/json' },
                body: JSON.stringify(chat(idY, 'v2-under-Y', 'XYZ')),
            })).status).toBe(200)

            // Stealer2 now claims BOTH X and Y before activation #2!
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [
                        { chaId: 'Steal1', name: 'Steal1', chats: [chat('x0-xyz', 's1', 'S1')] },
                        { chaId: 'Steal2', name: 'Steal2', chats: [chat(idY, 's2', 'S2')] },
                    ],
                    nodeOnlyArchivedCharacters: [archXYZ.stub],
                })),
            })).status).toBe(200)

            // Phase 14/15 Finding 5: After restart while archived, verify exact 409 error codes (CHAT_ARCHIVED_PENDING vs CHARACTER_ARCHIVED).
            await stopServer(proc); proc = null
            srv = await startServer(); proc = srv.proc
            const archPendingGet = await fetch(`${srv.baseUrl}/api/chat-content/ColXYZ/-1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': idY },
            })
            expect(archPendingGet.status).toBe(409)
            expect((await archPendingGet.json()).code).toBe('CHAT_ARCHIVED_PENDING')
            const archCharGet = await fetch(`${srv.baseUrl}/api/chat-content/ColXYZ/-1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'not-an-unlisted-chat' },
            })
            expect(archCharGet.status).toBe(409)
            expect((await archCharGet.json()).code).toBe('CHARACTER_ARCHIVED')

            // Now activate #2 -> produces ONE slot [Z] with v2-under-Y!
            const actXYZ2 = await fetch(`${srv.baseUrl}/api/characters/ColXYZ/activate`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'content-type': 'application/json' },
                body: '{}',
            }).then((r) => r.json())
            const idsXYZ2 = actXYZ2.character?.chats?.map((c: any) => c.id)
            expect(idsXYZ2).toHaveLength(1)
            const idZ = idsXYZ2[0]
            expect(idZ).not.toBe('x0-xyz')
            expect(idZ).not.toBe(idY)
            const xyzGet2 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/ColXYZ/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': idZ },
            })).arrayBuffer()))) as any
            expect(xyzGet2.message?.[0]?.data).toBe('v2-under-Y')

            // Phase 15 Finding 6 + Phase 16 Coverage Gap: Valid-JSON snapshots missing message[], wrong id, or wrong v2 hash (all with older root body present & both explicit/headerless lookups) fail 500.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{
                        chaId: 'WrongV2Owner',
                        name: 'WV2',
                        chats: [
                            chat('wrong-v2', 'stale-root-copy-0', 'OldRoot0'),
                            chat('listed-nomsg', 'stale-root-copy-1', 'OldRoot1'),
                            chat('listed-wrongid', 'stale-root-copy-2', 'OldRoot2'),
                        ],
                    }],
                })),
            })).status).toBe(200)
            await stopServer(proc); proc = null
            const sqlCorruptGet = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/CorruptOwner\0corrupt-chat',
                Buffer.from('{corrupt-json', 'utf8'),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/CorruptOwner\0corrupt-nomsg',
                Buffer.from(JSON.stringify({ id: 'corrupt-nomsg', name: 'NoMsg' }), 'utf8'),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/CorruptOwner\0corrupt-wrongid',
                Buffer.from(JSON.stringify({ id: 'other-id', name: 'WrongId', message: [] }), 'utf8'),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/WrongV2Owner\0wrong-v2',
                Buffer.from(JSON.stringify(chat('wrong-v2', 'forged-body', 'Forged')), 'utf8'),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/WrongV2Owner\0listed-nomsg',
                Buffer.from(JSON.stringify({ id: 'listed-nomsg', name: 'ListedNoMsg' }), 'utf8'),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-body/WrongV2Owner\0listed-wrongid',
                Buffer.from(JSON.stringify({ id: 'wrong-other-id', name: 'ListedWrongId', message: [] }), 'utf8'),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'coldstorage/cold-bad-str',
                zlib.gzipSync(Buffer.from(JSON.stringify({ message: 'not-an-array' }), 'utf8')),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'coldstorage/cold-bad-empty',
                zlib.gzipSync(Buffer.from(JSON.stringify({}), 'utf8')),
                Date.now(),
            )
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'coldstorage/cold-valid-key',
                zlib.gzipSync(Buffer.from(JSON.stringify([{ role: 'user', data: 'cold-msg', chatId: 'cm-1' }]), 'utf8')),
                Date.now(),
            )
            const prevMarkers = JSON.parse(Buffer.from(sqlCorruptGet.prepare('SELECT value FROM kv WHERE key = ?').get('config/unlisted-chat-posts')?.value || '[]').toString('utf8'))
            prevMarkers.push({ chaId: 'CorruptOwner', chatId: 'corrupt-chat', at: Date.now(), hash: 'v2:abc' })
            prevMarkers.push({ chaId: 'CorruptOwner', chatId: 'corrupt-nomsg', at: Date.now() })
            prevMarkers.push({ chaId: 'CorruptOwner', chatId: 'corrupt-wrongid', at: Date.now() })
            prevMarkers.push({ chaId: 'WrongV2Owner', chatId: 'wrong-v2', at: Date.now(), hash: 'v2:0000000000000000000000000000000000000000000000000000000000000000' })
            prevMarkers.push({ chaId: 'WrongV2Owner', chatId: 'listed-nomsg', at: Date.now() })
            prevMarkers.push({ chaId: 'WrongV2Owner', chatId: 'listed-wrongid', at: Date.now() })
            sqlCorruptGet.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                'config/unlisted-chat-posts',
                Buffer.from(JSON.stringify(prevMarkers)),
                Date.now(),
            )
            sqlCorruptGet.close()
            srv = await startServer(); proc = srv.proc
            expect((await fetch(`${srv.baseUrl}/api/chat-content/CorruptOwner/-1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'corrupt-chat' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/CorruptOwner/-1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'corrupt-nomsg' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/CorruptOwner/-1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'corrupt-wrongid' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/WrongV2Owner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'wrong-v2' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/WrongV2Owner/0`, {
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/WrongV2Owner/1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'listed-nomsg' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/WrongV2Owner/1`, {
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/WrongV2Owner/2`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'listed-wrongid' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/WrongV2Owner/2`, {
                headers: { 'risu-auth': srv.jwt },
            })).status).toBe(500)

            // Phase 16 Blocker 3 & 4: Malformed cold bodies fail 500, and rejected delta on unlisted cold chat leaves GET 200 intact.
            expect((await fetch(`${srv.baseUrl}/api/chat-content/BadColdOwner/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'bad-cold-str', 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(chat('bad-cold-str', '\uEF01COLDSTORAGE\uEF01cold-bad-str', 'ColdBadStr'))),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/BadColdOwner/1`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'bad-cold-empty', 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(chat('bad-cold-empty', '\uEF01COLDSTORAGE\uEF01cold-bad-empty', 'ColdBadEmpty'))),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/BadColdOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'bad-cold-str' },
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/BadColdOwner/1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'bad-cold-empty' },
            })).status).toBe(500)

            expect((await fetch(`${srv.baseUrl}/api/chat-content/ColdDeltaOwner/0`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'x-chat-id': 'cold-delta-chat', 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(chat('cold-delta-chat', '\uEF01COLDSTORAGE\uEF01cold-valid-key', 'ColdDelta'))),
            })).status).toBe(200)
            const staleColdDeltaRes = await fetch(`${srv.baseUrl}/api/chat-content/ColdDeltaOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'cold-delta-chat',
                    'x-chat-base-count': '0',
                    'x-chat-base-fp': prefixFingerprint([], 0),
                    'x-chat-base-total-count': '99',
                    'x-chat-base-total-fp': 'stale-fp',
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ id: 'cold-delta-chat', name: 'ColdDelta', note: '', localLore: [], message: [] })),
            })
            expect(staleColdDeltaRes.status).toBe(409)
            expect((await staleColdDeltaRes.json()).code).toBe('CHAT_DELTA_BASE_MISMATCH')
            const validColdGetRes = await fetch(`${srv.baseUrl}/api/chat-content/ColdDeltaOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'cold-delta-chat' },
            })
            expect(validColdGetRes.status).toBe(200)
            const validColdBody = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await validColdGetRes.arrayBuffer()))) as any
            expect(validColdBody.message?.[0]?.data).toBe('cold-msg')

            // Phase 15 Finding 4: Atomic asset manifest staging (bad second module & SQLite root TX failure preserve live pointer + prior manifest rows).
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'Coherent', name: 'Coherent', chats: [chat('coh-1', 'keep-me', 'C')] }],
                    modules: [{ id: 'mod-a', name: 'ModA', assets: [['a1', 'assets/a1.png', 'png']] }],
                })),
            })).status).toBe(200)
            const origDescRes = await fetch(`${srv.baseUrl}/api/asset-manifests/owner/module/mod-a`, { headers: { 'risu-auth': srv.jwt } })
            expect(origDescRes.status).toBe(200)
            const origDescA = await origDescRes.json()
            expect(origDescA?.id).toBeTruthy()
            const origPageRes = await fetch(`${srv.baseUrl}/api/asset-manifests/${origDescA.id}`, { headers: { 'risu-auth': srv.jwt } })
            expect(origPageRes.status).toBe(200)
            expect((await origPageRes.json()).items?.[0]?.[0]).toBe('a1')

            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'ShouldNotLand', name: 'Bad', chats: [] }],
                    modules: [
                        { id: 'mod-a', name: 'ModA', assets: [['a2', 'assets/a2.png', 'png']] },
                        { id: 'bad-mod', name: 'BadMod', assets: [['only-one']] },
                    ],
                })),
            })).status).toBe(500)
            expect((await fetch(`${srv.baseUrl}/api/asset-manifests/owner/module/mod-a`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).id).toBe(origDescA.id)
            const afterBadStripPageRes = await fetch(`${srv.baseUrl}/api/asset-manifests/${origDescA.id}`, { headers: { 'risu-auth': srv.jwt } })
            expect(afterBadStripPageRes.status).toBe(200)
            expect((await afterBadStripPageRes.json()).items?.[0]?.[0]).toBe('a1')

            const sqlTrg = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
            sqlTrg.exec(`
                CREATE TRIGGER trg_fail_root_ins BEFORE INSERT ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'inject-root-tx-fail'); END;
                CREATE TRIGGER trg_fail_root_upd BEFORE UPDATE ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'inject-root-tx-fail'); END;
            `)
            sqlTrg.close()
            try {
                expect((await fetch(`${srv.baseUrl}/api/write`, {
                    method: 'POST',
                    headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                    body: Buffer.from(utils.encodeRisuSaveLegacy({
                        characters: [{ chaId: 'ShouldNotLandTx', name: 'BadTx', chats: [] }],
                        modules: [{ id: 'mod-a', name: 'ModA', assets: [['a3', 'assets/a3.png', 'png']] }],
                    })),
                })).status).toBe(500)
            } finally {
                const sqlDropTrg = new BetterSqlite3(path.join(tempDir, 'save', 'risuai.db'))
                sqlDropTrg.exec('DROP TRIGGER IF EXISTS trg_fail_root_ins; DROP TRIGGER IF EXISTS trg_fail_root_upd;')
                sqlDropTrg.close()
            }
            expect((await fetch(`${srv.baseUrl}/api/asset-manifests/owner/module/mod-a`, { headers: { 'risu-auth': srv.jwt } }).then((r) => r.json())).id).toBe(origDescA.id)
            const afterTxFailPageRes = await fetch(`${srv.baseUrl}/api/asset-manifests/${origDescA.id}`, { headers: { 'risu-auth': srv.jwt } })
            expect(afterTxFailPageRes.status).toBe(200)
            expect((await afterTxFailPageRes.json()).items?.[0]?.[0]).toBe('a1')
            const coherentWarm = await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })).arrayBuffer())) as any
            expect(coherentWarm.characters?.map((c: any) => c.chaId)).toEqual(['Coherent'])

            // Phase 15 Finding 5: Empty chat-level ID on full /api/write gets UUID before stubbing & matches cold reads.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'EmptyChatIdOwner', name: 'E', chats: [{ name: 'NoChatId', message: [{ role: 'user', data: 'legacy-body', chatId: 'm1' }] }] }],
                })),
            })).status).toBe(200)
            const warmEmptyIdDb = await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })).arrayBuffer())) as any
            const idWarm = warmEmptyIdDb.characters?.[0]?.chats?.[0]?.id
            expect(typeof idWarm).toBe('string')
            expect(idWarm.length).toBeGreaterThan(0)
            const emptyIdBodyWarm = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/EmptyChatIdOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': idWarm },
            })).arrayBuffer()))) as any
            expect(emptyIdBodyWarm.message?.[0]?.data).toBe('legacy-body')
            await stopServer(proc); proc = null
            srv = await startServer(); proc = srv.proc
            const coldEmptyIdDb = await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })).arrayBuffer())) as any
            expect(coldEmptyIdDb.characters?.[0]?.chats?.[0]?.id).toBe(idWarm)
            const emptyIdBodyCold = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/EmptyChatIdOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': idWarm },
            })).arrayBuffer()))) as any
            expect(emptyIdBodyCold.message?.[0]?.data).toBe('legacy-body')

            // Phase 15 Finding 3: Post-commit publication failure invalidates warm dbCache/ETag/fullChatStore to match cold disk state.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'PostCommitV1', name: 'V1', chats: [chat('pc-v1', 'v1-body', 'C1')] }] })),
            })).status).toBe(200)
            await stopServer(proc); proc = null
            srv = await startServer({ POCKETRISU_TEST_FAIL_POST_COMMIT_ONCE: '1' }); proc = srv.proc
            const readV1Res = await fetch(`${srv.baseUrl}/api/read`, { headers: { 'risu-auth': srv.jwt, 'file-path': dbKey } })
            const etagV1 = readV1Res.headers.get('x-db-etag')
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ characters: [{ chaId: 'PostCommitV2', name: 'V2', chats: [chat('pc-v2', 'v2-committed-body', 'C2')] }] })),
            })).status).toBe(500)
            const warmV2Res = await fetch(`${srv.baseUrl}/api/read`, { headers: { 'risu-auth': srv.jwt, 'file-path': dbKey } })
            const warmV2Etag = warmV2Res.headers.get('x-db-etag')
            expect(warmV2Etag).toBeTruthy()
            expect(warmV2Etag).not.toBe(etagV1)
            const warmV2 = await utils.decodeRisuSave(Buffer.from(await warmV2Res.arrayBuffer())) as any
            expect(warmV2.characters?.map((c: any) => c.chaId)).toEqual(['PostCommitV2'])
            const warmV2Body = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/PostCommitV2/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'pc-v2' },
            })).arrayBuffer()))) as any
            expect(warmV2Body.message?.[0]?.data).toBe('v2-committed-body')

            await stopServer(proc); proc = null
            srv = await startServer(); proc = srv.proc
            const coldV2Res = await fetch(`${srv.baseUrl}/api/read`, { headers: { 'risu-auth': srv.jwt, 'file-path': dbKey } })
            expect(coldV2Res.headers.get('x-db-etag')).toBe(warmV2Etag)
            const coldV2 = await utils.decodeRisuSave(Buffer.from(await coldV2Res.arrayBuffer())) as any
            expect(coldV2.characters?.map((c: any) => c.chaId)).toEqual(['PostCommitV2'])
            const coldV2Body = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/PostCommitV2/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'pc-v2' },
            })).arrayBuffer()))) as any
            expect(coldV2Body.message?.[0]?.data).toBe('v2-committed-body')

            // Phase 16 Blocker 5: Deleted root metadata (explicit null stub fields) persists across root save & cold reload while omitted legacy stub keys preserve server values.
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{
                        chaId: 'MetaDelOwner',
                        name: 'MetaDel',
                        chatFolders: [{ id: 'F-old', name: 'FOld' }, { id: 'F-keep', name: 'FKeep' }],
                        chats: [
                            { id: 'c-clear', name: 'Initial', folderId: 'F-old', modules: ['m-old'], lastDate: 1111, message: [{ role: 'user', data: 'keep-body', chatId: 'km-1' }] },
                            { id: 'c-legacy', name: 'Legacy', folderId: 'F-keep', modules: ['m-keep'], lastDate: 1111, message: [{ role: 'user', data: 'legacy-body', chatId: 'lm-1' }] },
                        ],
                    }],
                })),
            })).status).toBe(200)
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{
                        chaId: 'MetaDelOwner',
                        name: 'MetaDel',
                        chatFolders: [{ id: 'F-old', name: 'FOld' }, { id: 'F-keep', name: 'FKeep' }],
                        chats: [
                            { id: 'c-clear', name: 'Cleared', _stub: true, folderId: null, modules: null, lastDate: null },
                            { id: 'c-legacy', name: 'Legacy', _stub: true },
                        ],
                    }],
                })),
            })).status).toBe(200)
            await stopServer(proc); proc = null
            srv = await startServer(); proc = srv.proc
            const coldMetaDb = await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })).arrayBuffer())) as any
            const coldStubs = coldMetaDb.characters?.[0]?.chats ?? []
            expect(coldStubs[0].name).toBe('Cleared')
            expect(Object.prototype.hasOwnProperty.call(coldStubs[0], 'folderId')).toBe(true)
            expect(coldStubs[0].folderId).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(coldStubs[0], 'modules')).toBe(true)
            expect(coldStubs[0].modules).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(coldStubs[0], 'lastDate')).toBe(true)
            expect(coldStubs[0].lastDate).toBeNull()
            expect(coldStubs[1].folderId).toBe('F-keep')
            expect(coldStubs[1].modules).toEqual(['m-keep'])
            expect(coldStubs[1].lastDate).toBe(1111)
            const coldClearedBody = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/MetaDelOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'c-clear' },
            })).arrayBuffer()))) as any
            expect(Object.prototype.hasOwnProperty.call(coldClearedBody, 'folderId')).toBe(true)
            expect(coldClearedBody.folderId).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(coldClearedBody, 'modules')).toBe(true)
            expect(coldClearedBody.modules).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(coldClearedBody, 'lastDate')).toBe(true)
            expect(coldClearedBody.lastDate).toBeNull()
            expect(coldClearedBody.message?.[0]?.data).toBe('keep-body')
            const coldLegacyBody = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/MetaDelOwner/1`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'c-legacy' },
            })).arrayBuffer()))) as any
            expect(coldLegacyBody.folderId).toBe('F-keep')
            expect(coldLegacyBody.modules).toEqual(['m-keep'])
            expect(coldLegacyBody.lastDate).toBe(1111)

            // Phase 18 Finding 2: HTTP metadata-only CAS (`x-chat-server-meta-fp` / `x-chat-base-meta-fp`).
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'MetaCasOwner', name: 'MC', chats: [chat('mc-1', 'm0-body', 'MC')] }],
                })),
            })).status).toBe(200)
            const metaGet0 = await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'mc-1' },
            })
            expect(metaGet0.status).toBe(200)
            const metaFp0 = metaGet0.headers.get('x-chat-server-meta-fp') || ''
            expect(metaFp0.length).toBeGreaterThan(0)
            const decodedMeta0 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await metaGet0.arrayBuffer()))) as any
            const fp0 = prefixFingerprint(messageFingerprints(decodedMeta0.message), 1)

            expect((await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'mc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': fp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': fp0,
                    'x-chat-base-meta-fp': metaFp0,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedMeta0,
                    note: 'B-note',
                    bookmarks: ['m0'],
                    bookmarkNames: { m0: 'B-fav' },
                    hypaV3Data: { summaries: [{ text: 'B-sum', chatMemos: ['m0'], isImportant: false }] },
                    message: [],
                })),
            })).status).toBe(200)

            const metaGet1 = await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'mc-1' },
            })
            expect(metaGet1.status).toBe(200)
            const metaFp1 = metaGet1.headers.get('x-chat-server-meta-fp') || ''
            expect(metaFp1.length).toBeGreaterThan(0)
            expect(metaFp1).not.toBe(metaFp0)

            const staleAppendRes = await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'mc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': fp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': fp0,
                    'x-chat-base-meta-fp': metaFp0,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedMeta0,
                    message: [{ role: 'user', data: 'R_A', chatId: 'ra-cas' }],
                })),
            })
            expect(staleAppendRes.status).toBe(409)
            expect((await staleAppendRes.json()).code).toBe('CHAT_DELTA_BASE_MISMATCH')

            const emptyMetaHeaderRes = await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'mc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': fp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': fp0,
                    'x-chat-base-meta-fp': '',
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedMeta0,
                    message: [{ role: 'user', data: 'R_A', chatId: 'ra-cas' }],
                })),
            })
            expect(emptyMetaHeaderRes.status).toBe(409)
            expect((await emptyMetaHeaderRes.json()).code).toBe('CHAT_DELTA_BASE_MISMATCH')

            const freshRetryRes = await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'mc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': fp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': fp0,
                    'x-chat-base-meta-fp': metaFp1,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedMeta0,
                    note: 'B-note',
                    bookmarks: ['m0'],
                    bookmarkNames: { m0: 'B-fav' },
                    hypaV3Data: { summaries: [{ text: 'B-sum', chatMemos: ['m0'], isImportant: false }] },
                    message: [{ role: 'user', data: 'R_A', chatId: 'ra-cas' }],
                })),
            })
            expect(freshRetryRes.status).toBe(200)
            const finalMetaBody = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/MetaCasOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'mc-1' },
            })).arrayBuffer()))) as any
            expect(finalMetaBody.message?.map((m: any) => m.data)).toEqual(['m0-body', 'R_A'])
            expect(finalMetaBody.note).toBe('B-note')
            expect(finalMetaBody.bookmarks).toEqual(['m0'])
            expect(finalMetaBody.bookmarkNames).toEqual({ m0: 'B-fav' })
            expect(finalMetaBody.hypaV3Data?.summaries?.[0]).toMatchObject({ text: 'B-sum', chatMemos: ['m0'] })

            // Phase 19 Finding 5: Omitted folderId/modules vs explicit null changes x-chat-server-meta-fp and blocks stale append (409).
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{
                        chaId: 'NullMetaCasOwner',
                        name: 'NMC',
                        chats: [{ id: 'nmc-1', name: 'NMC', note: '', localLore: [], message: [{ role: 'user', data: 'nm0', chatId: 'nm0' }] }],
                    }],
                })),
            })).status).toBe(200)
            const nullGet0 = await fetch(`${srv.baseUrl}/api/chat-content/NullMetaCasOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'nmc-1' },
            })
            expect(nullGet0.status).toBe(200)
            const nullMetaFp0 = nullGet0.headers.get('x-chat-server-meta-fp') || ''
            const decodedNull0 = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await nullGet0.arrayBuffer()))) as any
            const nullFp0 = prefixFingerprint(messageFingerprints(decodedNull0.message), 1)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/NullMetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'nmc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': nullFp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': nullFp0,
                    'x-chat-base-meta-fp': nullMetaFp0,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedNull0,
                    folderId: null,
                    modules: null,
                    message: [],
                })),
            })).status).toBe(200)
            const nullGet1 = await fetch(`${srv.baseUrl}/api/chat-content/NullMetaCasOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'nmc-1' },
            })
            expect(nullGet1.status).toBe(200)
            const nullMetaFp1 = nullGet1.headers.get('x-chat-server-meta-fp') || ''
            expect(nullMetaFp1).not.toBe(nullMetaFp0)
            const staleNullRes = await fetch(`${srv.baseUrl}/api/chat-content/NullMetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'nmc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': nullFp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': nullFp0,
                    'x-chat-base-meta-fp': nullMetaFp0,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedNull0,
                    message: [{ role: 'user', data: 'R_stale', chatId: 'ra-null' }],
                })),
            })
            expect(staleNullRes.status).toBe(409)
            expect((await staleNullRes.json()).code).toBe('CHAT_DELTA_BASE_MISMATCH')
            expect((await fetch(`${srv.baseUrl}/api/chat-content/NullMetaCasOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'nmc-1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': nullFp0,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': nullFp0,
                    'x-chat-base-meta-fp': nullMetaFp1,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...decodedNull0,
                    folderId: null,
                    modules: null,
                    message: [{ role: 'user', data: 'R_null', chatId: 'ra-null' }],
                })),
            })).status).toBe(200)
            const finalNullBody = utils.normalizeJSON(await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/chat-content/NullMetaCasOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'nmc-1' },
            })).arrayBuffer()))) as any
            expect(Object.prototype.hasOwnProperty.call(finalNullBody, 'folderId')).toBe(true)
            expect(finalNullBody.folderId).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(finalNullBody, 'modules')).toBe(true)
            expect(finalNullBody.modules).toBeNull()
            expect(finalNullBody.message?.map((m: any) => m.data)).toEqual(['nm0', 'R_null'])

            // Phase 19 Finding 6: MessagePack binary extension metadata produces exact shared x-chat-server-meta-fp across JS, Node and Rust.
            const binHttpChat = {
                id: 'bin-http',
                name: 'MC',
                note: '',
                localLore: [],
                customBytes: Uint8Array.of(0, 255),
                longBytes: Uint8Array.of(10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21),
                emptyBytes: new Uint8Array(0),
                folderId: null,
                message: [{ role: 'user', data: 'bin-body', chatId: 'b0' }],
            }
            expect(chatMetadataFingerprint(binHttpChat)).toBe('ea18ed17fb51c5a9')
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { 'risu-auth': srv.jwt, 'cookie': srv.cookie, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [{ chaId: 'BinMetaOwner', name: 'BM', chats: [binHttpChat] }],
                })),
            })).status).toBe(200)
            const binGet0 = await fetch(`${srv.baseUrl}/api/chat-content/BinMetaOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'bin-http' },
            })
            expect(binGet0.status).toBe(200)
            expect(binGet0.headers.get('x-chat-server-meta-fp')).toBe('ea18ed17fb51c5a9')
            const binMsgFp = prefixFingerprint(messageFingerprints(binHttpChat.message), 1)
            expect((await fetch(`${srv.baseUrl}/api/chat-content/BinMetaOwner/0`, {
                method: 'POST',
                headers: {
                    'risu-auth': srv.jwt,
                    'cookie': srv.cookie,
                    'x-chat-id': 'bin-http',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': binMsgFp,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': binMsgFp,
                    'x-chat-base-meta-fp': 'ea18ed17fb51c5a9',
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    ...binHttpChat,
                    message: [{ role: 'user', data: 'bin-reply', chatId: 'b1' }],
                })),
            })).status).toBe(200)
            const binGet1 = await fetch(`${srv.baseUrl}/api/chat-content/BinMetaOwner/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'bin-http' },
            })
            expect(binGet1.status).toBe(200)
            expect(binGet1.headers.get('x-chat-server-meta-fp')).toBe('ea18ed17fb51c5a9')
        } finally {
            await stopServer(proc)
            await new Promise((r) => upstream.close(r))
            fs.rmSync(tempDir, { recursive: true, force: true })
        }
    }, 60_000)

    it('backend hardening F-01, F-02, F-08, F-10 and W3 1D sidecar parity', async () => {
        const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pocketrisu-hardening-node-'))
        const port = await new Promise<number>((resolve, reject) => {
            const probe = net.createServer()
            probe.listen(0, '127.0.0.1', () => {
                const addr = probe.address()
                probe.close(() => resolve(typeof addr === 'object' && addr ? addr.port : 0))
            })
            probe.once('error', reject)
        })

        async function startServer(extraEnv: Record<string, string> = {}) {
            const proc: ChildProcess = spawn(process.execPath, [SERVER_PATH], {
                cwd: tempDir,
                env: {
                    ...process.env,
                    PORT: String(port),
                    NODE_ENV: 'test',
                    RISU_TUNNEL_DISABLED: 'true',
                    RISU_UPDATE_CHECK: 'false',
                    ...extraEnv,
                },
                stdio: ['ignore', 'pipe', 'pipe'],
            })
            let stderrBuf = ''
            proc.stderr?.on('data', (c: Buffer) => { stderrBuf += c.toString() })
            await new Promise<void>((resolve, reject) => {
                const t = setTimeout(() => reject(new Error(`Server boot timed out: ${stderrBuf}`)), 10_000)
                proc.stdout?.on('data', (c: Buffer) => {
                    if (c.toString().includes('server is running')) { clearTimeout(t); resolve() }
                })
                proc.once('exit', (code) => { clearTimeout(t); reject(new Error(`Exited ${code}: ${stderrBuf}`)) })
            })
            const secret = fs.readFileSync(path.join(tempDir, 'save', '__jwt_secret'), 'utf8').trim()
            const now = Math.floor(Date.now() / 1000)
            const h = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url')
            const p = Buffer.from(JSON.stringify({ iat: now, exp: now + 300 })).toString('base64url')
            const sig = crypto.createHmac('sha256', secret).update(`${h}.${p}`).digest('base64url')
            const jwt = `${h}.${p}.${sig}`
            const baseUrl = `http://127.0.0.1:${port}`
            const sess = await fetch(`${baseUrl}/api/session`, {
                method: 'POST',
                headers: { 'risu-auth': jwt, 'x-session-id': 'hardening-node' },
            })
            const cookie = (sess.headers.get('set-cookie') ?? '').match(/(risu-session=[^;]+)/)?.[1] ?? ''
            return { proc, baseUrl, jwt, cookie }
        }

        async function stopServer(proc: ChildProcess | null) {
            if (!proc) return
            proc.kill('SIGTERM')
            await new Promise<void>((resolve) => {
                const t = setTimeout(() => { try { proc.kill('SIGKILL') } catch {} resolve() }, 3000)
                proc.once('exit', () => { clearTimeout(t); resolve() })
            })
        }

        const dbKey = Buffer.from('database/database.bin', 'utf8').toString('hex')
        let proc: ChildProcess | null = null
        let dbConn: any = null
        try {
            // F-01 unit check on utils.cjs: truncated 7-byte header must NOT decode to integer 65 via &data[6..]
            const truncated7 = Buffer.from([0, 82, 73, 83, 85, 83, 65])
            await expect(utils.decodeRisuSave(truncated7)).rejects.toThrow()

            let srv = await startServer()
            proc = srv.proc
            const authHeaders = { 'risu-auth': srv.jwt, 'cookie': srv.cookie }

            const seedDb = {
                characters: [{
                    chaId: 'node-alice',
                    name: 'NodeAlice',
                    chats: [{
                        id: 'nc-1',
                        name: 'Chat 1',
                        message: [{ role: 'user', data: 'hi node', chatId: 'nm-1' }],
                    }],
                }],
                apiType: 'openai',
            }
            const write0Res = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(seedDb)),
            })
            expect(write0Res.status).toBe(200)
            const write0 = await write0Res.json() as any
            let etag0 = write0.etag as string

            // F-01 HTTP check: truncated blob and non-object root (integer 65 / array) must fail closed 500
            const badTruncRes = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': etag0, 'content-type': 'application/octet-stream' },
                body: truncated7,
            })
            expect(badTruncRes.status).toBe(500)
            const badScalarRes = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': etag0, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(65 as any)),
            })
            expect(badScalarRes.status).toBe(500)
            const badArrRes = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': etag0, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy([1, 2, 3] as any)),
            })
            expect(badArrRes.status).toBe(500)
            // F-01 Node msgpackr C1 / top-level bin checks: 0xc1 marker & Buffer roots must fail closed 500
            for (const badPayload of [
                Buffer.from([0xc1]),
                Buffer.from([0x00, 0x00, 0x52, 0x49, 0x53, 0x55, 0xc1]),
                Buffer.from([0x81, 0xa1, 0x61, 0xc1]),
                Buffer.from([0xc4, 0x03, 0x01, 0x02, 0x03]),
            ]) {
                const badC1Res = await fetch(`${srv.baseUrl}/api/write`, {
                    method: 'POST',
                    headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': etag0, 'content-type': 'application/octet-stream' },
                    body: badPayload,
                })
                expect(badC1Res.status).toBe(500)
            }
            const readAfterF01 = await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })).arrayBuffer())) as any
            expect(readAfterF01.characters?.[0]?.chaId).toBe('node-alice')

            // F-01 positive control: legal 0xc1 bytes inside uint8(193), float64, and Uint8Array payload decode cleanly
            const { Packr } = await import('msgpackr')
            const rawPackr = new Packr({ useRecords: false })
            const legalC1Db = {
                ...seedDb,
                legalNum: 193,
                legalFloat: 1.5000000000000002,
                legalBin: new Uint8Array([0xc1, 0x01, 0x02]),
            }
            const legalPacked = Buffer.from(rawPackr.pack(legalC1Db))
            const legalUnitDecoded = await utils.decodeRisuSave(legalPacked) as any
            expect(legalUnitDecoded.legalNum).toBe(193)
            expect(Array.from(legalUnitDecoded.legalBin)).toEqual([0xc1, 0x01, 0x02])

            const legalWriteRes = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': etag0, 'content-type': 'application/octet-stream' },
                body: legalPacked,
            })
            expect(legalWriteRes.status).toBe(200)
            const legalWrite = await legalWriteRes.json() as any
            const legalRead = await utils.decodeRisuSave(Buffer.from(await (await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })).arrayBuffer())) as any
            expect(legalRead.legalNum).toBe(193)
            expect(legalRead.legalFloat).toBe(1.5000000000000002)
            expect([legalRead.legalBin['0'], legalRead.legalBin['1'], legalRead.legalBin['2']]).toEqual([0xc1, 0x01, 0x02])
            const restoreSeedRes = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': legalWrite.etag, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(seedDb)),
            })
            expect(restoreSeedRes.status).toBe(200)
            const write0AfterLegal = await restoreSeedRes.json() as any
            write0.serverHash = write0AfterLegal.serverHash
            write0.etag = write0AfterLegal.etag
            etag0 = write0AfterLegal.etag as string

            // F-08: POST /api/patch failing inside applyPluginKvOps must return 500 and leave dbCache unmutated
            const sqlitePath = path.join(tempDir, 'save', 'risuai.db')
            dbConn = new BetterSqlite3(sqlitePath)
            dbConn.exec(`
                CREATE TRIGGER fail_plugin_kv_node BEFORE INSERT ON kv
                WHEN NEW.key LIKE 'plugin-storage/%'
                BEGIN SELECT RAISE(ABORT, 'injected node plugin kv fail'); END;
            `)
            const f08PatchRes = await fetch(`${srv.baseUrl}/api/patch`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'content-type': 'application/json' },
                body: JSON.stringify({
                    expectedHash: write0.serverHash,
                    patch: [
                        { op: 'replace', path: '/apiType', value: 'should-not-stick' },
                        { op: 'add', path: '/pluginCustomStorage/testPlugin', value: { k: 'v' } },
                    ],
                }),
            })
            expect(f08PatchRes.status).toBe(500)
            dbConn.exec('DROP TRIGGER fail_plugin_kv_node;')
            const readAfterF08Res = await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })
            expect(readAfterF08Res.headers.get('x-db-etag')).toBe(etag0)
            const readAfterF08 = await utils.decodeRisuSave(Buffer.from(await readAfterF08Res.arrayBuffer())) as any
            expect(readAfterF08.apiType).toBe('openai')

            // F-10: Post-commit createBackupAndRotate failure on POST /api/write still returns 200 with committed ETag
            dbConn.exec(`
                CREATE TRIGGER fail_backup_rot_node BEFORE INSERT ON kv
                WHEN NEW.key LIKE 'database/dbbackup-%'
                BEGIN SELECT RAISE(ABORT, 'injected node backup rot fail'); END;
            `)
            const writeF10Res = await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'x-if-match': etag0, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({ ...seedDb, apiType: 'anthropic' })),
            })
            expect(writeF10Res.status).toBe(200)
            const writeF10 = await writeF10Res.json() as any
            expect(writeF10.success).toBe(true)
            expect(writeF10.etag).toBeTruthy()
            expect(writeF10.etag).not.toBe(etag0)
            dbConn.exec('DROP TRIGGER fail_backup_rot_node;')
            const readAfterF10Res = await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': dbKey },
            })
            expect(readAfterF10Res.headers.get('x-db-etag')).toBe(writeF10.etag)

            // F-02: Concurrent purge-orphans / auto-sweep / wal-checkpoint / archive / manifest-patch return 409 during backup import
            const buildBackupEntry = (name: string, payload: Buffer) => {
                const nameBuf = Buffer.from(name, 'utf8')
                const hdr = Buffer.allocUnsafe(4 + nameBuf.length + 4)
                hdr.writeUInt32LE(nameBuf.length, 0)
                nameBuf.copy(hdr, 4)
                hdr.writeUInt32LE(payload.length, 4 + nameBuf.length)
                return Buffer.concat([hdr, payload])
            }
            const impDbBuf = Buffer.from(utils.encodeRisuSaveLegacy({
                characters: [{
                    chaId: 'imp-char',
                    name: 'Imp',
                    image: 'assets/imp_0.png',
                    chats: [{ id: 'imp-c1', name: 'ImpChat', message: [{ role: 'user', data: 'imp', chatId: 'im-1' }] }],
                }],
            }))
            let releaseImport!: () => void
            const importHold = new Promise<void>((r) => { releaseImport = r })
            const importStream = new ReadableStream<Uint8Array>({
                async start(controller) {
                    controller.enqueue(buildBackupEntry('imp_0.png', Buffer.from('PNG_BYTES')))
                    await importHold
                    controller.enqueue(buildBackupEntry('database.risudat', impDbBuf))
                    controller.close()
                },
            })
            const importPromise = fetch(`${srv.baseUrl}/api/backup/import`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/octet-stream' },
                body: importStream as any,
                // @ts-expect-error node undici duplex
                duplex: 'half',
            })
            // Wait briefly for server to enter import_in_progress
            let saw409 = false
            for (let attempt = 0; attempt < 40; attempt++) {
                const pRes = await fetch(`${srv.baseUrl}/api/db/assets/purge-orphans`, {
                    method: 'POST',
                    headers: authHeaders,
                })
                if (pRes.status === 409) {
                    saw409 = true
                    break
                }
                await sleep(25)
            }
            expect(saw409).toBe(true)
            expect((await fetch(`${srv.baseUrl}/api/db/assets/auto-sweep`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: JSON.stringify({ assets: true }),
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/db/wal-checkpoint`, {
                method: 'POST',
                headers: authHeaders,
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/characters/node-alice/archive`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: '{}',
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/characters/archive-batch`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: JSON.stringify({ chaIds: ['node-alice'] }),
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/characters/node-alice/activate`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: '{}',
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/characters/node-alice/archive`, {
                method: 'DELETE',
                headers: authHeaders,
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/db/archive/purge-orphans`, {
                method: 'POST',
                headers: authHeaders,
            })).status).toBe(409)
            expect((await fetch(`${srv.baseUrl}/api/asset-manifests/owner/character/node-alice`, {
                method: 'PATCH',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: JSON.stringify({ operations: [] }),
            })).status).toBe(409)
            releaseImport()
            const importRes = await importPromise
            expect(importRes.status).toBe(200)
            // Verify imported asset survived!
            const impAssetRes = await fetch(`${srv.baseUrl}/api/read`, {
                headers: { 'risu-auth': srv.jwt, 'file-path': Buffer.from('assets/imp_0.png', 'utf8').toString('hex') },
            })
            expect(impAssetRes.status).toBe(200)
            expect(Buffer.from(await impAssetRes.arrayBuffer()).toString('utf8')).toBe('PNG_BYTES')

            // W3 1D: Cold-storage non-caching + carryPendingActivations invalidation + single-pass delta hashing
            const coldUuid = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee'
            const coldMsgs = [
                { role: 'user', data: 'node-cold-0', chatId: 'ncm-0' },
                { role: 'char', data: 'node-cold-1', chatId: 'ncm-1' },
            ]
            dbConn.prepare('INSERT OR REPLACE INTO kv (key, value, updated_at) VALUES (?, ?, ?)').run(
                `coldstorage/${coldUuid}`,
                zlib.gzipSync(Buffer.from(JSON.stringify({ message: coldMsgs }), 'utf8')),
                Date.now(),
            )
            const COLD_HDR = '\uEF01COLDSTORAGE\uEF01'
            const sidecarDb = {
                characters: [
                    {
                        chaId: 'SidecarCold',
                        name: 'SCold',
                        chats: [{
                            id: 'sc-cold-1',
                            name: 'SColdChat',
                            message: [{ role: 'char', data: `${COLD_HDR}${coldUuid}` }],
                        }],
                    },
                    {
                        chaId: 'SidecarAct',
                        name: 'SAct',
                        chats: [{
                            id: 'sa-c1',
                            name: 'SActChat',
                            message: [{ role: 'user', data: 'act-msg-0', chatId: 'am-0' }],
                        }],
                    },
                ],
            }
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy(sidecarDb)),
            })).status).toBe(200)

            // Cold-storage GET delta & POST delta
            const coldFps = messageFingerprints(coldMsgs)
            const coldFp1 = prefixFingerprint(coldFps, 1)
            const coldFp2 = prefixFingerprint(coldFps, 2)
            const coldGet = await fetch(`${srv.baseUrl}/api/chat-content/SidecarCold/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'sc-cold-1', 'x-chat-base-count': '1', 'x-chat-base-fp': coldFp1 },
            })
            expect(coldGet.status).toBe(200)
            expect(coldGet.headers.get('x-chat-delta-base')).toBe('1')
            expect(coldGet.headers.get('x-chat-server-fp')).toBe(coldFp2)
            const coldMetaFp = coldGet.headers.get('x-chat-server-meta-fp')!
            const coldDeltaBody = await utils.decodeRisuSave(Buffer.from(await coldGet.arrayBuffer())) as any
            expect(coldDeltaBody.message?.map((m: any) => m.data)).toEqual(['node-cold-1'])

            expect((await fetch(`${srv.baseUrl}/api/chat-content/SidecarCold/0`, {
                method: 'POST',
                headers: {
                    ...authHeaders,
                    'x-chat-id': 'sc-cold-1',
                    'x-chat-base-count': '2',
                    'x-chat-base-fp': coldFp2,
                    'x-chat-base-total-count': '2',
                    'x-chat-base-total-fp': coldFp2,
                    'x-chat-base-meta-fp': coldMetaFp,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    id: 'sc-cold-1',
                    name: 'SColdChat',
                    message: [{ role: 'user', data: 'node-cold-2', chatId: 'ncm-2' }],
                })),
            })).status).toBe(200)

            const coldFps3 = messageFingerprints([...coldMsgs, { role: 'user', data: 'node-cold-2', chatId: 'ncm-2' }])
            const coldFp3 = prefixFingerprint(coldFps3, 3)
            const coldGet2 = await fetch(`${srv.baseUrl}/api/chat-content/SidecarCold/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'sc-cold-1', 'x-chat-base-count': '2', 'x-chat-base-fp': coldFp2 },
            })
            expect(coldGet2.status).toBe(200)
            expect(coldGet2.headers.get('x-chat-delta-base')).toBe('2')
            expect(coldGet2.headers.get('x-chat-server-fp')).toBe(coldFp3)
            const coldDeltaBody2 = await utils.decodeRisuSave(Buffer.from(await coldGet2.arrayBuffer())) as any
            expect(coldDeltaBody2.message?.map((m: any) => m.data)).toEqual(['node-cold-2'])

            // Exercise carryPendingActivations (server.cjs:1275) invalidation path:
            // Archive SidecarAct -> write archived stub -> activate -> write unrelated DB (triggers initChatStore + carryPendingActivations) -> delta GET/POST
            const archRes = await fetch(`${srv.baseUrl}/api/characters/SidecarAct/archive`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: '{}',
            })
            expect(archRes.status).toBe(200)
            const archJson = await archRes.json() as any
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [sidecarDb.characters[0]],
                    nodeOnlyArchivedCharacters: [archJson.stub],
                })),
            })).status).toBe(200)
            const actRes = await fetch(`${srv.baseUrl}/api/characters/SidecarAct/activate`, {
                method: 'POST',
                headers: { ...authHeaders, 'content-type': 'application/json' },
                body: JSON.stringify({ archivedAt: archJson.stub.archivedAt }),
            })
            expect(actRes.status).toBe(200)
            // Warm sidecar for SidecarAct before triggering carryPendingActivations
            const actGet0 = await fetch(`${srv.baseUrl}/api/chat-content/SidecarAct/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'sa-c1' },
            })
            expect(actGet0.status).toBe(200)
            const actFp1 = actGet0.headers.get('x-chat-server-fp')!
            const actMetaFp = actGet0.headers.get('x-chat-server-meta-fp')!
            // Trigger initChatStore + carryPendingActivations via an unrelated /api/write while SidecarAct is still pending activation
            expect((await fetch(`${srv.baseUrl}/api/write`, {
                method: 'POST',
                headers: { ...authHeaders, 'file-path': dbKey, 'content-type': 'application/octet-stream' },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    characters: [sidecarDb.characters[0]],
                    nodeOnlyArchivedCharacters: [archJson.stub],
                    apiType: 'gemini',
                })),
            })).status).toBe(200)
            // Delta POST & GET on SidecarAct after carryPendingActivations must still verify and splice cleanly
            expect((await fetch(`${srv.baseUrl}/api/chat-content/SidecarAct/0`, {
                method: 'POST',
                headers: {
                    ...authHeaders,
                    'x-chat-id': 'sa-c1',
                    'x-chat-base-count': '1',
                    'x-chat-base-fp': actFp1,
                    'x-chat-base-total-count': '1',
                    'x-chat-base-total-fp': actFp1,
                    'x-chat-base-meta-fp': actMetaFp,
                    'content-type': 'application/octet-stream',
                },
                body: Buffer.from(utils.encodeRisuSaveLegacy({
                    id: 'sa-c1',
                    name: 'SActChat',
                    message: [{ role: 'char', data: 'act-msg-1', chatId: 'am-1' }],
                })),
            })).status).toBe(200)
            const actGet1 = await fetch(`${srv.baseUrl}/api/chat-content/SidecarAct/0`, {
                headers: { 'risu-auth': srv.jwt, 'x-chat-id': 'sa-c1', 'x-chat-base-count': '1', 'x-chat-base-fp': actFp1 },
            })
            expect(actGet1.status).toBe(200)
            expect(actGet1.headers.get('x-chat-delta-base')).toBe('1')
            const actDeltaBody = await utils.decodeRisuSave(Buffer.from(await actGet1.arrayBuffer())) as any
            expect(actDeltaBody.message?.map((m: any) => m.data)).toEqual(['act-msg-1'])

            dbConn.close()
            dbConn = null
        } finally {
            try { dbConn?.close() } catch {}
            await stopServer(proc)
            try { fs.rmSync(tempDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 }) } catch {}
        }
    }, 60_000)
})
