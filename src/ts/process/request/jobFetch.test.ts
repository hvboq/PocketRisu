import { afterEach, describe, expect, test, vi } from 'vitest'
import {
    cancelModelJob, isNoRetryJobError, makeJobFetch,
    ModelJobBusyError, ModelJobConnectionLostError, ModelJobIncompleteJournalError, type JobFetchOptions,
} from './jobFetch'
import { ModelPresetAdapterError, normalizeFetchError } from 'src/ts/preset/adapter/error'
import { MODEL_JOB_ID_HEADER } from 'src/ts/preset/adapter/sse'

vi.mock('src/ts/globalApi.svelte', () => ({
    forageStorage: { createAuth: async () => 'test-auth' },
}))

// --- harness ----------------------------------------------------------------
//
// makeJobFetch talks to exactly four server endpoints plus a fallback fetch.
// The harness stubs global fetch with a tiny in-memory server so each test
// declares only the behavior it cares about (creation outcome, stream bytes,
// final job status).

function streamOf(...chunks: (string | Uint8Array)[]): ReadableStream<Uint8Array> {
    const enc = new TextEncoder()
    return new ReadableStream({
        start(c) {
            for (const chunk of chunks) c.enqueue(typeof chunk === 'string' ? enc.encode(chunk) : chunk)
            c.close()
        },
    })
}

type JobStatus = { status: string, error?: string, bytes?: number }

interface ServerBehavior {
    create?: { status: number, body?: unknown }
    createReject?: Error
    streamChunks?: string[]
    /** Per-attach chunk sets: successive GET /stream calls consume successive
     *  entries (the last repeats) — for reconnect tests. Overrides streamChunks. */
    streamChunksQueue?: (string | Uint8Array)[][]
    /** Defaults to a healthy stream (content-type + upstream-status 200). */
    streamHeaders?: Record<string, string>
    /** Body of the never-closing kind for abort tests. */
    streamNeverEnds?: boolean
    cancelStatus?: number
    /** Reject this many GET /stream fetches (network-level) before serving.
     *  Infinity = reject every attach — for retry-exhaustion tests. */
    streamRejectTimes?: number
    /** HTTP status of the GET /stream response itself (default 200). */
    streamHttpStatus?: number
    /** Answer this many GET /stream fetches with a middlebox 504 (no
     *  x-model-job-* headers) before serving — for gateway-timeout tests. */
    streamIntermediaryTimes?: number
    /** Response for GET /api/model-jobs?generationId=...&chatId=... */
    lookupByGeneration?: { status: number, body?: unknown }
    /** Response for POST /api/model-jobs/cancel */
    cancelByGenerationStatus?: number
    /** GET /api/model-jobs/:id after the stream ends. */
    job?: JobStatus
    /** Successive GET /api/model-jobs/:id responses (last repeats). Overrides job. */
    jobQueue?: JobStatus[]
    jobReject?: Error
}

