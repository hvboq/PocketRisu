import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'
import { get } from 'svelte/store'
import { rememberReplyBeforeEdit, replyFingerprint, findPendingContinuation } from '../continueMessage'

// --- module mocks -----------------------------------------------------------
//
// jobRecovery touches the app through four seams; everything else (adapter
// parsers, generationState, requestStatus) runs for real. The DB is a plain
// mutable fixture handed out by the mocked getDatabase, mirroring how
// util.test.ts stubs the database layer.

const mocks = vi.hoisted(() => ({
    db: { characters: [] as any[], inlayErrorResponse: true, showRequestStatus: true } as any,
    notifyError: vi.fn(),
    notifyInfo: vi.fn(),
    notifyWarning: vi.fn(),
    ensureChatHydrated: vi.fn(),
    getWriterLockState: vi.fn<() => Promise<string>>(async () => 'active'),
    fetchChatFromServer: vi.fn(async (_chaId?: string, _chatIndex?: number, _chatId?: string) => null as any),
    saveChatToServer: vi.fn<typeof import('../../storage/chatStorage').saveChatToServer>(async () => {}),
}))

vi.mock('src/ts/log', () => ({ addLog: vi.fn(), getClientId: () => 'test' }))
vi.mock('src/ts/globalApi.svelte', () => ({
    forageStorage: { createAuth: async () => 'test-auth', getWriterLockState: mocks.getWriterLockState },
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mocks.db,
    isChatStub: (chat: any) => Boolean(chat && chat._stub === true && !Array.isArray(chat.message)),
    normalizeChat: (chat: any) => {
        if (!Array.isArray(chat.message)) chat.message = []
        if (typeof chat.note !== 'string') chat.note = ''
        if (typeof chat.name !== 'string') chat.name = ''
        if (!Array.isArray(chat.localLore)) chat.localLore = []
        for (const m of chat.message) {
            if (m && !m.chatId) m.chatId = 'norm-id'
        }
        return chat
    },
    createBotPresetTemplate: () => ({}),
}))
vi.mock('src/ts/storage/chatStorage', () => ({
    ensureChatHydrated: mocks.ensureChatHydrated,
    fetchChatFromServer: mocks.fetchChatFromServer,
    updateChatFromServer: async (
        chaId: string, index: number, chatId: string,
        live: Parameters<typeof mocks.saveChatToServer>[3],
        update: (chat: typeof live, original: typeof live) => boolean,
        canApply: () => boolean,
    ) => {
        if (!canApply()) return null
        const next = structuredClone(live)
        const changed = update(next, live)
        if (changed) {
            await mocks.saveChatToServer(chaId, index, chatId, next)
            if (!canApply()) return null
            if (!next.unclaimedRecoveredJobIds) delete live.unclaimedRecoveredJobIds
            Object.assign(live, next)
        }
        return next
    },
}))
vi.mock('src/ts/alert', () => ({
    alertInput: vi.fn(),
    waitAlert: vi.fn(),
    notifyError: mocks.notifyError,
    notifyInfo: mocks.notifyInfo,
    notifyWarning: mocks.notifyWarning,
}))

// Fresh module instances per test: recoverModelJobs is once-guarded, and the
// keyed stores (generationState / requestStatus) must not leak across tests.
async function loadModules() {
    vi.resetModules()
    const recovery = await import('./jobRecovery')
    const genState = await import('src/ts/process/generationState')
    const status = await import('src/ts/status/requestStatus')
    const pending = await import('./pendingSends')
    return { recovery, genState, status, pending }
}

// --- fixtures ---------------------------------------------------------------

function makeChat(overrides: Record<string, unknown> = {}) {
    return { id: 'chat-1', name: 'chat one', message: [] as any[], ...overrides }
}

function makeChar(chat: any) {
    return { chaId: 'cha-1', name: 'Rina', type: 'character', chatPage: 0, reloadKeys: 0, chats: [chat] }
}

function makeJob(overrides: Record<string, unknown> = {}) {
    return {
        id: 'job-1',
        chatId: 'chat-1',
        generationId: 'gen-1',
        adapterKind: 'openai-compatible',
        streaming: true,
        status: 'done',
        upstreamStatus: 200,
        ...overrides,
    }
}

function sseStream(...chunks: string[]): ReadableStream<Uint8Array> {
    const enc = new TextEncoder()
    return new ReadableStream({
        start(c) {
            for (const chunk of chunks) c.enqueue(enc.encode(chunk))
            c.close()
        },
    })
}

const OPENAI_SSE =
    'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'
    + 'data: {"choices":[{"delta":{"content":"lo"}}]}\n\n'
    + 'data: [DONE]\n\n'

// --- fetch harness ----------------------------------------------------------

interface ServerBehavior {
    unclaimed?: any[]
    active?: any[]
    snapshot?: { active: any[], unclaimed: any[] }
    cancel?: { status: number, body: object } | (() => Response | Promise<Response>)
    journalGate?: Promise<void>
    claimStatus?: number
    /** GET /api/pending-sends payload (default: none). */
    pendingSends?: any[]
    /** journal body per job id (string, replayed as one chunk) */
    journals?: Record<string, string>
    /** custom journal stream per job id */
    journalStreams?: Record<string, () => ReadableStream<Uint8Array>>
    /** override the stream endpoint's HTTP status per job id */
    streamStatus?: Record<string, number>
    /** successive GET /api/model-jobs/:id responses (last one repeats) */
    jobStates?: Record<string, any[]>
    /** make GET /api/model-jobs/:id reject (status endpoint unreachable) */
    jobStatusUnreachable?: boolean
}

function setupServer(behavior: ServerBehavior) {
    const calls: { url: string, method: string, body?: string }[] = []
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const url = String(input)
        const method = init?.method ?? 'GET'
        calls.push({ url, method, ...(typeof init?.body === 'string' ? { body: init.body } : {}) })
        if (url === '/api/model-jobs?snapshot=1') {
            return behavior.snapshot ? Response.json(behavior.snapshot) : new Response(null, { status: 404 })
        }
        if (url === '/api/model-jobs?unclaimed=1') {
            return new Response(JSON.stringify({ jobs: behavior.unclaimed ?? [] }), { status: 200 })
        }
        if (url === '/api/model-jobs?active=1') {
            return new Response(JSON.stringify({ jobs: behavior.active ?? [] }), { status: 200 })
        }
        if (url === '/api/pending-sends' && method === 'GET') {
            return new Response(JSON.stringify({ pendingSends: behavior.pendingSends ?? [] }), { status: 200 })
        }
        if (url.startsWith('/api/pending-sends/') && method === 'DELETE') {
            return new Response('{"success":true}', { status: 200 })
        }
        if (url.startsWith('/api/pending-sends/') && url.endsWith('/claim') && method === 'POST') {
            return new Response('{"claimed":true}', { status: 200 })
        }
        const streamMatch = url.match(/^\/api\/model-jobs\/([^/]+)\/stream$/)
        if (streamMatch) {
            await behavior.journalGate
            const id = streamMatch[1]
            const status = behavior.streamStatus?.[id] ?? 200
            if (status !== 200) return new Response('down', { status })
            const body = behavior.journalStreams?.[id]?.() ?? sseStream(behavior.journals?.[id] ?? '')
            return new Response(body, {
                status: 200,
                headers: { 'content-type': 'text/event-stream', 'x-model-job-upstream-status': '200' },
            })
        }
        const claimMatch = url.match(/^\/api\/model-jobs\/([^/]+)\/claim$/)
        if (claimMatch && method === 'POST') {
            return new Response('{"success":true}', { status: behavior.claimStatus ?? 200 })
        }
        if (url.endsWith('/cancel') && method === 'POST') {
            if (typeof behavior.cancel === 'function') return await behavior.cancel()
            return Response.json(behavior.cancel?.body ?? { aborted: true }, { status: behavior.cancel?.status ?? 200 })
        }
        const jobMatch = url.match(/^\/api\/model-jobs\/([^/]+)$/)
        if (jobMatch && method === 'DELETE') {
            return new Response('{"success":true}', { status: 200 })
        }
        if (jobMatch && method === 'GET') {
            if (behavior.jobStatusUnreachable) throw new TypeError('Failed to fetch')
            const states = behavior.jobStates?.[jobMatch[1]]
            if (!states || states.length === 0) return new Response('{"error":"Job not found"}', { status: 404 })
            const next = states.length > 1 ? states.shift() : states[0]
            return new Response(JSON.stringify(next), { status: 200 })
        }
        throw new Error(`unexpected fetch: ${method} ${url}`)
    })
    vi.stubGlobal('fetch', fetchMock)
    const claims = () => calls.filter((c) => c.method === 'POST' && c.url.endsWith('/claim')).map((c) => c.url)
    return { calls, claims }
}

beforeAll(async () => {
    // Compile the module before timing individual journal and recovery cases.
    await import('./jobRecovery')
})

beforeEach(() => {
    // Discovery and polling can schedule retries even when a test does not advance time.
    vi.useFakeTimers()
    mocks.db = { characters: [], inlayErrorResponse: true, showRequestStatus: true, requestLogEnabled: false }
    mocks.notifyError.mockReset()
    mocks.notifyInfo.mockReset()
    mocks.notifyWarning.mockReset()
    mocks.ensureChatHydrated.mockReset()
    mocks.getWriterLockState.mockReset().mockResolvedValue('active')
    mocks.fetchChatFromServer.mockReset()
    mocks.fetchChatFromServer.mockResolvedValue(null)
    mocks.saveChatToServer.mockReset()
    mocks.saveChatToServer.mockResolvedValue(undefined)
})

afterEach(() => {
    vi.clearAllTimers()
    vi.useRealTimers()
    vi.unstubAllGlobals()
})

// --- journal decoding -------------------------------------------------------

describe('journal decoding', () => {
    test('openai-compatible SSE journal accumulates deltas and stops at [DONE]', async () => {
        const { recovery } = await loadModules()
        const text = await recovery.decodeStreamingJournal('openai-compatible', sseStream(OPENAI_SSE))
        expect(text).toBe('Hello')
    })

    test('classic OpenAI journal handles cumulative deltas and legacy text frames', async () => {
        const { recovery } = await loadModules()
        const journal =
            'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'
            + 'data: {"choices":[{"delta":{"content":"Hello"}}]}\n\n'
            + 'data: {"choices":[{"text":"!"}]}\n\n'
            + 'data: [DONE]\n\n'
        expect(await recovery.decodeStreamingJournal('classic-openai', sseStream(journal))).toBe('Hello!')
    })

    test('anthropic SSE journal wraps thinking deltas like a live run', async () => {
        const { recovery } = await loadModules()
        const journal =
            'event: content_block_delta\ndata: {"delta":{"type":"thinking_delta","thinking":"hmm"}}\n\n'
            + 'event: content_block_delta\ndata: {"delta":{"type":"text_delta","text":"Hi"}}\n\n'
            + 'event: message_stop\ndata: {}\n\n'
        const text = await recovery.decodeStreamingJournal('anthropic-messages', sseStream(journal))
        expect(text).toBe('<Thoughts>\nhmm\n</Thoughts>\n\nHi')
    })

    test('gemini SSE journal splits thought parts from visible text', async () => {
        const { recovery } = await loadModules()
        const journal =
            'data: {"candidates":[{"content":{"parts":[{"text":"pondering","thought":true}]}}]}\n\n'
            + 'data: {"candidates":[{"content":{"parts":[{"text":"Ga"}]}}]}\n\n'
            + 'data: {"candidates":[{"content":{"parts":[{"text":"to"}]}}]}\n\n'
        const text = await recovery.decodeStreamingJournal('google-gemini', sseStream(journal))
        expect(text).toBe('<Thoughts>\npondering\n</Thoughts>\n\nGato')
    })

    test('non-streaming JSON journals decode per kind', async () => {
        const { recovery } = await loadModules()
        expect(recovery.decodeJsonJournal(
            'openai-compatible',
            '{"choices":[{"message":{"content":"plain"}}]}',
        )).toBe('plain')
        expect(recovery.decodeJsonJournal(
            'anthropic-messages',
            '{"content":[{"type":"thinking","thinking":"deep"},{"type":"text","text":"claude says"}]}',
        )).toBe('<Thoughts>\ndeep\n</Thoughts>\n\nclaude says')
    })
})

// --- terminal job slot-in ---------------------------------------------------

