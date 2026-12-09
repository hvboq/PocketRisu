import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const utils = require('./utils.cjs') as {
    normalizeForwardHeaders: (input: unknown) => Record<string, string>
}

const HERE = path.dirname(fileURLToPath(import.meta.url))
const SERVER_PATH = path.join(HERE, 'server.cjs')

let tmpDir: string
let base: string
let child: ChildProcessWithoutNullStreams
let upstream: http.Server
let upstreamBase: string
let lastUpstreamHeaders: http.IncomingHttpHeaders = {}
let stalledUpstreamClosed = false
let stdout = ''
let stderr = ''

function reservePort(): Promise<number> {
    return new Promise((resolve, reject) => {
        const server = net.createServer()
        server.once('error', reject)
        server.listen(0, '127.0.0.1', () => {
            const nextPort = (server.address() as net.AddressInfo).port
            server.close(() => resolve(nextPort))
        })
    })
}

async function waitForServer() {
    const deadline = Date.now() + 10_000
    while (Date.now() < deadline) {
        if (child.exitCode !== null) {
            throw new Error(`server exited early\nstdout:\n${stdout}\nstderr:\n${stderr}`)
        }
        try {
            const res = await fetch(`${base}/api/test_auth`)
            if (res.ok) return
        } catch {
            // not ready yet
        }
        await new Promise((resolve) => setTimeout(resolve, 100))
    }
    throw new Error(`server did not start\nstdout:\n${stdout}\nstderr:\n${stderr}`)
}

async function stopServer() {
    if (!child || child.exitCode !== null) return
    const exited = new Promise<void>((resolve) => child.once('exit', () => resolve()))
    child.kill('SIGTERM')
    await Promise.race([
        exited,
        new Promise<void>((resolve) => setTimeout(resolve, 3000)),
    ])
    if (child.exitCode === null) child.kill('SIGKILL')
}

beforeAll(async () => {
    upstream = http.createServer((req, res) => {
        lastUpstreamHeaders = req.headers
        if (req.url === '/no-content') {
            res.writeHead(204)
            res.end()
            return
        }
        if (req.url === '/stalled-stream') {
            res.once('close', () => { stalledUpstreamClosed = true })
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            res.write('data: first\n\n')
            return
        }
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ ok: true, headers: req.headers }))
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    upstreamBase = `http://127.0.0.1:${(upstream.address() as net.AddressInfo).port}`

    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'proxy-auth-test-'))
    const port = await reservePort()
    base = `http://127.0.0.1:${port}`
    child = spawn(process.execPath, [SERVER_PATH], {
        cwd: tmpDir,
        env: {
            ...process.env,
            PORT: String(port),
            RISU_TUNNEL_DISABLED: 'true',
            RISU_UPDATE_CHECK: 'false',
            POCKETRISU_BACKUP_INTERVAL_MS: String(60 * 60 * 1000),
        },
    })
    child.stdout.on('data', (chunk) => { stdout += String(chunk) })
    child.stderr.on('data', (chunk) => { stderr += String(chunk) })
    await waitForServer()
}, 30_000)

beforeEach(() => {
    lastUpstreamHeaders = {}
})

afterAll(async () => {
    await stopServer()
    await new Promise<void>((resolve) => upstream.close(() => resolve()))
    fs.rmSync(tmpDir, { recursive: true, force: true })
})

describe('normalizeForwardHeaders', () => {
    it('strips control and hop-by-hop headers case-insensitively while preserving custom headers', () => {
        const cleaned = utils.normalizeForwardHeaders({
            'Risu-Auth': 'secret-jwt',
            'Risu-Url': 'https://example.com',
            'Risu-Header': '{}',
            'RISU-TIMEOUT-MS': '5000',
            Host: '127.0.0.1:6001',
            Connection: 'keep-alive',
            'Content-Length': '99',
            'Transfer-Encoding': 'chunked',
            Authorization: 'Bearer upstream-key',
            'X-Custom-Header': 'kept',
        })
        expect(cleaned).toEqual({
            Authorization: 'Bearer upstream-key',
            'X-Custom-Header': 'kept',
        })
    })
})