function setupServer(behavior: ServerBehavior) {
    const calls: { url: string, init?: RequestInit }[] = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const url = String(input)
        calls.push({ url, init })
        const method = init?.method ?? 'GET'
        if (url === '/api/model-jobs' && method === 'POST') {
            if (behavior.createReject) throw behavior.createReject
            const c = behavior.create ?? { status: 200, body: { jobId: 'job-1' } }
            return new Response(JSON.stringify(c.body ?? {}), { status: c.status })
        }
        if (url === '/api/model-jobs/job-1/stream') {
            if (behavior.streamRejectTimes && behavior.streamRejectTimes > 0) {
                behavior.streamRejectTimes -= 1
                throw new TypeError('Failed to fetch')
            }
            if (behavior.streamIntermediaryTimes && behavior.streamIntermediaryTimes > 0) {
                behavior.streamIntermediaryTimes -= 1
                // A reverse proxy's own error page: no x-model-job-* headers.
                return new Response('<html>504 Gateway Time-out</html>', { status: 504, headers: { 'content-type': 'text/html' } })
            }
            const headers = behavior.streamHeaders ?? {
                'content-type': 'text/event-stream',
                'x-model-job-id': 'job-1',
                'x-model-job-upstream-status': '200',
            }
            let chunks: (string | Uint8Array)[] = behavior.streamChunks ?? []
            if (behavior.streamChunksQueue) {
                chunks = behavior.streamChunksQueue.length > 1
                    ? behavior.streamChunksQueue.shift()!
                    : behavior.streamChunksQueue[0] ?? []
            }
            const body = behavior.streamNeverEnds
                ? new ReadableStream<Uint8Array>({ start() { /* never closes */ } })
                : streamOf(...chunks)
            return new Response(body, { status: behavior.streamHttpStatus ?? 200, headers })
        }
        if (url === '/api/model-jobs/cancel' && method === 'POST') {
            return new Response(JSON.stringify({ success: true, aborted: 1, abortedIds: ['job-1'] }), {
                status: behavior.cancelByGenerationStatus ?? 200,
            })
        }
        if (url.startsWith('/api/model-jobs?generationId=') && method === 'GET') {
            const lookup = behavior.lookupByGeneration ?? { status: 200, body: { jobs: [] } }
            return new Response(JSON.stringify(lookup.body ?? {}), { status: lookup.status })
        }
        if (url === '/api/model-jobs/job-1/cancel' && method === 'POST') {
            return new Response('{"aborted":true}', { status: behavior.cancelStatus ?? 200 })
        }
        if (url === '/api/model-jobs/job-1' && method === 'DELETE') {
            return new Response('{"success":true}', { status: 200 })
        }
        if (url === '/api/model-jobs/job-1' && method === 'GET') {
            if (behavior.jobReject) throw behavior.jobReject
            let job = behavior.job ?? { status: 'done' }
            if (behavior.jobQueue && behavior.jobQueue.length > 0) {
                job = behavior.jobQueue.length > 1 ? behavior.jobQueue.shift()! : behavior.jobQueue[0]
            }
            return new Response(JSON.stringify(job), { status: 200 })
        }
        if (url === '/api/model-jobs/job-1/claim' && method === 'POST') {
            return new Response('{"success":true}', { status: 200 })
        }
        throw new Error(`unexpected fetch: ${method} ${url}`)
    })
    vi.stubGlobal('fetch', fetchMock)
    return { calls, fetchMock }
}

function makeOpts(overrides: Partial<JobFetchOptions> = {}): JobFetchOptions {
    return {
        realChatId: 'chat-1',
        generationId: 'gen-1',
        adapterKind: 'openai-compatible',
        model: 'provider/model-id',
        modelLabel: 'My Preset',
        inputTokens: 1234,
        outputTokens: 512,
        maxContext: 32768,
        streaming: true,
        timeoutMs: 60_000,
        fallbackFetch: vi.fn(async () => new Response('fallback')) as unknown as typeof fetch,
        ...overrides,
    }
}

function callsFor(calls: { url: string, init?: RequestInit }[], url: string, method = 'GET') {
    return calls.filter((c) => c.url === url && (c.init?.method ?? 'GET') === method)
}

// Drain the response the way the streaming adapters do (body reader), so
// stream errors surface with their original class. (happy-dom's text()/json()
// wrap stream errors in a DOMException, unlike real browsers.)
async function drain(res: Response): Promise<string> {
    const reader = res.body!.getReader()
    const dec = new TextDecoder()
    let out = ''
    while (true) {
        const { done, value } = await reader.read()
        if (done) return out
        out += dec.decode(value, { stream: true })
    }
}

afterEach(() => {
    vi.unstubAllGlobals()
})

// --- tests ------------------------------------------------------------------