describe('recoverTerminalJob', () => {
    test('done job slots exactly one char message with generationInfo, then claims', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0]).toMatchObject({
            role: 'char',
            data: 'Hello',
            saying: 'cha-1',
            chatId: 'gen-1',
            generationInfo: { generationId: 'gen-1' },
        })
        expect(typeof chat.message[0].time).toBe('number')
        expect(char.reloadKeys).toBe(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('restores model and token metadata on a recovered message', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const journal = OPENAI_SSE.replace(
            'data: [DONE]\n\n',
            'data: {"choices":[],"usage":{"prompt_tokens":999,"completion_tokens":5}}\n\ndata: [DONE]\n\n',
        )
        setupServer({ journals: { 'job-1': journal } })

        await recovery.recoverTerminalJob(makeJob({
            model: 'provider/model-id',
            modelLabel: 'My Preset',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        }) as any)

        expect(chat.message[0].generationInfo).toEqual({
            generationId: 'gen-1',
            model: 'My Preset',
            modelId: 'provider/model-id',
            inputTokens: 1234,
            outputTokens: 512,
            maxContext: 32768,
        })
    })

    test('uses provider usage for old jobs without persisted token estimates', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const journal = OPENAI_SSE.replace(
            'data: [DONE]\n\n',
            'data: {"choices":[],"usage":{"prompt_tokens":999,"completion_tokens":5}}\n\ndata: [DONE]\n\n',
        )
        setupServer({ journals: { 'job-1': journal } })

        await recovery.recoverTerminalJob(makeJob({ model: 'provider/model-id' }) as any)

        expect(chat.message[0].generationInfo).toMatchObject({
            model: 'provider/model-id',
            modelId: 'provider/model-id',
            inputTokens: 999,
            outputTokens: 5,
        })
    })

    test('idempotent: a complete message with this generationId is left untouched, claim only', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hello, and then some more', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello, and then some more') // recovered 'Hello' is shorter
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each([false, true])('fills an unedited partial message left mid-stream (fingerprint %s)', async (tracked) => {
        const { recovery } = await loadModules()
        const reply = { role: 'char' as const, data: 'Hel', chatId: 'gen-1', generationInfo: { generationId: 'gen-1' } }
        const chat = makeChat({ message: [{ ...reply, generatedReplyFingerprint: tracked ? replyFingerprint(reply) : undefined }] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1) // filled, not duplicated
        expect(chat.message[0].data).toBe('Hello')
        expect(chat.message[0].generatedReplyFingerprint).toBe(tracked ? replyFingerprint(chat.message[0]) : undefined)
        expect(char.reloadKeys).toBe(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['edited text', 'changed swipe'])('keeps %s in an ordinary partial reply when the journal completes', async (change) => {
        const { recovery } = await loadModules()
        const { unreadReplies } = await import('../../status/replyActivity')
        const partial = { role: 'char' as const, data: 'Hel', swipeId: 1 }
        const reply = { ...partial, chatId: 'gen-1',
            data: change === 'edited text' ? 'Edit' : partial.data,
            swipeId: change === 'changed swipe' ? 0 : 1,
            swipes: change === 'changed swipe' ? [partial.data, partial.data] : ['Other answer', 'Edit'],
            generationInfo: { generationId: 'gen-1' }, generatedReplyFingerprint: replyFingerprint(partial),
        }
        const chat = makeChat({ message: [structuredClone(reply)] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toEqual([reply])
        expect(get(unreadReplies).size).toBe(0)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['text edit', 'role change', 'swipe change'])('keeps a %s to a legacy reply during recovery', async (edit) => {
        const { recovery } = await loadModules()
        const reply = {
            role: 'char' as 'char' | 'user', data: 'Hel', chatId: 'gen-1',
            generationInfo: { generationId: 'gen-1' }, swipeId: 1, swipes: ['Hi', 'Hel'],
        }
        const chat = makeChat({ message: [reply] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        const original = replyFingerprint(reply)
        rememberReplyBeforeEdit(reply)
        if (edit === 'role change') {
            reply.role = 'user'
        } else if (edit === 'swipe change') {
            reply.swipeId = 0
            reply.data = reply.swipes[0]
        } else {
            reply.data = reply.swipes[1] = 'Edit'
        }
        rememberReplyBeforeEdit(reply)
        const edited = structuredClone(reply)

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toEqual([edited])
        expect(chat.message[0].generatedReplyFingerprint).toBe(original)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('waits for the last editor to close before attaching or recovering a job', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const job = makeJob()
        const { claims, calls } = setupServer({ unclaimed: [job], journals: { 'job-1': OPENAI_SSE } })
        const target = { chaId: 'cha-1', chatId: 'chat-1' }
        const closeFirst = recovery.holdRecoveryWhileEditing(target)
        const closeSecond = recovery.holdRecoveryWhileEditing(target)

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        expect(genState.isChatGenerating('chat-1')).toBe(false)
        await recovery.recoverModelJobs()
        expect(calls.some(call => call.url.endsWith('/stream'))).toBe(false)
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()

        closeFirst()
        closeFirst()
        expect(claims()).toEqual([])
        expect(chat.message).toEqual([])
        closeSecond()
        await recovery.recoverModelJobs()

        expect(chat.message.map(message => message.data)).toEqual(['Hello'])
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('does not replace the editor when it opens while a recovery save is in flight', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hel', chatId: 'gen-1' }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        let resume!: () => void
        const started = new Promise<void>(resolve => {
            mocks.saveChatToServer.mockImplementationOnce(() => new Promise<void>(finish => {
                resume = finish
                resolve()
            }))
        })

        const recover = recovery.recoverTerminalJob(makeJob() as any)
        await started
        const close = recovery.holdRecoveryWhileEditing({ chaId: 'cha-1', chatId: 'chat-1' })
        resume()
        await recover

        expect(chat.message[0].data).toBe('Hel')
        expect(claims()).toEqual([])
        close()
        await recovery.recoverModelJobs()
    })

    test('leaves the reply and job untouched until the stale writer reloads', async () => {
        const { recovery } = await loadModules()
        const reply = { role: 'char' as const, data: 'Hel', chatId: 'gen-1', generationInfo: { generationId: 'gen-1' } }
        const chat = makeChat({ message: [{ ...reply, generatedReplyFingerprint: replyFingerprint(reply) }] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        mocks.getWriterLockState.mockResolvedValueOnce('stale')

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message[0].data).toBe('Hel')
        expect(char.reloadKeys).toBe(0)
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])

        chat.message[0].data = 'Edit'
        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message[0].data).toBe('Edit')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('a LIVE send owning the chat is left to the live path — no slot-in, no claim', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hel', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls, claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        genState.startGeneration('chat-1', 'gen-1', 'live')

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message[0].data).toBe('Hel')
        expect(claims()).toEqual([])
        expect(calls.some((c) => c.url.endsWith('/stream'))).toBe(false)
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        genState.endGeneration('chat-1')
    })

    test('a BACKGROUND registration on the chat does not block the slot-in', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        genState.startGeneration('chat-1', 'gen-1', 'background')

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(1)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
        genState.endGeneration('chat-1')
    })

    test('failed job with the live message already present adds no error block', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'partial', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'upstream timeout' }) as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('partial')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('failed job writes the risuerror block into the originating chat', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hi' }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'upstream timeout' }) as any)

        expect(chat.message).toHaveLength(2)
        expect(chat.message[1].role).toBe('char')
        expect(chat.message[1].data).toBe('```risuerror\nupstream timeout\n```')
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('failed job never appends to an existing char message — always a new one', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'unrelated earlier reply' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(chat.message).toHaveLength(2)
        expect(chat.message[0].data).toBe('unrelated earlier reply') // untouched
        expect(chat.message[1]).toMatchObject({
            role: 'char',
            data: '```risuerror\nboom\n```',
            generationInfo: { generationId: 'gen-1' }, // future idempotency scans match it
        })
    })

    test('failed job with inlayErrorResponse off falls back to a toast naming the character', async () => {
        const { recovery } = await loadModules()
        mocks.db.inlayErrorResponse = false
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(chat.message).toHaveLength(0)
        expect(mocks.notifyError).toHaveBeenCalledTimes(1)
        expect(String(mocks.notifyError.mock.calls[0][0])).toContain('Rina')
    })

    test('a continue-restamped message still matches its original job via message chatId', async () => {
        const { recovery } = await loadModules()
        // Mid-stream death left this g1 message; a later continue restamped
        // generationInfo to g2, but the message-level chatId keeps g1.
        const chat = makeChat({ message: [
            { role: 'user', data: 'hi' },
            { role: 'char', data: 'partial reply plus continue partial', chatId: 'gen-1', generationInfo: { generationId: 'gen-2' } },
        ] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any) // job carries gen-1

        expect(chat.message).toHaveLength(2) // matched → fill path, NOT a duplicate insert
        expect(chat.message[1].data).toBe('partial reply plus continue partial') // longer text kept
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('missing chat claims with missing-chat reason after refresh confirms absence', async () => {
        const { recovery } = await loadModules()
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        mocks.db.characters = [makeChar(makeChat({ id: 'other-chat' }))]
        const calls: { url: string, method: string, body?: string }[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            calls.push({ url, method, body: typeof init?.body === 'string' ? init.body : undefined })
            if (url === '/api/model-jobs/job-1/stream' && method === 'GET') {
                return new Response(sseStream(''), {
                    status: 200,
                    headers: { 'content-type': 'text/event-stream', 'x-model-job-upstream-status': '200' },
                })
            }
            if (url === '/api/model-jobs/job-1/claim' && method === 'POST') {
                return new Response('{"error":"unlisted"}', { status: 409 })
            }
            throw new Error(`unexpected fetch: ${method} ${url}`)
        }))

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.db.characters[0].chats[0].message).toHaveLength(0)
        expect(calls.filter((c) => c.url.endsWith('/claim'))).toEqual([{
            url: '/api/model-jobs/job-1/claim',
            method: 'POST',
            body: JSON.stringify({ reason: 'missing-chat' }),
        }])
    })

    test.each([
        { adapterKind: 'openai-compatible', prefix: OPENAI_SSE, reply: 'Hello' },
        {
            adapterKind: 'anthropic-messages',
            prefix: 'event: content_block_delta\ndata: {"delta":{"type":"text_delta","text":"안녕"}}\n\n'
                + 'event: message_stop\ndata: {}\n\n',
            reply: '안녕',
        },
    ])('leaves a short $adapterKind journal unclaimed until a full replay', async ({ adapterKind, prefix, reply }) => {
        const { recovery } = await loadModules()
        const question = { role: 'user', data: 'My question', chatId: 'prompt-1' }
        const chat = makeChat({ message: [question] })
        mocks.db.characters = [makeChar(chat)]
        const tail = ': 종료\n\n'
        const job = makeJob({ adapterKind, bytes: new TextEncoder().encode(prefix + tail).byteLength })
        let complete = false
        const { claims } = setupServer({
            journalStreams: { 'job-1': () => complete ? sseStream(prefix, tail) : sseStream(prefix) },
        })

        await expect(recovery.recoverTerminalJob(job as any)).rejects.toThrow()
        expect(chat.message).toEqual([question])
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])

        complete = true
        await recovery.recoverTerminalJob(job as any)
        expect(chat.message).toEqual([
            question,
            expect.objectContaining({ role: 'char', data: reply, chatId: 'gen-1' }),
        ])
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('does not claim a journal whose stream errors after DONE even when the byte count matches', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const bytes = new TextEncoder().encode(OPENAI_SSE)
        let sent = false
        const { claims } = setupServer({
            journalStreams: {
                'job-1': () => new ReadableStream<Uint8Array>({
                    pull(controller) {
                        if (!sent) {
                            sent = true
                            controller.enqueue(bytes)
                        } else {
                            controller.error(new Error('response stream disconnected'))
                        }
                    },
                }, { highWaterMark: 0 }),
            },
        })

        await expect(recovery.recoverTerminalJob(makeJob({ bytes: bytes.byteLength }) as any)).rejects.toThrow()
        expect(chat.message).toEqual([])
        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(claims()).toEqual([])
    })

    test('saves the provider decode error and claims an exact-length malformed journal', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const journal = 'data: {not json: 안녕\n\n'
        const { claims } = setupServer({ journals: { 'job-1': journal } })

        await recovery.recoverTerminalJob(makeJob({ bytes: new TextEncoder().encode(journal).byteLength }) as any)

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toContain('```risuerror')
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })
})

// --- persistence of the slot-in ---------------------------------------------
//
// The save loop only tracks the chat on screen, so a slot-in into any other
// chat is memory-only unless recovery saves it itself (field bug 2026-07-29:
// recovered text rendered on return and vanished on reload).

describe('recovered chat is persisted', () => {
    test('an inserted message is saved to the server before the job is claimed', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        const saved: Array<{ claims: number; text: string; jobIds?: string[] }> = []
        mocks.saveChatToServer.mockImplementation(async (_owner, _index, _id, snapshot) => {
            saved.push({ claims: claims().length, text: snapshot.message[0].data, jobIds: snapshot.unclaimedRecoveredJobIds?.slice() })
        })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(saved).toEqual([
            { claims: 0, text: 'Hello', jobIds: ['job-1'] },
            { claims: 1, text: 'Hello', jobIds: undefined },
        ])
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('a filled partial message is saved too', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'char', data: 'Hel', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect((mocks.saveChatToServer.mock.calls[0] as any)[3].message[0].data).toBe('Hello')
    })

    test('an error block inserted into the chat is saved', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', data: 'hi' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
    })

    test('a chat already carrying this job\'s message records the claim receipt', async () => {
        const { recovery } = await loadModules()
        // A complete message can already be stored when its claim is retried.
        const chat = makeChat({ message: [{ role: 'char', data: 'Hello, and then some more', generationInfo: { generationId: 'gen-1' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message[0].data).toBe('Hello, and then some more') // untouched
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('a chat with nothing written for this job is not saved', async () => {
        const { recovery } = await loadModules()
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        mocks.db.characters = [makeChar(makeChat({ id: 'other-chat' }))] // job's chat is gone
        setupServer({})

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
    })

    test('the toast-only failure branch touches no chat, so it does not save', async () => {
        const { recovery } = await loadModules()
        mocks.db.inlayErrorResponse = false
        mocks.db.characters = [makeChar(makeChat())]
        setupServer({})

        await recovery.recoverTerminalJob(makeJob({ status: 'failed', error: 'boom' }) as any)

        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
    })

    test('a failed save leaves the job UNCLAIMED so the next boot retries', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        mocks.saveChatToServer.mockRejectedValue(new Error('saveChatContent error: 507'))
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toHaveLength(0)
        expect(chat).not.toHaveProperty('unclaimedRecoveredJobIds')
        expect(claims()).toEqual([])         // but the job stays recoverable
    })

    test('a retry after a failed save persists the recovered reply and then claims', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        mocks.saveChatToServer.mockRejectedValueOnce(new Error('saveChatContent error: 507'))
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        const { unreadReplies } = await import('../../status/replyActivity')
        const { getUnreadReply } = await import('../../status/replyActivity')
        await recovery.recoverTerminalJob(makeJob() as any) // save fails, no claim
        expect(get(unreadReplies).size).toBe(0)
        await recovery.recoverTerminalJob(makeJob() as any) // tab return: same job again
        expect(getUnreadReply(get(unreadReplies), { chaId: 'cha-1', chatId: 'chat-1' })).toMatchObject({ messageId: 'gen-1', runId: 'gen-1' })

        expect(chat.message).toHaveLength(1) // matched on generationId → fill, no duplicate
        expect(chat.message[0].data).toBe('Hello')
        // The reply is first installed after the retry confirms persistence.
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(3)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['deleted', 'edited'])('does not replay a %s recovered reply after a failed claim and reload', async (change) => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const behavior = { claimStatus: 503, journals: { 'job-1': OPENAI_SSE } }
        const { calls, claims } = setupServer(behavior)
        let saved: Parameters<typeof mocks.saveChatToServer>[3]
        mocks.saveChatToServer.mockImplementation(async (_char, _index, _id, snapshot) => {
            saved = structuredClone(snapshot)
        })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(saved!.message.map(message => message.data)).toEqual(['Hello'])
        expect(saved!.unclaimedRecoveredJobIds).toEqual(['job-1'])
        expect(claims()).toHaveLength(1)
        const reopened = structuredClone(saved!)
        if (change === 'deleted') reopened.message.pop()
        else reopened.message[0].data = 'Edit'
        const { recovery: reloaded } = await loadModules()
        mocks.db.characters = [makeChar(reopened)]
        behavior.claimStatus = 200

        await reloaded.recoverTerminalJob(makeJob() as any)

        expect(saved!.message.map(message => message.data)).toEqual(change === 'deleted' ? [] : ['Edit'])
        expect(saved!.unclaimedRecoveredJobIds).toBeUndefined()
        expect(calls.filter(call => call.url.endsWith('/stream'))).toHaveLength(1)
        expect(claims()).toHaveLength(2)
    })
})

// --- discovery --------------------------------------------------------------

describe('recoverModelJobs', () => {
    test('one failing job does not stop the rest', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const jobBroken = makeJob({ id: 'job-broken' })
        const jobOk = makeJob({ id: 'job-ok', generationId: 'gen-ok' })
        setupServer({
            unclaimed: [jobBroken, jobOk],
            journals: { 'job-ok': OPENAI_SSE },
            streamStatus: { 'job-broken': 500 }, // journal unreachable → job left unclaimed
        })

        await recovery.recoverModelJobs()

        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].generationInfo.generationId).toBe('gen-ok')
    })

    test('re-runs on a later trigger without duplicating the recovered message', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        // The server still lists it as unclaimed (e.g. the claim never landed),
        // so the second pass sees the same job again.
        const { calls } = setupServer({ unclaimed: [makeJob()], journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverModelJobs()
        const callCount = calls.length
        await recovery.recoverModelJobs()

        expect(calls.length).toBeGreaterThan(callCount) // ran again, not once-guarded
        expect(chat.message).toHaveLength(1)            // filled, never duplicated
        expect(chat.message[0].data).toBe('Hello')
    })

    test('concurrent callers collapse onto one in-flight pass', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        const { calls } = setupServer({ unclaimed: [], active: [] })

        await Promise.all([recovery.recoverModelJobs(), recovery.recoverModelJobs()])

        expect(calls.filter((c) => c.url === '/api/model-jobs?unclaimed=1')).toHaveLength(1)
    })

    test('unreachable job API is a silent no-op', async () => {
        const { recovery } = await loadModules()
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch') }))
        await expect(recovery.recoverModelJobs()).resolves.toBeUndefined()
    })

    test('a failed pass retries with backoff and recovers once the network is back', async () => {
        // The field failure this covers: visibilitychange fires the moment the
        // tab resumes, but the radio needs a few more seconds — the pass dies
        // on an unreachable job API and, without a retry, the finished job
        // sits unclaimed until the NEXT return.
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch') }))
        await recovery.recoverModelJobs()
        expect(chat.message).toHaveLength(0)

        // Network is back before the first retry fires.
        setupServer({ unclaimed: [makeJob()], active: [], journals: { 'job-1': OPENAI_SSE } })
        await vi.advanceTimersByTimeAsync(3000)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello')
    })

    test('a swallowed per-job failure still schedules a retry (list ok, journal down)', async () => {
        // The list fetch can succeed while the journal read dies (network came
        // back mid-pass). The per-job catch keeps the pass alive, but the
        // failure must still count against the retry budget — otherwise the
        // job sits unclaimed until the next return.
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const behavior: ServerBehavior = {
            unclaimed: [makeJob()],
            active: [],
            journals: { 'job-1': OPENAI_SSE },
            streamStatus: { 'job-1': 503 },
        }
        setupServer(behavior)
        await recovery.recoverModelJobs()
        expect(chat.message).toHaveLength(0)

        delete behavior.streamStatus!['job-1'] // journal reachable again
        await vi.advanceTimersByTimeAsync(3000)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello')
    })

    test('discovery retries are bounded, not an open-ended poll', async () => {
        const { recovery } = await loadModules()
        const failing = vi.fn(async (..._args: unknown[]) => { throw new TypeError('Failed to fetch') })
        vi.stubGlobal('fetch', failing)
        await recovery.recoverModelJobs()
        await vi.advanceTimersByTimeAsync(60 * 60 * 1000)
        // Initial pass + 3 bounded retries, each listing the snapshot once.
        const passes = failing.mock.calls.filter((c) => String(c[0]) === '/api/model-jobs?snapshot=1')
        expect(passes).toHaveLength(4)
    })
})

// --- pending sends ----------------------------------------------------------

describe('pending-send evaluation', () => {
    // createdAt defaults past the min-age gate so scenarios evaluate.
    const record = (over: Record<string, unknown> = {}) =>
        ({ chatId: 'chat-1', generationId: 'gen-1', ownerCharId: 'cha-1', userMessageId: 'u-1', createdAt: Date.now() - 10 * 60 * 1000, ...over }) as any

    test('flags a chat whose send died pre-response (last message is the user turn)', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})

        await recovery.evaluatePendingSend(record(), [])

        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
        // The record survives until the resume path CLAIMS it — a reload must
        // not evaporate the resume.
        expect(calls.some(c => c.method === 'DELETE')).toBe(false)
    })

    test('a record younger than the min age is left alone (send may still be running)', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})

        await recovery.evaluatePendingSend(record({ createdAt: Date.now() - 30_000 }), [])

        expect(get(pending.resumableSends).size).toBe(0)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })

    test('a LIVE generation on the chat means the record protects an in-flight send — untouched', async () => {
        const { recovery, pending, genState } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})
        genState.startGeneration('chat-1', 'gen-1', 'live')

        await recovery.evaluatePendingSend(record(), [])

        expect(get(pending.resumableSends).size).toBe(0)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
        genState.endGeneration('chat-1')
    })

    test('a send whose message landed (matching generationId) is concluded — no flag', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [
            { role: 'user', chatId: 'u-1', data: 'hello?' },
            { role: 'char', data: 'answer', generationInfo: { generationId: 'gen-1' } },
        ] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.evaluatePendingSend(record(), [])
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('concluded records are cleared server-side', async () => {
        const { recovery } = await loadModules()
        const chat = makeChat({ message: [
            { role: 'user', chatId: 'u-1', data: 'hello?' },
            { role: 'char', data: 'answer', generationInfo: { generationId: 'gen-1' } },
        ] })
        mocks.db.characters = [makeChar(chat)]
        const { calls } = setupServer({})
        const rec = record()

        await recovery.evaluatePendingSend(rec, [])
        // clear goes through the per-chat op chain (async) — wait for it
        await vi.waitFor(() => {
            expect(calls).toContainEqual({ url: `/api/pending-sends/chat-1?generationId=gen-1&ownerCharId=cha-1&userMessageId=u-1&createdAt=${rec.createdAt}`, method: 'DELETE' })
        })
    })

    test('a chat with a live/unclaimed job is left to job recovery — no flag', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({})

        await recovery.evaluatePendingSend(record(), [{ id: 'j-1', chatId: 'chat-1', ownerCharId: 'cha-1', generationId: 'gen-1', status: 'done' }])
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('anything after the user turn (reply, error block) means concluded — no flag', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [
            { role: 'user', chatId: 'u-1', data: 'hello?' },
            { role: 'char', data: '```risuerror\nboom\n```' }, // no generationInfo
        ] })
        mocks.db.characters = [makeChar(chat)]
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        mocks.fetchChatFromServer.mockResolvedValueOnce(chat)
        setupServer({})

        await recovery.evaluatePendingSend(record(), [])
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('missing chat clears only after authoritative refresh confirms absence (#phase12)', async () => {
        const { recovery, pending } = await loadModules()
        mocks.db.characters = []
        const { calls } = setupServer({})

        // No refresher registered -> defers without deleting
        await recovery.evaluatePendingSend(record(), [])
        expect(get(pending.resumableSends).size).toBe(0)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)

        // With refresher confirming server root still lacks chat and server body 404s -> clears server-side
        const rec = record()
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        await recovery.evaluatePendingSend(rec, [])
        expect(get(pending.resumableSends).size).toBe(0)
        await vi.waitFor(() => {
            expect(calls).toContainEqual({ url: `/api/pending-sends/chat-1?generationId=gen-1&ownerCharId=cha-1&userMessageId=u-1&createdAt=${rec.createdAt}`, method: 'DELETE' })
        })
    })

    test('discovery evaluates pending sends after job passes and notifies once', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({ pendingSends: [record()] })

        await recovery.recoverModelJobs()

        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
        expect(mocks.notifyInfo).toHaveBeenCalledTimes(1)
        expect(String(mocks.notifyInfo.mock.calls[0][0])).toContain('Rina') // names the chat

        // Second discovery (tab return): flag still unconsumed, record still
        // listed — but the user already saw the notice. No re-toast.
        await recovery.recoverModelJobs()
        expect(mocks.notifyInfo).toHaveBeenCalledTimes(1)
    })

    test('a pending send whose chat has an ACTIVE job attaches instead of flagging', async () => {
        const { recovery, pending, genState } = await loadModules()
        const chat = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'hello?' }] })
        mocks.db.characters = [makeChar(chat)]
        setupServer({
            active: [makeJob({ status: 'running' })],
            pendingSends: [record()],
        })

        await recovery.recoverModelJobs()

        expect(get(pending.resumableSends).size).toBe(0)          // job recovery owns it
        expect(genState.isChatGenerating('chat-1')).toBe(true)    // reattached as background
    })
})