describe('auth, proxy, and backup import validation', () => {
    const pwHash = crypto.createHash('sha256').update('test-pw').digest('hex')
    let token: string | null = null

    async function ensureToken(): Promise<string> {
        if (token) return token
        const authRes = await fetch(`${base}/api/test_auth`)
        const authState = await authRes.json() as { status: string }
        if (authState.status === 'unset') {
            await fetch(`${base}/api/set_password`, {
                method: 'POST',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify({ password: pwHash }),
            })
        }
        const loginRes = await fetch(`${base}/api/login`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: pwHash }),
        })
        const data = await loginRes.json() as { token: string }
        token = data.token
        return token
    }

    it('rejects non-string/empty passwords on /api/set_password and non-string on /api/login', async () => {
        for (const badBody of [{}, { password: '' }, { password: '   ' }, { password: 12345 }]) {
            const badSet = await fetch(`${base}/api/set_password`, {
                method: 'POST',
                headers: { 'content-type': 'application/json' },
                body: JSON.stringify(badBody),
            })
            expect(badSet.status).toBe(400)
        }

        const okSet = await fetch(`${base}/api/set_password`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: pwHash }),
        })
        expect(okSet.status).toBe(200)

        const badLogin = await fetch(`${base}/api/login`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: 12345 }),
        })
        expect(badLogin.status).toBe(400)

        const okLogin = await fetch(`${base}/api/login`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: pwHash }),
        })
        expect(okLogin.status).toBe(200)
        const loginData = await okLogin.json() as { token: string }
        expect(typeof loginData.token).toBe('string')
        token = loginData.token
    })

    it('handles 204 null-body responses on /proxy2 without crashing and strips fallback credentials', async () => {
        const authToken = await ensureToken()
        const res204Get = await fetch(`${base}/proxy2`, {
            method: 'GET',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/no-content`),
                'risu-header': encodeURIComponent(JSON.stringify({ 'x-test': '1' })),
            },
        })
        expect(res204Get.status).toBe(204)

        const res204Post = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/no-content`),
                'risu-header': encodeURIComponent(JSON.stringify({ 'content-type': 'application/json' })),
            },
            body: '{}',
        })
        expect(res204Post.status).toBe(204)

        // When risu-header is absent, ambient cookie/risu-auth/origin/x-session-id must NOT reach upstream
        const fallbackRes = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/echo`),
                cookie: 'risu-session=host-secret',
                'x-session-id': 'sess-1',
                'x-user-active': '1',
                origin: base,
                referer: `${base}/chat`,
                'x-custom': 'allowed',
            },
            body: '{}',
        })
        expect(fallbackRes.status).toBe(200)
        expect(lastUpstreamHeaders.cookie).toBeUndefined()
        expect(lastUpstreamHeaders['risu-auth']).toBeUndefined()
        expect(lastUpstreamHeaders['x-session-id']).toBeUndefined()
        expect(lastUpstreamHeaders['x-user-active']).toBeUndefined()
        expect(lastUpstreamHeaders.origin).toBeUndefined()
        expect(lastUpstreamHeaders.referer).toBeUndefined()
        expect(lastUpstreamHeaders['x-custom']).toBe('allowed')

        // Malformed risu-header JSON returns 400 cleanly
        const badHeaderRes = await fetch(`${base}/proxy2`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'risu-url': encodeURIComponent(`${upstreamBase}/echo`),
                'risu-header': '%7Bnot-json',
            },
            body: '{}',
        })
        expect(badHeaderRes.status).toBe(400)

        // Malformed risu-url encoding and unsupported URL schemes return 400 cleanly
        for (const method of ['GET', 'POST'] as const) {
            for (const badTarget of ['%ZZinvalid', 'file:///etc/passwd']) {
                const badUrlRes = await fetch(`${base}/proxy2`, {
                    method,
                    headers: {
                        'risu-auth': authToken,
                        'risu-url': badTarget,
                    },
                    ...(method === 'POST' ? { body: '{}' } : {}),
                })
                expect(badUrlRes.status).toBe(400)
            }
        }
    })

    it('DELETE closes the upstream socket of a stalled proxy stream after headers', async () => {
        const authToken = await ensureToken()
        const res = await fetch(`${base}/proxy-stream-jobs`, {
            method: 'POST',
            headers: { 'risu-auth': authToken, 'content-type': 'application/json' },
            body: JSON.stringify({ url: `${upstreamBase}/stalled-stream`, timeoutMs: 12_000 }),
        })
        expect(res.status).toBe(200)
        const { jobId } = await res.json() as { jobId: string }
        const jobPath = `/proxy-stream-jobs/${encodeURIComponent(jobId)}`
        const ws = new WebSocket(`${base.replace('http:', 'ws:')}${jobPath}/ws?risu-auth=${encodeURIComponent(authToken)}`)
        try {
            let upstreamStatus: number | undefined
            ws.addEventListener('message', ({ data }) => {
                const event = JSON.parse(data)
                if (event.type === 'upstream_headers') upstreamStatus = event.status
            })
            await vi.waitFor(() => expect(upstreamStatus).toBe(200), { timeout: 2000 })
            expect(stalledUpstreamClosed).toBe(false)

            const cancelled = await fetch(`${base}${jobPath}`, { method: 'DELETE', headers: { 'risu-auth': authToken } })
            expect(cancelled.status).toBe(200)
            expect(await cancelled.json()).toEqual({ success: true })
            await vi.waitFor(() => expect(stalledUpstreamClosed).toBe(true), { timeout: 2000 })
        } finally {
            ws.close()
        }
    })

    it('rejects stale translation cache writes without changing the stored edit', async () => {
        const authToken = await ensureToken()
        const key = Buffer.from('cache/llm-translate/conditional-write.json').toString('hex')
        const headers = { 'risu-auth': authToken, 'file-path': key }
        const read = () => fetch(`${base}/api/read`, { headers })
        const write = (body: string, version?: string) => fetch(`${base}/api/write`, {
            method: 'POST',
            headers: {
                ...headers,
                'content-type': 'application/octet-stream',
                ...(version ? { 'x-if-match': version } : {}),
            },
            body,
        })

        const empty = await read()
        expect(empty.headers.get('x-kv-etag')).toBe('missing')
        expect(await empty.text()).toBe('')
        expect((await write('original', 'missing')).status).toBe(200)
        const original = await read()
        const version = original.headers.get('x-kv-etag')
        expect(version).toMatch(/^[0-9a-f]{32}$/)
        expect(original.headers.has('x-db-etag')).toBe(false)
        expect(await original.text()).toBe('original')

        expect((await write('manual edit')).status).toBe(200)
        const stale = await write('late translation', version!)
        expect(stale.status).toBe(409)
        expect(await stale.json()).toMatchObject({ code: 'KV_ETAG_MISMATCH' })
        const edited = await read()
        expect(await edited.text()).toBe('manual edit')
        const editedVersion = edited.headers.get('x-kv-etag')!
        const concurrent = await Promise.all([write('first', editedVersion), write('second', editedVersion)])
        expect(concurrent.map(response => response.status).sort()).toEqual([200, 409])
        expect(await (await read()).text()).toBe(concurrent[0].ok ? 'first' : 'second')
    })

    it('rejects oversized nameLen early during /api/backup/import without buffering', async () => {
        const authToken = await ensureToken()
        const fakeZip = Buffer.from('PK\x03\x04\x14\x00\x00\x00\x00\x00zip-payload-ignored')
        const importRes = await fetch(`${base}/api/backup/import`, {
            method: 'POST',
            headers: {
                'risu-auth': authToken,
                'content-type': 'application/x-risu-backup',
                'x-session-id': 'proxy-auth-test-session',
                'x-user-active': '1',
            },
            body: fakeZip,
        })
        expect(importRes.ok).toBe(false)
        const text = await importRes.text()
        expect(text).toContain('Invalid backup entry name length')
    })
})