describe('makeJobFetch', () => {
    test.each([true, false])('waits for the recovery target save before starting a job (saved: %s)', async (saved) => {
        const { calls } = setupServer({ job: { status: 'done' } })
        let finishSave!: (saved: boolean) => void
        const saveChatBeforeStart = () => new Promise<boolean>(resolve => { finishSave = resolve })
        const request = makeJobFetch(makeOpts({ saveChatBeforeStart }))('https://provider.example/v1/chat', { method: 'POST' })

        expect(calls).toEqual([])
        finishSave(saved)
        const response = await request
        expect(response.status).toBe(saved ? 200 : 503)
        expect(callsFor(calls, '/api/model-jobs', 'POST')).toHaveLength(saved ? 1 : 0)
        await response.text()
    })

    test('streams journal bytes through and claims after a clean done', async () => {
        const { calls } = setupServer({ streamChunks: ['hel', 'lo ', 'world'], job: { status: 'done' } })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST',
            headers: { authorization: 'Bearer sk-x' },
            body: '{"model":"m"}',
        })
        expect(res.status).toBe(200)
        expect(res.headers.get('content-type')).toBe('text/event-stream')
        expect(await res.text()).toBe('hello world')

        // Job creation carried the request + job metadata and the app auth header.
        const [create] = callsFor(calls, '/api/model-jobs', 'POST')
        expect((create.init?.headers as Record<string, string>)['risu-auth']).toBe('test-auth')
        expect(JSON.parse(create.init?.body as string)).toMatchObject({
            targetUrl: 'https://provider.example/v1/chat',
            method: 'POST',
            headers: { authorization: 'Bearer sk-x' },
            body: '{"model":"m"}',
            chatId: 'chat-1',
            generationId: 'gen-1',
            adapterKind: 'openai-compatible',
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
            streaming: true,
            timeoutMs: 60_000,
        })
        // Claim is fire-and-forget after the verified-done close.
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('mirrors the upstream status onto the returned Response', async () => {
        setupServer({
            streamChunks: ['{"error":"rate limited"}'],
            streamHeaders: { 'content-type': 'application/json', 'x-model-job-upstream-status': '429' },
            job: { status: 'done' },
        })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(res.status).toBe(429)
        expect(res.headers.get('content-type')).toBe('application/json')
        expect(await res.json()).toEqual({ error: 'rate limited' })
    })

    test('missing upstream-status header throws TypeError like a network failure', async () => {
        setupServer({ streamHeaders: { 'content-type': 'text/plain' } })
        await expect(makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(TypeError)
    })

    test('initial stream attach retries a rejected fetch and then delivers (send-then-background resume)', async () => {
        // The tab froze right after job creation; on resume the in-flight
        // attach rejects while the radio is still down. The retry must attach
        // once the network is back — the job kept running server-side.
        const { calls } = setupServer({
            streamRejectTimes: 2,
            streamChunks: ['hello world'],
            job: { status: 'done' },
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await res.text()).toBe('hello world')
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(3)
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('initial stream attach exhaustion throws ModelJobConnectionLostError, never the raw TypeError or fallback', async () => {
        const opts = makeOpts({ reconnectBaseDelayMs: 1 })
        setupServer({ streamRejectTimes: Infinity })
        await expect(makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(ModelJobConnectionLostError)
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })

    test('an HTTP error from the stream endpoint is definitive — no attach retry', async () => {
        // Only network-level rejections retry; a served response (even an
        // error) is the server's answer and takes the existing path unchanged.
        const { calls } = setupServer({ streamHttpStatus: 500 })
        await expect(makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow(TypeError)
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(1)
    })

    test('abort during initial attach retry surfaces the abort', async () => {
        setupServer({ streamRejectTimes: Infinity })
        const controller = new AbortController()
        const pending = makeJobFetch(makeOpts({ reconnectBaseDelayMs: 50 }))('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: controller.signal,
        })
        setTimeout(() => controller.abort(), 5)
        await expect(pending).rejects.toMatchObject({ name: 'AbortError' })
    })

    test('reattaches after a dropped tail and resumes without duplicating bytes', async () => {
        const { calls } = setupServer({
            // First attach delivers a prefix then the connection "drops"; the
            // reattach replays the journal from byte 0 with more appended.
            streamChunksQueue: [['hel'], ['hello world']],
            jobQueue: [{ status: 'running' }, { status: 'done' }],
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(await res.text()).toBe('hello world') // replayed prefix skipped, not duplicated
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(2)
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('replays a short stream from a completed job before claiming it', async () => {
        const reply = 'hello 🙂 world'
        const bytes = new TextEncoder().encode(reply)
        const { calls } = setupServer({
            // The first stream ends inside the emoji, and the replay uses different chunk boundaries.
            streamChunksQueue: [[bytes.subarray(0, 8)], [bytes.subarray(0, 3), bytes.subarray(3)]],
            job: { status: 'done', bytes: bytes.length },
        })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        expect(res.headers.get(MODEL_JOB_ID_HEADER)).toBe('job-1')
        expect(await drain(res)).toBe(reply)
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(2)
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test.each([
        { bytes: 15, attaches: 4 },
        { bytes: 2, attaches: 1 },
    ])('does not claim a completed job when its declared $bytes bytes cannot match the stream', async ({ bytes, attaches }) => {
        const { calls } = setupServer({ streamChunks: ['partial'], job: { status: 'done', bytes } })
        const opts = makeOpts({ reconnectBaseDelayMs: 1 })
        const res = await makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow(ModelJobIncompleteJournalError)
        expect(isNoRetryJobError(new ModelJobIncompleteJournalError())).toBe(true)
        expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(attaches)
        expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(0)
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })

    test('reattach cycles without progress eventually error the body (끊김 ≠ 완료), no claim', async () => {
        // Server accepts every reattach but the job never progresses nor
        // finishes — the no-progress cap must break the loop.
        const { calls } = setupServer({ streamChunks: ['partial tex'], job: { status: 'running' } })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow(ModelJobConnectionLostError)
        expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(0)
    })

    test('unreachable status check after stream end also counts as connection lost', async () => {
        setupServer({ streamChunks: ['partial'], jobReject: new TypeError('network down') })
        const res = await makeJobFetch(makeOpts({ reconnectBaseDelayMs: 1 }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        // Asserted by type, not text: the message is localized (language.errors).
        await expect(drain(res)).rejects.toThrow(ModelJobConnectionLostError)
    })

    test('aux jobs forward kind and their own unique key', async () => {
        const { calls } = setupServer({ streamChunks: ['{"ok":true}'], job: { status: 'done' } })
        await makeJobFetch(makeOpts({ jobKind: 'aux', realChatId: 'aux-gen-9' }))('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        const [create] = callsFor(calls, '/api/model-jobs', 'POST')
        expect(JSON.parse(create.init?.body as string)).toMatchObject({ kind: 'aux', chatId: 'aux-gen-9' })
    })

    test('stream end with failed job errors the body with the job error and claims it', async () => {
        const { calls } = setupServer({ streamChunks: ['par'], job: { status: 'failed', error: 'upstream timeout' } })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow('upstream timeout')
        // The user saw this failure live — claim so the next boot's discovery
        // doesn't insert a duplicate error into the chat.
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(1)
        })
    })

    test('stream end with aborted job does not claim', async () => {
        const { calls } = setupServer({ streamChunks: ['par'], job: { status: 'aborted' } })
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
        await expect(drain(res)).rejects.toThrow('model job aborted')
        await new Promise((r) => setTimeout(r, 10))
        expect(callsFor(calls, '/api/model-jobs/job-1/claim', 'POST')).toHaveLength(0)
    })

    test('abort requests cancellation without deleting the journal', async () => {
        const { calls } = setupServer({ streamNeverEnds: true })
        const controller = new AbortController()
        const res = await makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST',
            body: '{}',
            signal: controller.signal,
        })
        void res.body!.getReader().read().catch(() => {})
        controller.abort()
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/cancel', 'POST')).toHaveLength(1)
            expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(0)
        })
    })

    test('an abort that lands while the create response is read still cancels the job', async () => {
        const { calls, fetchMock } = setupServer({ streamNeverEnds: true })
        const controller = new AbortController()
        // Abort right as the create response comes back: the abort event
        // fires before jobFetch has registered its listener.
        vi.stubGlobal('fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
            const res = await fetchMock(input, init)
            if (String(input) === '/api/model-jobs' && (init?.method ?? 'GET') === 'POST') controller.abort()
            return res
        })
        await makeJobFetch(makeOpts())('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: controller.signal,
        }).catch(() => {})
        await vi.waitFor(() => {
            expect(callsFor(calls, '/api/model-jobs/job-1/cancel', 'POST')).toHaveLength(1)
            expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(0)
        })
    })

    test('an abort while creation is in flight cancels both main and aux by generationId and cancels a delayed jobId response', async () => {
        for (const jobKind of ['main', 'aux'] as const) {
            const calls: { url: string, init?: RequestInit }[] = []
            let resolveCreate!: (res: Response) => void
            const controller = new AbortController()
            vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
                const url = String(input)
                const method = init?.method ?? 'GET'
                calls.push({ url, init })
                if (url === '/api/model-jobs' && method === 'POST') {
                    return new Promise<Response>((resolve) => { resolveCreate = resolve })
                }
                if (url === '/api/model-jobs/cancel' && method === 'POST') {
                    return new Response('{"success":true,"aborted":1}', { status: 200 })
                }
                if (url === '/api/model-jobs/job-1/cancel' && method === 'POST') {
                    return new Response('{"success":true,"aborted":true}', { status: 200 })
                }
                throw new Error(`unexpected fetch: ${method} ${url}`)
            }))

            const pending = makeJobFetch(makeOpts({ jobKind, ownerCharId: 'char-1' }))('https://provider.example/v1/chat', {
                method: 'POST', body: '{}', signal: controller.signal,
            })
            await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs', 'POST')).toHaveLength(1))
            controller.abort()
            await expect(pending).rejects.toMatchObject({ name: 'AbortError' })
            await vi.waitFor(() => {
                const byGen = callsFor(calls, '/api/model-jobs/cancel', 'POST')
                expect(byGen).toHaveLength(1)
                expect(JSON.parse(byGen[0].init?.body as string)).toEqual({
                    generationId: 'gen-1',
                    chatId: 'chat-1',
                    ownerCharId: 'char-1',
                })
            })
            // Even when POST /api/model-jobs finishes late, its returned jobId is cancelled.
            resolveCreate(new Response(JSON.stringify({ jobId: 'job-1' }), { status: 200 }))
            await vi.waitFor(() => {
                expect(callsFor(calls, '/api/model-jobs/job-1/cancel', 'POST')).toHaveLength(1)
            })
        }
    })

    test('creation 404 or 405 (unsupported endpoint) falls back to direct fetch', async () => {
        for (const status of [404, 405]) {
            setupServer({ create: { status, body: {} } })
            const opts = makeOpts()
            const init = { method: 'POST', body: '{}' }
            const res = await makeJobFetch(opts)('https://provider.example/v1/chat', init)
            expect(await res.text()).toBe('fallback')
            expect(opts.fallbackFetch).toHaveBeenCalledWith('https://provider.example/v1/chat', init)
        }
    })

    test('dropped creation response or gateway 502/504 reconciles own running or completed job without fallbackFetch', async () => {
        for (const scenario of [
            { createReject: new TypeError('Failed to fetch'), status: 'running' },
            { create: { status: 504, body: {} }, status: 'done' },
        ]) {
            const { calls } = setupServer({
                ...scenario,
                lookupByGeneration: {
                    status: 200,
                    body: { jobs: [{ id: 'job-1', chatId: 'chat-1', generationId: 'gen-1', status: scenario.status }] },
                },
                streamChunks: ['reconciled reply'],
                job: { status: 'done' },
            })
            const opts = makeOpts()
            const res = await makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' })
            expect(await res.text()).toBe('reconciled reply')
            expect(opts.fallbackFetch).not.toHaveBeenCalled()
            expect(callsFor(calls, '/api/model-jobs/job-1/stream')).toHaveLength(1)
        }
    })

    test('dropped creation response throws ModelJobConnectionLostError without fallback when reconciliation is unavailable or returns 404/405', async () => {
        for (const lookupStatus of [503, 404, 405]) {
            setupServer({
                createReject: new TypeError('Failed to fetch'),
                lookupByGeneration: { status: lookupStatus, body: {} },
            })
            const opts = makeOpts()
            await expect(makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
                .rejects.toThrow(ModelJobConnectionLostError)
            expect(opts.fallbackFetch).not.toHaveBeenCalled()
        }
    })

    test('abort while reconciliation GET is pending rejects immediately and cancels late-found job', async () => {
        const calls: { url: string, init?: RequestInit }[] = []
        let resolveLookup!: (res: Response) => void
        let rejectDelayedCreate!: (err: Error) => void
        const controller = new AbortController()
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            calls.push({ url, init })
            if (url === '/api/model-jobs' && method === 'POST') {
                return new Promise<Response>((_res, rej) => { rejectDelayedCreate = rej })
            }
            if (url.startsWith('/api/model-jobs?generationId=') && method === 'GET') {
                return new Promise<Response>((resolve) => { resolveLookup = resolve })
            }
            if (url === '/api/model-jobs/cancel' && method === 'POST') {
                return new Response('{"success":true,"aborted":1}', { status: 200 })
            }
            if (url === '/api/model-jobs/job-late/cancel' && method === 'POST') {
                return new Response('{"success":true,"aborted":true}', { status: 200 })
            }
            throw new Error(`unexpected fetch: ${method} ${url}`)
        }))

        // 1) Abort during creation, followed by delayed creation network failure -> fires second cancel.
        const p1 = makeJobFetch(makeOpts({ jobKind: 'aux', ownerCharId: 'char-1' }))('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: controller.signal,
        })
        await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs', 'POST')).toHaveLength(1))
        controller.abort()
        await expect(p1).rejects.toMatchObject({ name: 'AbortError' })
        await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs/cancel', 'POST')).toHaveLength(1))
        rejectDelayedCreate(new TypeError('network lost'))
        await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs/cancel', 'POST')).toHaveLength(2))

        // 2) Ambiguous creation 502 enters reconcile GET; abort during pending GET rejects immediately & cancels late find.
        const c2 = new AbortController()
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            calls.push({ url, init })
            if (url === '/api/model-jobs' && method === 'POST') {
                return new Response('{}', { status: 502 })
            }
            if (url.startsWith('/api/model-jobs?generationId=') && method === 'GET') {
                return new Promise<Response>((resolve) => { resolveLookup = resolve })
            }
            if (url === '/api/model-jobs/cancel' && method === 'POST') {
                return new Response('{"success":true,"aborted":0}', { status: 200 })
            }
            if (url === '/api/model-jobs/job-late/cancel' && method === 'POST') {
                return new Response('{"success":true,"aborted":true}', { status: 200 })
            }
            throw new Error(`unexpected fetch: ${method} ${url}`)
        }))
        const p2 = makeJobFetch(makeOpts({ jobKind: 'aux', ownerCharId: 'char-1' }))('https://provider.example/v1/chat', {
            method: 'POST', body: '{}', signal: c2.signal,
        })
        await vi.waitFor(() => expect(calls.some((c) => c.url.startsWith('/api/model-jobs?generationId='))).toBe(true))
        c2.abort()
        await expect(p2).rejects.toMatchObject({ name: 'AbortError' })
        resolveLookup(new Response(JSON.stringify({ jobs: [{ id: 'job-late', chatId: 'chat-1', generationId: 'gen-1' }] }), { status: 200 }))
        await vi.waitFor(() => expect(callsFor(calls, '/api/model-jobs/job-late/cancel', 'POST')).toHaveLength(1))
    })

    test('isNoRetryJobError detects ModelJob errors across adapter cause chain', () => {
        const lostWrapped = normalizeFetchError(new ModelJobConnectionLostError())
        const busyWrapped = new ModelPresetAdapterError('network', 'wrapped', { cause: new ModelJobBusyError() })
        expect(isNoRetryJobError(lostWrapped)).toBe(true)
        expect(lostWrapped.retryable).toBe(false)
        expect(isNoRetryJobError(busyWrapped)).toBe(true)
        expect(isNoRetryJobError(new TypeError('plain network error'))).toBe(false)
    })

    test('creation 500 when server confirms no job created rejects without calling fallbackFetch', async () => {
        setupServer({
            create: { status: 500, body: {} },
            lookupByGeneration: { status: 200, body: { jobs: [] } },
        })
        const opts = makeOpts()
        await expect(makeJobFetch(opts)('https://provider.example/v1/chat', { method: 'POST', body: '{}' }))
            .rejects.toThrow('model job creation failed (500)')
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })

    test('pre-aborted signal throws AbortError before dispatching job creation', async () => {
        const { calls } = setupServer({})
        const controller = new AbortController()
        controller.abort()
        const opts = makeOpts()
        await expect(makeJobFetch(opts)('https://provider.example/v1/chat', {
            method: 'POST',
            body: '{}',
            signal: controller.signal,
        })).rejects.toThrow('aborted')
        expect(calls).toHaveLength(0)
        expect(opts.fallbackFetch).not.toHaveBeenCalled()
    })
})

test.each([404, 405, 503])('cancel with HTTP %i never deletes the journal', async status => {
    const { calls } = setupServer({ cancelStatus: status })
    const response = await cancelModelJob('job-1')
    expect(callsFor(calls, '/api/model-jobs/job-1/cancel', 'POST')).toHaveLength(1)
    expect(callsFor(calls, '/api/model-jobs/job-1', 'DELETE')).toHaveLength(0)
    expect(response.status).toBe(status)
})