// --- running jobs -----------------------------------------------------------

describe('attachRunningJob', () => {
    test('holds the send guard, shows a background status, and slots in on poll completion', async () => {
        const { recovery, genState, status } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({
            journals: { 'job-1': OPENAI_SSE },
            jobStates: { 'job-1': [makeJob({ status: 'running' }), makeJob({ status: 'done' })] },
        })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        // Guard held + background status published immediately.
        expect(genState.isChatGenerating('chat-1')).toBe(true)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('background')

        // First poll: still running.
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)
        expect(genState.isChatGenerating('chat-1')).toBe(true)

        // Second poll: done → slot-in, guard released, status terminal.
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS)
        expect(chat.message).toHaveLength(1)
        expect(chat.message[0].data).toBe('Hello')
        expect(genState.isChatGenerating('chat-1')).toBe(false)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('done')
        status.stopStatusTimer()
    })

    test('a second attach of the same job does not start a second poll loop', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({
            journals: { 'job-1': OPENAI_SSE },
            jobStates: { 'job-1': [makeJob({ status: 'done' })] },
        })

        // Two returns to the tab in a row → discovery runs twice on one job.
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)
        expect(chat.message).toHaveLength(1) // one poll loop → one slot-in
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })

    test('skips a chat whose LIVE send still owns the generation', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        setupServer({ jobStates: { 'job-1': [makeJob({ status: 'done' })] } })

        // Returning to the tab mid-generation: the live send is still streaming.
        genState.startGeneration('chat-1', 'gen-1', 'live')
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)
        // The live generation keeps its guard; no background takeover, no slot-in.
        expect(genState.isChatGenerating('chat-1')).toBe(true)
        expect(get(genState.generationStates).get('chat-1')?.kind).toBe('live')
        expect(chat.message).toHaveLength(0)
    })

    test('a 404 during polling (job aborted elsewhere) releases the guard as aborted', async () => {
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        setupServer({}) // no jobStates → GET /:id replies 404

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 50)

        expect(genState.isChatGenerating('chat-1')).toBe(false)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('aborted')
        status.stopStatusTimer()
    })

    test('registers as background: doingChat stays false and endAllGenerations preserves the guard', async () => {
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        setupServer({ jobStates: { 'job-1': [makeJob({ status: 'running' })] } })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        expect(genState.isChatGenerating('chat-1')).toBe(true)
        expect(get(genState.generationStates).get('chat-1')?.kind).toBe('background')
        expect(get(genState.doingChat)).toBe(false) // must not lock the global send UI
        genState.endAllGenerations() // DevTool/multisend cleanup writes
        expect(genState.isChatGenerating('chat-1')).toBe(true) // guard survives
        status.stopStatusTimer()
    })

    test('Stop on a reattached job cancels it and releases guard + status', async () => {
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        const { calls } = setupServer({ jobStates: { 'job-1': [makeJob({ status: 'running' })] } })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        expect(genState.abortGeneration('chat-1')).toBe(true)
        await vi.advanceTimersByTimeAsync(0)

        expect(calls).toContainEqual({ method: 'POST', url: '/api/model-jobs/job-1/cancel' })
        expect(calls.some(c => c.method === 'DELETE')).toBe(false)
        expect(genState.isChatGenerating('chat-1')).toBe(false)
        expect(get(status.requestStatuses).get('gen-1')?.phase).toBe('aborted')

        // Poll loop stopped: no further status GETs after the next interval.
        const getsBefore = calls.filter((c) => c.method === 'GET' && c.url === '/api/model-jobs/job-1').length
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS * 2)
        const getsAfter = calls.filter((c) => c.method === 'GET' && c.url === '/api/model-jobs/job-1').length
        expect(getsAfter).toBe(getsBefore)
        status.stopStatusTimer()
    })

    test('poll deadline with the status endpoint unreachable gives up silently', async () => {
        const { recovery, genState, status } = await loadModules()
        mocks.db.characters = [makeChar(makeChat())]
        const { claims } = setupServer({ jobStatusUnreachable: true })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_DEADLINE_MS + recovery.JOB_POLL_MAX_MS * 2)

        expect(genState.isChatGenerating('chat-1')).toBe(false)          // guard released
        expect(get(status.requestStatuses).has('gen-1')).toBe(false)     // entry dismissed, no failure toast
        expect(claims()).toEqual([])                                      // not claimed → next boot recovers
        status.stopStatusTimer()
    })
})

describe('terminal recovery races', () => {
    test.each([true, false])('uses atomic discovery when supported (%s) and active-first fallback on legacy servers', async atomic => {
        const { recovery } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const sets = { active: [makeJob({ status: 'running' })], unclaimed: [makeJob()] }
        const { calls } = setupServer({ ...sets, snapshot: atomic ? sets : undefined, journals: { 'job-1': OPENAI_SSE } })
        await recovery.recoverModelJobs()
        const queries = calls.filter(c => c.url.startsWith('/api/model-jobs?')).map(c => c.url)
        expect(queries).toEqual(atomic ? ['/api/model-jobs?snapshot=1']
            : ['/api/model-jobs?snapshot=1', '/api/model-jobs?active=1', '/api/model-jobs?unclaimed=1'])
        expect(chat.message.map(m => m.data)).toEqual(['Hello'])
    })

    test('coalesces discovery and a terminal poll while the journal is stalled', async () => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        let release!: () => void
        const journalGate = new Promise<void>(resolve => { release = resolve })
        const { calls, claims } = setupServer({ journalGate, snapshot: { active: [], unclaimed: [makeJob()] },
            journals: { 'job-1': OPENAI_SSE }, jobStates: { 'job-1': [makeJob()] } })
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        const discovery = recovery.recoverModelJobs()
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_INITIAL_MS + 1)
        expect(calls).toContainEqual({ url: '/api/model-jobs/job-1', method: 'GET' })
        expect(calls.filter(c => c.url.endsWith('/stream'))).toHaveLength(1)
        expect(chat.message).toHaveLength(0)
        release()
        await discovery
        await vi.advanceTimersByTimeAsync(0)
        expect(chat.message.map(m => m.data)).toEqual(['Hello'])
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })

    test.each([200, 404, 405])('Stop racing completion recovers the finished journal (cancel HTTP %i)', async cancelStatus => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { calls, claims } = setupServer({ cancel: { status: cancelStatus, body: { status: 'done', aborted: false } },
            journals: { 'job-1': OPENAI_SSE }, jobStates: { 'job-1': [makeJob()] } })
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        expect(genState.requestStop({ chatKey: 'chat-1', generationId: 'gen-1' })).toBe('requested')
        await vi.advanceTimersByTimeAsync(0)
        expect(calls).toContainEqual({ url: '/api/model-jobs/job-1/cancel', method: 'POST' })
        expect(calls.some(c => c.method === 'DELETE')).toBe(false)
        expect(chat.message.map(m => m.data)).toEqual(['Hello'])
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })

    test.each([404, 405])('Stop on a running job when cancel returns HTTP %i never deletes and still recovers on done', async cancelStatus => {
        const { recovery, genState } = await loadModules()
        const chat = makeChat()
        mocks.db.characters = [makeChar(chat)]
        const { calls, claims } = setupServer({
            cancel: { status: cancelStatus, body: {} },
            journals: { 'job-1': OPENAI_SSE },
            jobStates: { 'job-1': [makeJob({ status: 'running' }), makeJob({ status: 'done' })] },
        })
        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        expect(genState.requestStop({ chatKey: 'chat-1', generationId: 'gen-1' })).toBe('requested')
        await vi.advanceTimersByTimeAsync(0)
        // Next poll sees the job complete and recovers it without issuing DELETE.
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS * 2)
        expect(calls).toContainEqual({ url: '/api/model-jobs/job-1/cancel', method: 'POST' })
        expect(calls.some(c => c.method === 'DELETE')).toBe(false)
        expect(chat.message.map(m => m.data)).toEqual(['Hello'])
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })

    test.each(['pending', 'partial', 'legacy marker', 'legacy'])('replays a %s continuation after its prefix and publishes unread only after persistence', async (state) => {
        const { recovery } = await loadModules()
        const { unreadReplies } = await import('../../status/replyActivity')
        const { getUnreadReply } = await import('../../status/replyActivity')
        const original = state === 'pending' ? 'Before: ' : 'Before: Hel'
        const link = { generationId: 'gen-1', prefix: 'Before: ' }
        const reply = { role: 'char' as const, data: original, chatId: 'original-message',
            swipes: ['Other answer', original], swipeId: 1 }
        const appliedFingerprint = state === 'partial' ? replyFingerprint(reply) : undefined
        const chat = makeChat({ message: [{ ...reply,
            pendingContinuation: state === 'pending' ? link : undefined,
            pendingContinuations: state === 'partial' || state === 'legacy marker' ? [{ ...link, applied: true, appliedFingerprint }] : undefined,
            generationInfo: state === 'pending' ? { generationId: 'original-generation' } : { generationId: 'gen-1', continuationPrefix: 'Before: ' } }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })
        let release!: () => void
        const saving = new Promise<void>(resolve => {
            mocks.saveChatToServer.mockImplementationOnce(() => new Promise<void>(finish => { release = finish; resolve() }))
        })
        const recovered = recovery.recoverTerminalJob(makeJob() as any)
        await saving
        expect(chat.message[0].data).toBe(original)
        const sent = mocks.saveChatToServer.mock.calls[0][3].message[0]
        expect([sent.chatId, sent.data]).toEqual(['original-message', 'Before: Hello'])
        expect(sent.swipes).toEqual(['Other answer', 'Before: Hello'])
        expect(sent.generationInfo?.generationId).toBe('gen-1')
        expect(findPendingContinuation(sent, 'gen-1')).toEqual(state === 'legacy' ? undefined : {
            ...link, applied: true, appliedFingerprint: replyFingerprint({ ...reply, data: 'Before: Hello' }),
        })
        expect(get(unreadReplies).size).toBe(0)
        expect(claims()).toEqual([])
        release()
        await recovered
        expect(findPendingContinuation(chat.message[0], 'gen-1')).toBeUndefined()
        expect(getUnreadReply(get(unreadReplies), { chaId: 'cha-1', chatId: 'chat-1' })).toMatchObject({ chaId: 'cha-1', messageId: 'original-message', runId: 'gen-1' })
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['edited text', 'changed swipe'])('keeps %s when recovering an applied continuation', async (change) => {
        const { recovery } = await loadModules()
        const { unreadReplies } = await import('../../status/replyActivity')
        const partial = { role: 'char' as const, data: 'Before: Hel', swipeId: 1 }
        const reply = { ...partial, chatId: 'original-message',
            data: change === 'edited text' ? 'Edited' : partial.data,
            swipeId: change === 'changed swipe' ? 0 : 1,
            swipes: change === 'changed swipe' ? [partial.data, partial.data] : ['Other answer', 'Edited'],
            generationInfo: { generationId: 'gen-1', continuationPrefix: 'Before: ' } }
        const chat = makeChat({ message: [{ ...structuredClone(reply), pendingContinuations: [{
            generationId: 'gen-1', prefix: 'Before: ', applied: true, appliedFingerprint: replyFingerprint(partial),
        }] }] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toEqual([reply])
        expect(get(unreadReplies).size).toBe(0)
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['done', 'failed'])('leaves the old model and request ID on recovery of a %s continuation without new text', async (status) => {
        const { recovery } = await loadModules()
        const original = { role: 'char' as const, chatId: 'original-message', data: 'Before: ',
            generationInfo: { generationId: 'original-generation', model: 'Original model' },
            pendingContinuation: { generationId: 'gen-1', prefix: 'Before: ' } }
        const chat = makeChat({ message: [structuredClone(original)] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': 'data: [DONE]\n\n' } })

        await recovery.recoverTerminalJob(makeJob({ status }) as any)

        expect(chat.message).toEqual([{ role: original.role, chatId: original.chatId, data: original.data, generationInfo: original.generationInfo }])
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test.each(['discarded', 'applied'])('claims an older %s continuation while preserving the other job link', async (state) => {
        const { recovery } = await loadModules()
        const later = { generationId: 'later-job', prefix: 'Before: ' }
        const original = { role: 'char' as const, chatId: 'original-message', data: 'Before: ',
            generationInfo: { generationId: 'later-generation' },
            pendingContinuations: [{ generationId: 'gen-1', prefix: 'Before: ', [state]: true }, later] }
        const chat = makeChat({ message: [structuredClone(original)] })
        mocks.db.characters = [makeChar(chat)]
        const { claims } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob() as any)

        expect(chat.message).toEqual([{ ...original, pendingContinuations: [later] }])
        expect(claims()).toEqual(['/api/model-jobs/job-1/claim'])
    })

    test('missing chat refreshes database first and slots reply when chat appears instead of claiming missing-chat', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat({ id: 'other-chat' }))]
        const refreshMock = vi.fn(async () => {
            mocks.db.characters.push({
                chaId: 'cha-2',
                name: 'Mira',
                type: 'character',
                chatPage: 0,
                reloadKeys: 0,
                chats: [makeChat({ id: 'chat-synced' })],
            })
            return true
        })
        recovery.registerRecoveryDatabaseRefresher(refreshMock)
        const { calls, claims } = setupServer({ journals: { 'job-synced': OPENAI_SSE } })

        await recovery.recoverTerminalJob(makeJob({ id: 'job-synced', chatId: 'chat-synced', ownerCharId: 'cha-2' }) as any)

        expect(refreshMock).toHaveBeenCalledTimes(1)
        expect(mocks.db.characters[1].chats[0].message.map((m: any) => m.data)).toEqual(['Hello'])
        expect(mocks.saveChatToServer).toHaveBeenCalledTimes(2)
        expect(claims()).toEqual(['/api/model-jobs/job-synced/claim'])
        expect(calls.some((c) => c.body?.includes('missing-chat'))).toBe(false)
    })

    test('missing chat refuses missing-chat claim when database refresher fails or is unregistered', async () => {
        const { recovery } = await loadModules()
        mocks.db.characters = [makeChar(makeChat({ id: 'other-chat' }))]
        const { calls } = setupServer({ journals: { 'job-1': OPENAI_SSE } })

        await expect(recovery.recoverTerminalJob(makeJob() as any)).rejects.toThrow(/No database refresher registered/)
        expect(calls.some((c) => c.url.endsWith('/claim'))).toBe(false)

        recovery.registerRecoveryDatabaseRefresher(async () => false)
        await expect(recovery.recoverTerminalJob(makeJob() as any)).rejects.toThrow(/Database refresh failed/)
        expect(calls.some((c) => c.url.endsWith('/claim'))).toBe(false)
    })

    test('releaseJobsForDeletedChat persists deletion intent across failures and reloads and drains on discovery', async () => {
        const storage = new Map<string, string>()
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: (k: string, v: string) => { storage.set(k, v) },
            removeItem: (k: string) => { storage.delete(k) },
        })
        const { recovery } = await loadModules()
        recovery.resetPendingDeletedChats()

        // 1) Transient list failure keeps intent persisted.
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
            const url = String(input)
            if (url.startsWith('/api/model-jobs')) return new Response('err', { status: 500 })
            throw new Error(`unexpected ${url}`)
        }))
        await recovery.releaseJobsForDeletedChat('chat-del', 'cha-del')
        expect(storage.size).toBe(1)

        // 2) Simulated reload recovers persisted intent; active job + failed 500 claim keep intent persisted.
        const mod2 = await loadModules()
        mod2.recovery.registerRecoveryDatabaseRefresher(async () => true)
        let phase: 'running-and-fail' | 'acked' = 'running-and-fail'
        const claimBodies: any[] = []
        const seenCalls: { method: string; url: string }[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            seenCalls.push({ method, url })
            if (url === '/api/model-jobs?snapshot=1') {
                return new Response(JSON.stringify({
                    active: phase === 'running-and-fail' ? [makeJob({ id: 'j-run', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'running' })] : [],
                    unclaimed: phase === 'running-and-fail'
                        ? [makeJob({ id: 'j-done', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'done' })]
                        : [
                            makeJob({ id: 'j-done', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'done' }),
                            makeJob({ id: 'j-run', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'done' }),
                        ],
                }), { status: 200 })
            }
            if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
            if (url.endsWith('/claim') && method === 'POST') {
                claimBodies.push({ url, body: init?.body ? JSON.parse(String(init.body)) : null })
                if (phase === 'running-and-fail') return new Response('{"error":"io"}', { status: 500 })
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        await mod2.recovery.recoverModelJobs()
        expect(claimBodies).toEqual([{ url: '/api/model-jobs/j-done/claim', body: { reason: 'chat-deleted', ownerCharId: 'cha-del' } }])
        expect(seenCalls.some((c) => c.method === 'GET' && c.url === '/api/model-jobs/j-run')).toBe(false)
        expect(storage.size).toBe(1)

        // 3) Next pass succeeds on both jobs -> clears persisted deletion intent cleanly.
        phase = 'acked'
        await mod2.recovery.recoverModelJobs()
        expect(claimBodies.slice(1)).toEqual([
            { url: '/api/model-jobs/j-done/claim', body: { reason: 'chat-deleted', ownerCharId: 'cha-del' } },
            { url: '/api/model-jobs/j-run/claim', body: { reason: 'chat-deleted', ownerCharId: 'cha-del' } },
        ])
        expect(storage.size).toBe(0)
    })

    test('pendingDeletedChats stays authoritative in memory when localStorage setItem/removeItem fail', async () => {
        const storage = new Map<string, string>([
            ['pocketrisu.pendingDeletedChats.v1', JSON.stringify([{ chatId: 'chat-stale', ownerCharId: 'cha-stale' }])],
        ])
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: () => { throw new Error('QuotaExceededError') },
            removeItem: () => { throw new Error('removeItem failed') },
        })
        const { recovery } = await loadModules()
        recovery.registerRecoveryDatabaseRefresher(async () => true)

        let phase: 'fail' | 'ack-stale' | 'post-clear' = 'fail'
        const claims: any[] = []
        const gets: string[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (method === 'GET') gets.push(url)
            if (url === '/api/model-jobs?snapshot=1') {
                if (phase === 'fail') {
                    return new Response(JSON.stringify({
                        active: [makeJob({ id: 'j-run', chatId: 'chat-mem', ownerCharId: 'cha-mem', status: 'running' })],
                        unclaimed: [makeJob({ id: 'j-stale', chatId: 'chat-stale', ownerCharId: 'cha-stale', status: 'done' })],
                    }), { status: 200 })
                }
                if (phase === 'ack-stale') {
                    return new Response(JSON.stringify({
                        active: [],
                        unclaimed: [makeJob({ id: 'j-stale', chatId: 'chat-stale', ownerCharId: 'cha-stale', status: 'done' })],
                    }), { status: 200 })
                }
                return new Response(JSON.stringify({
                    active: [],
                    unclaimed: [makeJob({ id: 'j-new', chatId: 'chat-stale', ownerCharId: 'cha-stale', status: 'done' })],
                }), { status: 200 })
            }
            if (url.startsWith('/api/model-jobs') && method === 'GET' && !url.includes('snapshot') && !url.endsWith('/stream')) {
                return new Response(JSON.stringify({ active: [], unclaimed: [] }), { status: 500 })
            }
            if (url === '/api/model-jobs/j-new/stream') {
                return new Response(OPENAI_SSE, { status: 200 })
            }
            if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
            if (url.endsWith('/claim') && method === 'POST') {
                claims.push({ url, body: init?.body ? JSON.parse(String(init.body)) : null })
                if (phase === 'fail') return new Response('err', { status: 500 })
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        // Delete chat-mem while setItem throws -> memory retains chat-mem across recovery even though storage still holds stale entry.
        await recovery.releaseJobsForDeletedChat('chat-mem', 'cha-mem')
        await recovery.recoverModelJobs()
        expect(gets.some((u) => u === '/api/model-jobs/j-run')).toBe(false)
        expect(claims).toEqual([{ url: '/api/model-jobs/j-stale/claim', body: { reason: 'chat-deleted', ownerCharId: 'cha-stale' } }])

        // Claim j-stale -> clear fails removeItem + setItem, marking storage dirty; stale entry must NOT resurrect next pass.
        phase = 'ack-stale'
        await recovery.recoverModelJobs()
        expect(claims[1]).toEqual({ url: '/api/model-jobs/j-stale/claim', body: { reason: 'chat-deleted', ownerCharId: 'cha-stale' } })

        phase = 'post-clear'
        const chatRestored = makeChat({ id: 'chat-stale' })
        mocks.db.characters = [{
            chaId: 'cha-stale',
            name: 'Restored',
            type: 'character',
            chatPage: 0,
            reloadKeys: 0,
            chats: [chatRestored],
        }]
        await recovery.recoverModelJobs()
        expect(chatRestored.message).toHaveLength(1)
        expect(claims[2]).toEqual({ url: '/api/model-jobs/j-new/claim', body: null })
    })

    test('mid-pass deletion aborts running attachment and switches in-flight terminal recovery to chat-deleted', async () => {
        const { recovery } = await loadModules()
        recovery.resetPendingDeletedChats()
        const chat1 = makeChat({ id: 'chat-1' })
        const chatB = makeChat({ id: 'chat-b' })
        mocks.db.characters = [{
            chaId: 'cha-1',
            name: 'A',
            type: 'character',
            chatPage: 0,
            reloadKeys: 0,
            chats: [chat1, chatB],
        }]

        let releaseStream!: () => void
        const streamGate = new Promise<void>((resolve) => { releaseStream = resolve })
        let streamEntered!: () => void
        const streamStarted = new Promise<void>((resolve) => { streamEntered = resolve })
        const fetched: string[] = []
        const claims: any[] = []

        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            fetched.push(`${method} ${url}`)
            if (url === '/api/model-jobs?snapshot=1') {
                return new Response(JSON.stringify({
                    active: [makeJob({ id: 'j-b', chatId: 'chat-b', ownerCharId: 'cha-1', status: 'running' })],
                    unclaimed: [makeJob({ id: 'j-term', chatId: 'chat-1', ownerCharId: 'cha-1', status: 'done' })],
                }), { status: 200 })
            }
            if (url === '/api/model-jobs/j-term/stream') {
                streamEntered()
                await streamGate
                return new Response(OPENAI_SSE, { status: 200 })
            }
            if (url.startsWith('/api/model-jobs?chatId=')) {
                return new Response(JSON.stringify({ active: [], unclaimed: [] }), { status: 200 })
            }
            if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
            if (url.endsWith('/claim') && method === 'POST') {
                claims.push({ url, body: init?.body ? JSON.parse(String(init.body)) : null })
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        const runPromise = recovery.recoverModelJobs()
        await streamStarted
        await recovery.releaseJobsForDeletedChat('chat-b', 'cha-1')
        releaseStream()
        await runPromise

        expect(chat1.message).toHaveLength(1)
        expect(claims).toEqual([{ url: '/api/model-jobs/j-term/claim', body: null }])
        expect(fetched.some((c) => c === 'GET /api/model-jobs/j-b')).toBe(false)

        // Subcase B: deleting chat-c while recoverTerminalJob awaits refreshDatabaseHook switches to chat-deleted.
        let releaseRefresh!: () => void
        const refreshGate = new Promise<void>((resolve) => { releaseRefresh = resolve })
        let refreshEntered!: () => void
        const refreshStarted = new Promise<void>((resolve) => { refreshEntered = resolve })
        mocks.saveChatToServer.mockClear()
        recovery.registerRecoveryDatabaseRefresher(async () => {
            refreshEntered()
            await refreshGate
            return true
        })

        const termClaims: any[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs/j-c/stream') return new Response(OPENAI_SSE, { status: 200 })
            if (url.startsWith('/api/model-jobs?chatId=')) return new Response(JSON.stringify({ active: [], unclaimed: [] }), { status: 200 })
            if (url.endsWith('/claim') && method === 'POST') {
                termClaims.push({ url, body: init?.body ? JSON.parse(String(init.body)) : null })
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        const termPromise = recovery.recoverTerminalJob(makeJob({ id: 'j-c', chatId: 'chat-c', ownerCharId: 'cha-c', status: 'done' }) as any)
        await refreshStarted
        await recovery.releaseJobsForDeletedChat('chat-c', 'cha-c')
        releaseRefresh()
        await termPromise

        expect(mocks.saveChatToServer).not.toHaveBeenCalled()
        expect(termClaims).toEqual([{ url: '/api/model-jobs/j-c/claim', body: { reason: 'chat-deleted', ownerCharId: 'cha-c' } }])
    })

    test('missing-chat and polled terminal claim failures schedule discovery retry with backoff', async () => {
        // 1) missing-chat claim failure during recoverModelJobs schedules retry
        {
            const { recovery } = await loadModules()
            recovery.resetPendingDeletedChats()
            mocks.db.characters = []
            recovery.registerRecoveryDatabaseRefresher(async () => true)
            let missAttempt = 0
            vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
                const url = String(input)
                const method = init?.method ?? 'GET'
                if (url === '/api/model-jobs?snapshot=1') {
                    return new Response(JSON.stringify({
                        active: [],
                        unclaimed: [makeJob({ id: 'j-miss', chatId: 'gone', ownerCharId: 'cha-gone', status: 'done' })],
                    }), { status: 200 })
                }
                if (url === '/api/model-jobs/j-miss/stream') return new Response(OPENAI_SSE, { status: 200 })
                if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
                if (url === '/api/model-jobs/j-miss/claim' && method === 'POST') {
                    missAttempt += 1
                    if (missAttempt === 1) return new Response('err', { status: 500 })
                    return new Response('{"claimed":true}', { status: 200 })
                }
                throw new Error(`unexpected ${method} ${url}`)
            }))

            await recovery.recoverModelJobs()
            expect(missAttempt).toBe(1)
            await vi.advanceTimersByTimeAsync(3100)
            expect(missAttempt).toBe(2)
        }

        // 2) ordinary terminal claim failure after poll transition schedules discovery retry
        {
            const { recovery } = await loadModules()
            recovery.resetPendingDeletedChats()
            const chat1 = makeChat({ id: 'chat-1' })
            mocks.db.characters = [makeChar(chat1)]
            let pollAttempt = 0
            let settledOnRetry = false
            vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
                const url = String(input)
                const method = init?.method ?? 'GET'
                if (url === '/api/model-jobs?snapshot=1') {
                    return new Response(JSON.stringify(
                        pollAttempt === 0
                            ? { active: [makeJob({ id: 'j-poll', status: 'running' })], unclaimed: [] }
                            : { active: [], unclaimed: settledOnRetry ? [] : [makeJob({ id: 'j-poll', status: 'done' })] },
                    ), { status: 200 })
                }
                if (url === '/api/model-jobs/j-poll' && method === 'GET') {
                    return new Response(JSON.stringify(makeJob({ id: 'j-poll', status: 'done' })), { status: 200 })
                }
                if (url === '/api/model-jobs/j-poll/stream') return new Response(OPENAI_SSE, { status: 200 })
                if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
                if (url === '/api/model-jobs/j-poll/claim' && method === 'POST') {
                    pollAttempt += 1
                    if (pollAttempt === 1) return new Response('err', { status: 500 })
                    settledOnRetry = true
                    return new Response('{"claimed":true}', { status: 200 })
                }
                throw new Error(`unexpected ${method} ${url}`)
            }))

            await recovery.recoverModelJobs()
            await vi.advanceTimersByTimeAsync(3100)
            expect(pollAttempt).toBe(1)
            await vi.advanceTimersByTimeAsync(3100)
            expect(pollAttempt).toBe(2)
        }
    })

    test('preserves deletion intent when all job listings return 400 and drains after auth recovery (#phase10)', async () => {
        const storage = new Map<string, string>()
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: (k: string, v: string) => { storage.set(k, v) },
            removeItem: (k: string) => { storage.delete(k) },
        })
        const { recovery } = await loadModules()
        recovery.resetPendingDeletedChats()

        let authed = false
        const claims: any[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs?snapshot=1') {
                if (!authed) return new Response('{"error":"No auth header"}', { status: 400 })
                return new Response(JSON.stringify({
                    active: [],
                    unclaimed: [makeJob({ id: 'j-400', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'done' })],
                }), { status: 200 })
            }
            if (url.startsWith('/api/model-jobs?') && !url.includes('snapshot')) {
                if (!authed) return new Response('{"error":"No auth header"}', { status: 400 })
                return new Response(JSON.stringify({ jobs: [] }), { status: 200 })
            }
            if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
            if (url === '/api/model-jobs/j-400/claim' && method === 'POST') {
                claims.push(init?.body ? JSON.parse(String(init.body)) : null)
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        await recovery.releaseJobsForDeletedChat('chat-del', 'cha-del')
        expect(storage.size).toBe(1)

        authed = true
        await recovery.recoverModelJobs()
        expect(claims).toEqual([{ reason: 'chat-deleted', ownerCharId: 'cha-del' }])
        expect(storage.size).toBe(0)
    })

    test('carries ownerCharId on deleted claim and preserves true-owner recovery on CLAIM_OWNER_MISMATCH (#phase10)', async () => {
        const storage = new Map<string, string>()
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: (k: string, v: string) => { storage.set(k, v) },
            removeItem: (k: string) => { storage.delete(k) },
        })
        const { recovery } = await loadModules()
        recovery.resetPendingDeletedChats()

        const chatB = makeChat({ id: 'dup' })
        // Empty local DB when A deletes local dup -> sends ownerCharId:'A', server replies 409 CLAIM_OWNER_MISMATCH, and B's job still delivers on next sync.
        mocks.db.characters = []
        const claims: any[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs?snapshot=1') {
                return new Response(JSON.stringify({
                    active: [],
                    unclaimed: [makeJob({ id: 'j-b-ownerless', chatId: 'dup', ownerCharId: undefined, status: 'done' })],
                }), { status: 200 })
            }
            if (url === '/api/model-jobs/j-b-ownerless/stream') return new Response(OPENAI_SSE, { status: 200 })
            if (url.startsWith('/api/pending-sends')) return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
            if (url === '/api/model-jobs/j-b-ownerless/claim' && method === 'POST') {
                const body = init?.body ? JSON.parse(String(init.body)) : null
                claims.push(body)
                if (body?.reason === 'chat-deleted' && body?.ownerCharId === 'A') {
                    return new Response(JSON.stringify({ error: 'mismatch', code: 'CLAIM_OWNER_MISMATCH' }), { status: 409 })
                }
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        await recovery.releaseJobsForDeletedChat('dup', 'A')
        expect(claims).toEqual([{ reason: 'chat-deleted', ownerCharId: 'A' }])
        expect(storage.size).toBe(0)

        mocks.db.characters = [{ chaId: 'B', name: 'B', type: 'character', chatPage: 0, reloadKeys: 0, chats: [chatB] }]
        await recovery.recoverModelJobs()
        expect(chatB.message).toHaveLength(1)
        expect(chatB.message[0].data).toBe('Hello')
        expect(claims).toEqual([{ reason: 'chat-deleted', ownerCharId: 'A' }, null])
        expect(storage.size).toBe(0)
    })

    test('concurrent poll claim failure retry survives an overlapping successful discovery pass (#phase10)', async () => {
        const { recovery } = await loadModules()
        recovery.resetPendingDeletedChats()
        const chat1 = makeChat({ id: 'chat-1' })
        mocks.db.characters = [makeChar(chat1)]

        let snapshotCount = 0
        let claimAttempts = 0
        let settled = false
        let releasePendingSends!: () => void
        const pendingGate = new Promise<void>((resolve) => { releasePendingSends = resolve })
        let pendingEntered!: () => void
        const pendingStarted = new Promise<void>((resolve) => { pendingEntered = resolve })

        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs?snapshot=1') {
                snapshotCount += 1
                return new Response(JSON.stringify(
                    snapshotCount === 1
                        ? { active: [makeJob({ id: 'j-overlap', status: 'running' })], unclaimed: [] }
                        : { active: [], unclaimed: settled ? [] : [makeJob({ id: 'j-overlap', status: 'done' })] },
                ), { status: 200 })
            }
            if (url === '/api/model-jobs/j-overlap' && method === 'GET') {
                return new Response(JSON.stringify(makeJob({ id: 'j-overlap', status: 'done' })), { status: 200 })
            }
            if (url === '/api/model-jobs/j-overlap/stream') return new Response(OPENAI_SSE, { status: 200 })
            if (url.startsWith('/api/pending-sends')) {
                if (snapshotCount === 1) {
                    pendingEntered()
                    await pendingGate
                }
                return new Response(JSON.stringify({ pendingSends: [] }), { status: 200 })
            }
            if (url === '/api/model-jobs/j-overlap/claim' && method === 'POST') {
                claimAttempts += 1
                if (claimAttempts === 1) return new Response('err', { status: 500 })
                settled = true
                return new Response('{"claimed":true}', { status: 200 })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        const firstDiscovery = recovery.recoverModelJobs()
        await pendingStarted
        // While first discovery sits in /api/pending-sends, advance poll timer AND let the 3000ms retry timer fire DURING discovery!
        await vi.advanceTimersByTimeAsync(3100)
        expect(claimAttempts).toBe(1)
        await vi.advanceTimersByTimeAsync(3100)
        expect(snapshotCount).toBe(1)

        // Now complete the original discovery — rerunDiscoveryRequested triggers the second pass immediately without another timer step.
        releasePendingSends()
        await firstDiscovery
        await vi.advanceTimersByTimeAsync(0)
        expect(snapshotCount).toBe(2)
        expect(claimAttempts).toBe(2)
    })

    test('owner-qualified pending send for removed A never resumes in surviving B/dup or mismatched user message (#phase10)', async () => {
        const { recovery, pending } = await loadModules()
        const chatB = makeChat({
            id: 'dup',
            message: [{ role: 'user', chatId: 'uB', data: 'B question' }],
        })
        mocks.db.characters = [{ chaId: 'B', name: 'B', type: 'character', chatPage: 0, reloadKeys: 0, chats: [chatB] }]
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const { calls } = setupServer({})

        const recA = {
            chatId: 'dup',
            generationId: 'gA',
            ownerCharId: 'A',
            userMessageId: 'uA',
            createdAt: Date.now() - 10 * 60 * 1000,
        }
        await recovery.evaluatePendingSend(recA, [])

        expect(get(pending.resumableSends).size).toBe(0)
        await vi.waitFor(() => {
            expect(calls).toContainEqual({ url: `/api/pending-sends/dup?generationId=gA&ownerCharId=A&userMessageId=uA&createdAt=${recA.createdAt}`, method: 'DELETE' })
        })

        // Same owner B but different tail userMessageId also refuses resume.
        mocks.fetchChatFromServer.mockResolvedValueOnce(chatB)
        await recovery.evaluatePendingSend({
            chatId: 'dup',
            generationId: 'gB-old',
            ownerCharId: 'B',
            userMessageId: 'uB-old',
            createdAt: Date.now() - 10 * 60 * 1000,
        }, [])
        expect(get(pending.resumableSends).size).toBe(0)
    })

    test('legacy ownerless or message-less pending send never resumes in surviving B/dup and clears only exact legacy row (#phase11/#phase12/#phase13)', async () => {
        const { recovery, pending } = await loadModules()
        const chatB = makeChat({
            id: 'dup',
            message: [{ role: 'user', chatId: 'uB', data: 'B question' }],
        })
        mocks.db.characters = [{ chaId: 'B', name: 'B', type: 'character', chatPage: 0, reloadKeys: 0, chats: [chatB] }]
        const { calls } = setupServer({})
        const ts = Date.now() - 10 * 60 * 1000

        // Missing ownerCharId alone (userMessageId present)
        await recovery.evaluatePendingSend({
            chatId: 'dup',
            generationId: 'gLeg1',
            ownerCharId: null,
            userMessageId: 'uB',
            createdAt: ts,
        }, [])
        // Missing userMessageId alone (ownerCharId === 'B' present)
        await recovery.evaluatePendingSend({
            chatId: 'dup',
            generationId: 'gLeg2',
            ownerCharId: 'B',
            userMessageId: null,
            createdAt: ts,
        }, [])
        // Missing BOTH generationId and userMessageId (explicit empty strings + createdAt must match exact row)
        await recovery.evaluatePendingSend({
            chatId: 'dup',
            generationId: null,
            ownerCharId: 'B',
            userMessageId: null,
            createdAt: ts,
        }, [])

        expect(get(pending.resumableSends).size).toBe(0)
        await vi.waitFor(() => {
            expect(calls).toContainEqual({ url: `/api/pending-sends/dup?generationId=gLeg1&ownerCharId=&userMessageId=uB&createdAt=${ts}`, method: 'DELETE' })
            expect(calls).toContainEqual({ url: `/api/pending-sends/dup?generationId=gLeg2&ownerCharId=B&userMessageId=&createdAt=${ts}`, method: 'DELETE' })
            expect(calls).toContainEqual({ url: `/api/pending-sends/dup?generationId=&ownerCharId=B&userMessageId=&createdAt=${ts}`, method: 'DELETE' })
        })
    })

    test('partial job listing defers pending-send evaluation and failed pending-sends list retries (#phase11)', async () => {
        const { recovery, pending } = await loadModules()
        recovery.resetPendingDeletedChats()
        const chat1 = makeChat({ id: 'chat-1', message: [{ role: 'user', chatId: 'u1', data: 'hi' }] })
        mocks.db.characters = [makeChar(chat1)]

        let phase: 'partial' | 'pending-500' | 'healthy' = 'partial'
        let pendingCalls = 0
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
            const url = String(input)
            if (url === '/api/model-jobs?snapshot=1') {
                return phase === 'partial'
                    ? new Response(null, { status: 404 })
                    : Response.json({ active: [], unclaimed: [] })
            }
            if (url === '/api/model-jobs?active=1') return new Response(null, { status: 404 })
            if (url === '/api/model-jobs?unclaimed=1') return Response.json({ jobs: [] })
            if (url === '/api/pending-sends') {
                pendingCalls += 1
                if (phase === 'pending-500') return new Response('err', { status: 500 })
                return Response.json({
                    pendingSends: [{
                        chatId: 'chat-1',
                        generationId: 'g1',
                        ownerCharId: 'cha-1',
                        userMessageId: 'u1',
                        createdAt: Date.now() - 10 * 60 * 1000,
                    }],
                })
            }
            throw new Error(`unexpected ${url}`)
        }))

        await recovery.recoverModelJobs()
        expect(pendingCalls).toBe(0)
        expect(get(pending.resumableSends).size).toBe(0)

        phase = 'pending-500'
        await vi.advanceTimersByTimeAsync(3100)
        expect(pendingCalls).toBe(1)
        expect(get(pending.resumableSends).size).toBe(0)

        phase = 'healthy'
        await vi.advanceTimersByTimeAsync(6100)
        expect(pendingCalls).toBe(2)
        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
    })

    test('running job with pending delete watches completion automatically without manual rediscovery (#phase11)', async () => {
        const storage = new Map<string, string>()
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: (k: string, v: string) => { storage.set(k, v) },
            removeItem: (k: string) => { storage.delete(k) },
        })
        const { recovery } = await loadModules()
        recovery.resetPendingDeletedChats()
        recovery.registerRecoveryDatabaseRefresher(async () => true)

        let jobDone = false
        const claims: any[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs?snapshot=1') {
                return Response.json(
                    jobDone
                        ? { active: [], unclaimed: [makeJob({ id: 'j-watch', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'done' })] }
                        : { active: [makeJob({ id: 'j-watch', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'running' })], unclaimed: [] },
                )
            }
            if (url === '/api/model-jobs/j-watch' && method === 'GET') {
                return Response.json(makeJob({ id: 'j-watch', chatId: 'chat-del', ownerCharId: 'cha-del', status: jobDone ? 'done' : 'running' }))
            }
            if (url === '/api/pending-sends') return Response.json({ pendingSends: [] })
            if (url === '/api/model-jobs/j-watch/claim' && method === 'POST') {
                claims.push(init?.body ? JSON.parse(String(init.body)) : null)
                return Response.json({ claimed: true })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        await recovery.releaseJobsForDeletedChat('chat-del', 'cha-del')
        expect(storage.size).toBe(1)
        expect(claims).toEqual([])

        jobDone = true
        await vi.advanceTimersByTimeAsync(3100)
        expect(claims).toEqual([{ reason: 'chat-deleted', ownerCharId: 'cha-del' }])
        expect(storage.size).toBe(0)
    })

    test('same-pass recoverModelJobs delivers ownerless job to B when stale A deletion returns CLAIM_OWNER_MISMATCH (#phase11)', async () => {
        const storage = new Map<string, string>([
            ['pocketrisu.pendingDeletedChats.v1', JSON.stringify([{ chatId: 'dup', ownerCharId: 'A', at: 1 }])],
        ])
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: (k: string, v: string) => { storage.set(k, v) },
            removeItem: (k: string) => { storage.delete(k) },
        })
        const { recovery } = await loadModules()
        const chatB = makeChat({ id: 'dup', message: [] })
        mocks.db.characters = []
        recovery.registerRecoveryDatabaseRefresher(async () => {
            mocks.db.characters = [{ chaId: 'B', name: 'B', type: 'character', chatPage: 0, reloadKeys: 0, chats: [chatB] }]
            return true
        })

        const claims: any[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs?snapshot=1') {
                return Response.json({ active: [], unclaimed: [{ id: 'j-b-same-pass', chatId: 'dup', generationId: 'gB', status: 'done', streaming: true, kind: 'main' }] })
            }
            if (url === '/api/model-jobs/j-b-same-pass/stream') {
                return new Response(OPENAI_SSE, {
                    status: 200,
                    headers: { 'content-type': 'text/event-stream', 'x-model-job-upstream-status': '200' },
                })
            }
            if (url === '/api/pending-sends') return Response.json({ pendingSends: [] })
            if (url === '/api/model-jobs/j-b-same-pass/claim' && method === 'POST') {
                const body = init?.body ? JSON.parse(String(init.body)) : null
                claims.push(body)
                if (body?.reason === 'chat-deleted' && body?.ownerCharId === 'A') {
                    return new Response(JSON.stringify({ error: 'mismatch', code: 'CLAIM_OWNER_MISMATCH' }), { status: 409 })
                }
                return Response.json({ claimed: true })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        await recovery.recoverModelJobs()
        expect(chatB.message).toHaveLength(1)
        expect(chatB.message[0].data).toBe('Hello')
        expect(claims).toEqual([{ reason: 'chat-deleted', ownerCharId: 'A' }, null])
        expect(storage.size).toBe(0)
    })

    test('stale client refreshes DB and hydrated chat body before evaluating pending send instead of erasing another device turn (#phase12)', async () => {
        const { recovery, pending } = await loadModules()
        const { calls } = setupServer({})

        // Case A: stale empty tab receives newly created remote chat via refreshDatabaseRefresher -> flagged, never deleted.
        mocks.db.characters = []
        recovery.registerRecoveryDatabaseRefresher(async () => {
            mocks.db.characters = [makeChar(makeChat({ message: [{ role: 'user', chatId: 'u-remote', data: 'from other tab' }] }))]
            return true
        })
        await recovery.evaluatePendingSend({
            chatId: 'chat-1',
            generationId: 'g-remote',
            ownerCharId: 'cha-1',
            userMessageId: 'u-remote',
            createdAt: Date.now() - 10 * 60 * 1000,
        }, [])
        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)

        // Case B: stale already-hydrated tab with older u1 refreshes and fetches fresh body ending in u2 -> flagged, never deleted.
        pending.resumableSends.set(new Map())
        const staleHydrated = makeChat({ message: [{ role: 'user', chatId: 'u-1', data: 'old' }] })
        mocks.db.characters = [makeChar(staleHydrated)]
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        mocks.fetchChatFromServer.mockResolvedValueOnce(makeChat({
            message: [
                { role: 'user', chatId: 'u-1', data: 'old' },
                { role: 'char', data: 'reply-1', generationInfo: { generationId: 'g-1' } },
                { role: 'user', chatId: 'u-2', data: 'newer turn' },
            ],
        }))
        await recovery.evaluatePendingSend({
            chatId: 'chat-1',
            generationId: 'g-2',
            ownerCharId: 'cha-1',
            userMessageId: 'u-2',
            createdAt: Date.now() - 10 * 60 * 1000,
        }, [])
        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
        expect(mocks.db.characters[0].chats[0].message.at(-1)?.chatId).toBe('u-2')
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)

        // Case C: failed DB refresh defers cleanly with zero DELETE.
        pending.resumableSends.set(new Map())
        mocks.db.characters = []
        recovery.registerRecoveryDatabaseRefresher(async () => false)
        await recovery.evaluatePendingSend({
            chatId: 'chat-1',
            generationId: 'g-defer',
            ownerCharId: 'cha-1',
            userMessageId: 'u-defer',
            createdAt: Date.now() - 10 * 60 * 1000,
        }, [])
        expect(get(pending.resumableSends).size).toBe(0)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })

    test('earlier unclaimed or settled g1 never erases newer valid g2 pending send while ambiguous/running jobs defer (#phase12)', async () => {
        const { recovery, pending } = await loadModules()
        const chat = makeChat({
            message: [
                { role: 'user', chatId: 'u-1', data: 'first' },
                { role: 'char', data: 'reply 1', generationInfo: { generationId: 'g-1' } },
                { role: 'user', chatId: 'u-2', data: 'second' },
            ],
        })
        mocks.db.characters = [makeChar(chat)]
        const calls: string[] = []
        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            calls.push(`${method} ${url}`)
            if (url === '/api/model-jobs?snapshot=1') {
                return Response.json({
                    active: [],
                    unclaimed: [makeJob({ id: 'j-old', chatId: 'chat-1', ownerCharId: 'cha-1', generationId: 'g-1', status: 'done' })],
                })
            }
            if (url === '/api/model-jobs/j-old/claim') return Response.json({ claimed: true })
            if (url === '/api/pending-sends') {
                return Response.json({
                    pendingSends: [{
                        chatId: 'chat-1',
                        generationId: 'g-2',
                        ownerCharId: 'cha-1',
                        userMessageId: 'u-2',
                        createdAt: Date.now() - 10 * 60 * 1000,
                    }],
                })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        await recovery.recoverModelJobs()
        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
        expect(calls.some((c) => c.startsWith('DELETE '))).toBe(false)

        // Direct unit check: earlier unclaimed finished g-1 does not delete g-2; running or ownerless unsettled defers; exact g-2 deletes.
        pending.resumableSends.set(new Map())
        const { calls: unitCalls } = setupServer({})
        await recovery.evaluatePendingSend(
            { chatId: 'chat-1', generationId: 'g-2', ownerCharId: 'cha-1', userMessageId: 'u-2', createdAt: Date.now() - 10 * 60 * 1000 },
            [{ id: 'j-old', chatId: 'chat-1', ownerCharId: 'cha-1', generationId: 'g-1', status: 'done', settled: false }],
        )
        expect(pending.hasResumable(get(pending.resumableSends), 'chat-1', 'cha-1')).toBe(true)
        expect(unitCalls.some((c) => c.method === 'DELETE')).toBe(false)

        pending.resumableSends.set(new Map())
        await recovery.evaluatePendingSend(
            { chatId: 'chat-1', generationId: 'g-2', ownerCharId: 'cha-1', userMessageId: 'u-2', createdAt: Date.now() - 10 * 60 * 1000 },
            [{ id: 'j-run', chatId: 'chat-1', ownerCharId: 'cha-1', generationId: 'g-1', status: 'running', settled: false }],
        )
        expect(get(pending.resumableSends).size).toBe(0)
        expect(unitCalls.some((c) => c.method === 'DELETE')).toBe(false)

        await recovery.evaluatePendingSend(
            { chatId: 'chat-1', generationId: 'g-2', ownerCharId: 'cha-1', userMessageId: 'u-2', createdAt: Date.now() - 10 * 60 * 1000 },
            [{ id: 'j-leg', chatId: 'chat-1', ownerCharId: null, generationId: null, status: 'done', settled: false }],
        )
        expect(get(pending.resumableSends).size).toBe(0)
        expect(unitCalls.some((c) => c.method === 'DELETE')).toBe(false)

        const ts2 = Date.now() - 10 * 60 * 1000
        await recovery.evaluatePendingSend(
            { chatId: 'chat-1', generationId: 'g-2', ownerCharId: 'cha-1', userMessageId: 'u-2', createdAt: ts2 },
            [{ id: 'j-2', chatId: 'chat-1', ownerCharId: 'cha-1', generationId: 'g-2', status: 'done', settled: false }],
        )
        await vi.waitFor(() => {
            expect(unitCalls).toContainEqual({ url: `/api/pending-sends/chat-1?generationId=g-2&ownerCharId=cha-1&userMessageId=u-2&createdAt=${ts2}`, method: 'DELETE' })
        })
    })

    test('watcher terminal transition while discovery is parked triggers automatic rerun without lost notification (#phase12)', async () => {
        const storage = new Map<string, string>([
            ['pocketrisu.pendingDeletedChats.v1', JSON.stringify([{ chatId: 'chat-del', ownerCharId: 'cha-del', at: 1 }])],
        ])
        vi.stubGlobal('localStorage', {
            getItem: (k: string) => storage.get(k) ?? null,
            setItem: (k: string, v: string) => { storage.set(k, v) },
            removeItem: (k: string) => { storage.delete(k) },
        })
        const { recovery } = await loadModules()
        recovery.registerRecoveryDatabaseRefresher(async () => true)

        let jobDone = false
        let holdPending = true
        let pendingEntered!: () => void
        const pendingStarted = new Promise<void>((resolve) => { pendingEntered = resolve })
        let releasePending!: () => void
        const pendingGate = new Promise<void>((resolve) => { releasePending = resolve })
        const claims: any[] = []

        vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = init?.method ?? 'GET'
            if (url === '/api/model-jobs?snapshot=1') {
                return Response.json(
                    jobDone
                        ? { active: [], unclaimed: [makeJob({ id: 'j-watch-parked', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'done' })] }
                        : { active: [makeJob({ id: 'j-watch-parked', chatId: 'chat-del', ownerCharId: 'cha-del', status: 'running' })], unclaimed: [] },
                )
            }
            if (url === '/api/model-jobs/j-watch-parked' && method === 'GET') {
                return Response.json(makeJob({ id: 'j-watch-parked', chatId: 'chat-del', ownerCharId: 'cha-del', status: jobDone ? 'done' : 'running' }))
            }
            if (url === '/api/pending-sends') {
                if (holdPending) {
                    holdPending = false
                    pendingEntered()
                    await pendingGate
                }
                return Response.json({ pendingSends: [] })
            }
            if (url === '/api/model-jobs/j-watch-parked/claim' && method === 'POST') {
                claims.push(init?.body ? JSON.parse(String(init.body)) : null)
                return Response.json({ claimed: true })
            }
            throw new Error(`unexpected ${method} ${url}`)
        }))

        const pass1 = recovery.recoverModelJobs()
        await pendingStarted
        jobDone = true
        await vi.advanceTimersByTimeAsync(3100)
        expect(claims).toEqual([])
        releasePending()
        await pass1
        await vi.waitFor(() => {
            expect(claims).toEqual([{ reason: 'chat-deleted', ownerCharId: 'cha-del' }])
        })
        expect(storage.size).toBe(0)
    })

    test('durable unlisted resumable body defers cleanup when refreshed root omits chat, while 404 deletes (#phase13)', async () => {
        const { recovery, pending } = await loadModules()
        const { calls } = setupServer({})
        mocks.db.characters = []
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const ts = Date.now() - 10 * 60 * 1000
        const rec = {
            chatId: 'chat-unlisted',
            generationId: 'g-unlisted',
            ownerCharId: 'cha-1',
            userMessageId: 'u-unlisted',
            createdAt: ts,
        }

        let deferredCount = 0
        mocks.fetchChatFromServer.mockResolvedValueOnce(makeChat({
            id: 'chat-unlisted',
            message: [{ role: 'user', chatId: 'u-unlisted', data: 'awaiting root commit' }],
        }))
        await recovery.evaluatePendingSend(rec, [], { onDeferred: () => { deferredCount += 1 } })
        expect(mocks.fetchChatFromServer).toHaveBeenCalledWith('cha-1', -1, 'chat-unlisted')
        expect(deferredCount).toBe(1)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
        expect(get(pending.resumableSends).size).toBe(0)

        // When owner-qualified GET returns null (404), cleanup proceeds.
        mocks.fetchChatFromServer.mockResolvedValueOnce(null)
        await recovery.evaluatePendingSend(rec, [])
        await vi.waitFor(() => {
            expect(calls).toContainEqual({
                url: `/api/pending-sends/chat-unlisted?generationId=g-unlisted&ownerCharId=cha-1&userMessageId=u-unlisted&createdAt=${ts}`,
                method: 'DELETE',
            })
        })
    })

    test('locally dirty chat defers cleanup before GET or DELETE on concluded and mismatching server outcomes (#phase13)', async () => {
        const { recovery } = await loadModules()
        const { recordSyncedChatBody } = await import('src/ts/storage/chatBodyDigest')
        const { calls } = setupServer({})
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const ts = Date.now() - 10 * 60 * 1000

        // Mismatch + locally dirty -> defers without GET or DELETE.
        const mismatchChat = makeChat({ id: 'chat-dirty-1', message: [{ role: 'user', chatId: 'u-old', data: 'synced' }] })
        recordSyncedChatBody('cha-1', 'chat-dirty-1', mismatchChat)
        mismatchChat.message.push({ role: 'user', chatId: 'u-local-unsaved', data: 'unsaved edit' })
        mocks.db.characters = [makeChar(mismatchChat)]
        let deferred = 0
        await recovery.evaluatePendingSend({
            chatId: 'chat-dirty-1',
            generationId: 'g-m',
            ownerCharId: 'cha-1',
            userMessageId: 'u-target',
            createdAt: ts,
        }, [], { onDeferred: () => { deferred += 1 } })
        expect(deferred).toBe(1)
        expect(mocks.fetchChatFromServer).not.toHaveBeenCalled()
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)

        // Concluded + locally dirty -> defers without DELETE.
        const concludedDirty = makeChat({
            id: 'chat-dirty-2',
            message: [
                { role: 'user', chatId: 'u-done', data: 'q' },
                { role: 'char', data: 'a', generationInfo: { generationId: 'g-done' } },
            ],
        })
        recordSyncedChatBody('cha-1', 'chat-dirty-2', concludedDirty)
        concludedDirty.message.push({ role: 'user', chatId: 'u-unsaved', data: 'still unsaved' })
        mocks.db.characters = [makeChar(concludedDirty)]
        await recovery.evaluatePendingSend({
            chatId: 'chat-dirty-2',
            generationId: 'g-done',
            ownerCharId: 'cha-1',
            userMessageId: 'u-done',
            createdAt: ts,
        }, [], { onDeferred: () => { deferred += 1 } })
        expect(deferred).toBe(2)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })

    test('local edit while fresh GET is parked aborts DELETE and preserves live chat edit (#phase13)', async () => {
        const { recovery, pending } = await loadModules()
        const { recordSyncedChatBody } = await import('src/ts/storage/chatBodyDigest')
        const { calls } = setupServer({})
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const ts = Date.now() - 10 * 60 * 1000

        const chat = makeChat({ id: 'chat-race', message: [{ role: 'user', chatId: 'u-old', data: 'clean-start' }] })
        recordSyncedChatBody('cha-1', 'chat-race', chat)
        mocks.db.characters = [makeChar(chat)]

        let getParked!: () => void
        const waitParked = new Promise<void>((r) => { getParked = r })
        let releaseGet!: () => void
        const getGate = new Promise<void>((r) => { releaseGet = r })
        mocks.fetchChatFromServer.mockImplementationOnce(async () => {
            getParked()
            await getGate
            return makeChat({ id: 'chat-race', message: [{ role: 'user', chatId: 'u-other', data: 'mismatching-server' }] })
        })

        let deferred = 0
        const evalPromise = recovery.evaluatePendingSend({
            chatId: 'chat-race',
            generationId: 'g-race',
            ownerCharId: 'cha-1',
            userMessageId: 'u-race',
            createdAt: ts,
        }, [], { onDeferred: () => { deferred += 1 } })

        await waitParked
        chat.message.push({ role: 'user', chatId: 'u-local-during-get', data: 'user typed during GET' })
        releaseGet()
        await evalPromise

        expect(deferred).toBe(1)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
        expect(pending.hasResumable(get(pending.resumableSends), 'chat-race', 'cha-1')).toBe(false)
        expect(mocks.db.characters[0].chats[0].message.at(-1)?.data).toBe('user typed during GET')
    })

    test('parked body GET preserves concurrent root-managed stub metadata edits (name, folderId, modules, lastDate) (#phase14)', async () => {
        const { recovery, pending } = await loadModules()
        const { recordSyncedChatBody } = await import('src/ts/storage/chatBodyDigest')
        const { calls } = setupServer({})
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const ts = Date.now() - 10 * 60 * 1000

        const chat: any = makeChat({
            id: 'chat-meta',
            name: 'Old Name',
            folderId: 'folder-1',
            modules: ['m1'],
            lastDate: 1111,
            message: [{ role: 'user', chatId: 'u-old', data: 'clean-start' }],
        })
        recordSyncedChatBody('cha-1', 'chat-meta', chat)
        mocks.db.characters = [makeChar(chat)]

        let getParked!: () => void
        const waitParked = new Promise<void>((r) => { getParked = r })
        let releaseGet!: () => void
        const getGate = new Promise<void>((r) => { releaseGet = r })
        mocks.fetchChatFromServer.mockImplementationOnce(async () => {
            getParked()
            await getGate
            return makeChat({
                id: 'chat-meta',
                name: 'Stale Server Name',
                folderId: 'stale-folder',
                modules: ['stale-mod'],
                lastDate: 555,
                message: [
                    { role: 'user', chatId: 'u-old', data: 'clean-start' },
                    { role: 'user', chatId: 'u-res', data: 'resume me' },
                ],
            })
        })

        const evalPromise = recovery.evaluatePendingSend({
            chatId: 'chat-meta',
            generationId: null,
            ownerCharId: 'cha-1',
            userMessageId: 'u-res',
            createdAt: ts,
        }, [])

        await waitParked
        chat.name = 'Renamed Locally'
        chat.folderId = 'folder-2'
        chat.modules = ['m1', 'm2']
        chat.lastDate = 9999
        releaseGet()
        await evalPromise

        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
        const installed = mocks.db.characters[0].chats[0]
        expect(installed.message.at(-1)?.chatId).toBe('u-res')
        expect(installed.name).toBe('Renamed Locally')
        expect(installed.folderId).toBe('folder-2')
        expect(installed.modules).toEqual(['m1', 'm2'])
        expect(installed.lastDate).toBe(9999)
        const entry = pending.takeResumable('chat-meta', 'cha-1')
        expect(entry).toEqual({ generationId: '', ownerCharId: 'cha-1', userMessageId: 'u-res', createdAt: ts })
    })

    test('keeps the live chat and waits to resume when an editor opens during pending-send recovery', async () => {
        const { recovery, pending } = await loadModules()
        setupServer({})
        const chat = makeChat({ message: [{ role: 'char', chatId: 'partial', data: 'Old reply' }] })
        const fresh = makeChat({ message: [{ role: 'user', chatId: 'resume', data: 'Retry me' }] })
        const char = makeChar(chat)
        mocks.db.characters = [char]
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const target = { chaId: 'cha-1', chatId: 'chat-1' }
        const record = { ownerCharId: target.chaId, chatId: target.chatId, userMessageId: 'resume' }
        let close = () => {}
        mocks.fetchChatFromServer.mockImplementationOnce(async () => {
            close = recovery.holdRecoveryWhileEditing(target)
            return fresh
        })

        await recovery.evaluatePendingSend(record)
        expect(char.chats[0]).toBe(chat)
        expect(pending.takeResumable(target.chatId, target.chaId)).toBeNull()
        close()
        await recovery.recoverModelJobs()

        mocks.fetchChatFromServer.mockResolvedValueOnce(fresh)
        await recovery.evaluatePendingSend(record)
        expect(char.chats[0]).toBe(fresh)
        expect(pending.takeResumable(target.chatId, target.chaId)?.userMessageId).toBe('resume')
    })

    test('archived 409 or 500 error on unlisted body lookup (-1) defers cleanup cleanly (#phase14)', async () => {
        const { recovery } = await loadModules()
        const { calls } = setupServer({})
        mocks.db.characters = []
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const ts = Date.now() - 10 * 60 * 1000
        const rec = {
            chatId: 'chat-arch-pending',
            generationId: 'g-arch',
            ownerCharId: 'cha-arch',
            userMessageId: 'u-arch',
            createdAt: ts,
        }

        let deferred = 0
        mocks.fetchChatFromServer.mockRejectedValueOnce(new Error('fetchChatContent error: 409'))
        await recovery.evaluatePendingSend(rec, [], { onDeferred: () => { deferred += 1 } })
        mocks.fetchChatFromServer.mockRejectedValueOnce(new Error('fetchChatContent error: 500'))
        await recovery.evaluatePendingSend(rec, [], { onDeferred: () => { deferred += 1 } })

        expect(deferred).toBe(2)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })

    test('parked body GET preserves concurrent deletions of folderId/modules and defers on missing message array (#phase15)', async () => {
        const { recovery } = await loadModules()
        const { recordSyncedChatBody } = await import('src/ts/storage/chatBodyDigest')
        const { calls } = setupServer({})
        recovery.registerRecoveryDatabaseRefresher(async () => true)
        const ts = Date.now() - 10 * 60 * 1000

        const chat: any = makeChat({
            id: 'chat-del-meta',
            name: 'MetaChat',
            folderId: 'folder-before',
            modules: ['mod-before'],
            message: [{ role: 'user', chatId: 'u-old', data: 'clean-start' }],
        })
        recordSyncedChatBody('cha-1', 'chat-del-meta', chat)
        mocks.db.characters = [makeChar(chat)]

        let getParked!: () => void
        const waitParked = new Promise<void>((r) => { getParked = r })
        let releaseGet!: () => void
        const getGate = new Promise<void>((r) => { releaseGet = r })
        mocks.fetchChatFromServer.mockImplementationOnce(async () => {
            getParked()
            await getGate
            return makeChat({
                id: 'chat-del-meta',
                name: 'MetaChat',
                folderId: 'folder-stale',
                modules: ['mod-stale'],
                message: [
                    { role: 'user', chatId: 'u-old', data: 'clean-start' },
                    { role: 'user', chatId: 'u-res', data: 'resume me' },
                ],
            })
        })

        const evalPromise = recovery.evaluatePendingSend({
            chatId: 'chat-del-meta',
            generationId: '',
            ownerCharId: 'cha-1',
            userMessageId: 'u-res',
            createdAt: ts,
        }, [])

        await waitParked
        delete chat.folderId
        delete chat.modules
        releaseGet()
        await evalPromise

        const installed = mocks.db.characters[0].chats[0]
        expect('folderId' in installed).toBe(true)
        expect(installed.folderId).toBeNull()
        expect('modules' in installed).toBe(true)
        expect(installed.modules).toBeNull()
        const { chatToStub } = await vi.importActual<typeof import('src/ts/storage/chatStorage')>('src/ts/storage/chatStorage')
        const stub = JSON.parse(JSON.stringify(chatToStub(installed)))
        expect('folderId' in stub).toBe(true)
        expect(stub.folderId).toBeNull()
        expect('modules' in stub).toBe(true)
        expect(stub.modules).toBeNull()

        // Defense-in-depth AND real NodeStorage transport boundary: malformed encoded responses reject before normalizeChat and leave pending send intact.
        mocks.db.characters = []
        const { NodeStorage } = await import('src/ts/storage/nodeStorage')
        const { encodeRisuSaveLegacy } = await import('src/ts/storage/risuSave')
        const adapter = new NodeStorage()
        for (const malformedPayload of [
            { id: 'chat-corrupt', name: 'NoMsg' },
            { id: 'chat-corrupt', name: 'StrMsg', message: 'not-an-array' },
        ]) {
            const encoded = encodeRisuSaveLegacy(malformedPayload as any)
            vi.spyOn(adapter as any, 'authFetchGetWithFirstByteTimeout').mockImplementation(async () =>
                new Response(encoded, { status: 200 }),
            )
            await expect(adapter.fetchChatContent('cha-1', 0, 'chat-corrupt')).rejects.toThrow(/malformed chat payload/)
            await expect(adapter.fetchChatContentDelta('cha-1', 0, 'chat-corrupt', null)).rejects.toThrow(/malformed chat payload/)
        }
        const malformedEncoded = encodeRisuSaveLegacy({ id: 'chat-corrupt', name: 'NoMsg' } as any)
        vi.spyOn(adapter as any, 'authFetchGetWithFirstByteTimeout').mockImplementation(async () =>
            new Response(malformedEncoded, { status: 200 }),
        )
        mocks.fetchChatFromServer.mockImplementationOnce((chaId: string, idx: number, chatId: string) =>
            adapter.fetchChatContent(chaId, idx, chatId),
        )
        let deferred = 0
        await recovery.evaluatePendingSend({
            chatId: 'chat-corrupt',
            generationId: 'g-corrupt',
            ownerCharId: 'cha-1',
            userMessageId: 'u-corrupt',
            createdAt: ts,
        }, [], { onDeferred: () => { deferred += 1 } })
        expect(deferred).toBe(1)
        expect(calls.some((c) => c.method === 'DELETE')).toBe(false)
    })
})

describe('background stop failure & retry-stop (W4 2B + W5 Guardrail)', () => {
    test('cancel HTTP 500 marks stopFailedAt and notifies once without poll-loop spam, and Retry Stop re-attempts cancelModelJob', async () => {
        const { recovery, genState } = await loadModules()
        const { language } = await import('src/lang')
        mocks.db.characters = [makeChar(makeChat())]

        let cancelAttempt = 0
        const { calls } = setupServer({
            cancel: () => {
                cancelAttempt++
                if (cancelAttempt === 1) {
                    return Response.json({ error: 'temporary upstream error' }, { status: 500 })
                }
                return Response.json({ aborted: true, status: 'aborted' }, { status: 200 })
            },
            jobStates: { 'job-1': [makeJob({ status: 'running' })] },
        })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)

        // First Stop click -> cancel returns 500 -> stopFailedAt set + single warning toast
        expect(genState.requestStop({ chatKey: 'chat-1', generationId: 'gen-1' })).toBe('requested')
        await vi.advanceTimersByTimeAsync(0)

        expect(cancelAttempt).toBe(1)
        expect(get(genState.generationStates).get('chat-1')?.stopFailedAt).toBeTypeOf('number')
        expect(mocks.notifyWarning).toHaveBeenCalledTimes(1)
        expect(mocks.notifyWarning).toHaveBeenCalledWith(language.requestStatus.stopFailed)

        // Advance through multiple poll intervals: MUST NOT re-attempt cancel or spam notifyWarning!
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS * 4)
        expect(cancelAttempt).toBe(1)
        expect(mocks.notifyWarning).toHaveBeenCalledTimes(1)
        expect(calls.filter((c) => c.url.endsWith('/cancel'))).toHaveLength(1)
        expect(genState.isChatGenerating('chat-1')).toBe(true)

        // User clicks Retry Stop -> wakes poll loop immediately, re-attempts cancel, and aborts cleanly
        expect(genState.requestStop({ chatKey: 'chat-1', generationId: 'gen-1' })).toBe('requested')
        await vi.advanceTimersByTimeAsync(0)

        expect(cancelAttempt).toBe(2)
        expect(calls.filter((c) => c.url.endsWith('/cancel'))).toHaveLength(2)
        expect(mocks.notifyWarning).toHaveBeenCalledTimes(1)
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })

    test('network error during cancelModelJob marks stopFailedAt once and does not retry until Retry Stop', async () => {
        const { recovery, genState } = await loadModules()
        const { language } = await import('src/lang')
        mocks.db.characters = [makeChar(makeChat())]

        let cancelAttempt = 0
        setupServer({
            cancel: () => {
                cancelAttempt++
                if (cancelAttempt === 1) {
                    throw new TypeError('NetworkError when attempting to fetch resource')
                }
                return Response.json({ aborted: true, status: 'aborted' }, { status: 200 })
            },
            jobStates: { 'job-1': [makeJob({ status: 'running' })] },
        })

        recovery.attachRunningJob(makeJob({ status: 'running' }) as any)
        expect(genState.requestStop({ chatKey: 'chat-1', generationId: 'gen-1' })).toBe('requested')
        await vi.advanceTimersByTimeAsync(0)

        expect(cancelAttempt).toBe(1)
        expect(get(genState.generationStates).get('chat-1')?.stopFailedAt).toBeTypeOf('number')
        expect(mocks.notifyWarning).toHaveBeenCalledTimes(1)
        expect(mocks.notifyWarning).toHaveBeenCalledWith(language.requestStatus.stopFailed)

        // Subsequent poll ticks do not spam cancel or warning
        await vi.advanceTimersByTimeAsync(recovery.JOB_POLL_MAX_MS * 3)
        expect(cancelAttempt).toBe(1)
        expect(mocks.notifyWarning).toHaveBeenCalledTimes(1)

        // Retry Stop succeeds
        expect(genState.requestStop({ chatKey: 'chat-1', generationId: 'gen-1' })).toBe('requested')
        await vi.advanceTimersByTimeAsync(0)
        expect(cancelAttempt).toBe(2)
        expect(genState.isChatGenerating('chat-1')).toBe(false)
    })
})
