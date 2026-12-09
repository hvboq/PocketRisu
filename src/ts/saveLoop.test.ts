// The autosave loop end to end (#114): the real saveDb, change tracking,
// patcher, rebase and NodeStorage, against a fake server behind fetch that
// follows server.cjs for /api/patch, /api/write and /api/read.
import { afterEach, beforeAll, beforeEach, describe, expect, test, vi } from 'vitest'

type Db = Record<string, any> & { characters: any[], botPresets: any[], modules: any[] }
// One preset: decoding a full write with none adds a template preset.
const initialDb = (): Db => ({ characters: [], botPresets: [{ id: 'p1', name: 'P' }], modules: [], first: 0, later: 0, remote: 0, items: ['a'] })
// Created per test from the Svelte runtime that test loads (boot resets the
// modules, and effects only track state of their own runtime).
let state: { db: Db }
let tick: () => Promise<void>

// DBState reads through to the current test's state, whichever test the
// mocked module was first loaded for.
vi.doMock('./stores.svelte', async () => ({
    DBState: { get db() { return state.db }, set db(value: Db) { state.db = value } },
    selectedCharID: (await import('svelte/store')).writable(-1),
}))
vi.doMock('./storage/database.svelte', () => ({
    getDatabase: () => state.db,
    setDatabase: (db: Db) => { state.db = db },
    getCurrentCharacter: () => null,
    isChatStub: (chat: unknown) => Boolean(chat && typeof chat === 'object' && (chat as any)._stub === true && !Array.isArray((chat as any).message)),
    normalizeChat: (chat: any) => chat,
}))
vi.doMock('./alert', () => ({ alertError: vi.fn(), notifyError: vi.fn(), notifyInfo: vi.fn() }))
for (const id of [
    'streamsaver', './plugins/plugins.svelte', './parser/parser.svelte',
    './characterCards', './update', './gui/animation', './gui/colorscheme', './gui/guisize',
    './observer.svelte', './characters', './hotkey', './process/modules', './requestLog',
]) vi.doMock(id, () => ({}))
vi.doMock('./log', () => ({ addLog: vi.fn() }))
vi.doMock('./util', () => ({ sleep: (ms: number) => new Promise(r => setTimeout(r, ms)) }))
let mockSupportsPatchSync = true
vi.doMock('./platform', () => ({ get supportsPatchSync() { return mockSupportsPatchSync } }))

type Route = 'patch' | 'write' | 'read' | 'flush'
/**
 * hang: no answer (the link dropped); the request ends only when aborted.
 * apply-then-hang: the server applies the write, then the answer is lost.
 * network-error: fetch rejects (authFetch retries it up to three times).
 * own-conflict: /api/patch refuses the client's own revision (hash diverged),
 * which sends the save to the full-write fallback.
 */
type Fault = 'hang' | 'apply-then-hang' | 'network-error' | 'own-conflict' | 'archive-rejection' | 'invalid-flush-response' | 'persist-warning'

async function fakeServer(start: Db) {
    const { calculateHash, decodeRisuSave, encodeRisuSaveLegacy } = await import('./storage/risuSave')
    const { applyPatch } = await import('fast-json-patch')
    const server = { db: structuredClone(start), etag: 'e0', rev: 0 }
    const faults: Record<Route, Fault[]> = { patch: [], write: [], read: [], flush: [] }
    const calls: { route: Route, fault?: Fault, ifMatch?: string | null }[] = []
    const bump = () => { server.etag = `e${++server.rev}` }
    const json = (status: number, body: unknown) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
    const hang = (init?: RequestInit) => new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => reject(new DOMException('The operation was aborted.', 'AbortError')))
    })
    async function answer(route: Route, fault: Fault | undefined, init: RequestInit): Promise<Response> {
        if (route === 'flush') {
            return fault === 'invalid-flush-response' ? new Response('<html>Login</html>') : json(200, { success: true })
        }
        if (route === 'patch') {
            if (fault === 'archive-rejection') {
                return json(409, { code: 'ARCHIVE_GUARD_REJECTED', error: 'invalid archive state', currentEtag: server.etag })
            }
            const body = JSON.parse(String(init.body))
            if (fault === 'own-conflict' || body.expectedHash !== calculateHash(server.db).toString(16)) {
                return json(409, { error: 'hash mismatch', currentEtag: server.etag })
            }
            if (body.patch.length > 0) {
                applyPatch(server.db, body.patch, true)
                bump()
            }
            const persistWarning = fault === 'persist-warning'
                ? { timestamp: Date.now(), source: 'chat-content', message: 'disk write failed' }
                : undefined
            return json(200, { success: true, etag: server.etag, persistWarning })
        }
        if (route === 'write') {
            const ifMatch = new Headers(init.headers).get('x-if-match')
            if (ifMatch && ifMatch !== server.etag) return json(409, { error: 'conflict', currentEtag: server.etag })
            server.db = await decodeRisuSave(init.body as Uint8Array) as Db
            bump()
            return json(200, { success: true, etag: server.etag })
        }
        return new Response(encodeRisuSaveLegacy(server.db), {
            status: 200,
            headers: { 'content-type': 'application/octet-stream', 'x-db-etag': server.etag },
        })
    }
    async function fetchImpl(input: RequestInfo | URL, init: RequestInit = {}): Promise<Response> {
        const url = String(input)
        const route: Route | null = url.startsWith('/api/patch') ? 'patch'
            : url.startsWith('/api/write') ? 'write'
            : url.startsWith('/api/read') ? 'read'
            : url === '/api/db/flush' ? 'flush'
            : null
        if (!route) return json(404, { error: `unexpected ${url}` })
        const fault = faults[route].shift()
        calls.push({ route, fault, ifMatch: new Headers(init.headers).get('x-if-match') })
        if (fault === 'hang') return hang(init)
        if (fault === 'network-error') throw new TypeError('Failed to fetch')
        const response = await answer(route, fault, init)
        if (fault === 'apply-then-hang') return hang(init)
        return response
    }
    /** Another device saves a change. */
    const foreign = (mutate: (db: Db) => void) => { mutate(server.db); bump() }
    return { server, faults, calls, fetchImpl, foreign }
}

async function boot(start: Db = initialDb(), options?: { patchSync?: boolean }) {
    mockSupportsPatchSync = options?.patchSync ?? true
    vi.resetModules()
    state = (await import('svelte/internal/client')).proxy({ db: structuredClone(start) })
    tick = (await import('svelte')).tick
    const api = await import('./globalApi.svelte')
    const fake = await fakeServer(start)
    globalThis.fetch = fake.fetchImpl as typeof fetch
    await api.forageStorage.Init()
    const storage = api.forageStorage.realStorage as any
    storage.constructor.sessionInitialized = true
    storage.constructor.sessionPending = null
    storage.authChecked = true
    vi.spyOn(storage, 'createAuth').mockResolvedValue('token')
    api.forageStorage.setDbEtag('e0')
    void api.saveDb()
    await tick()
    await vi.advanceTimersByTimeAsync(0)
    return { api, fake }
}

async function edit(change: (db: Db) => void) {
    change(state.db)
    await tick()
    // debounce (500 ms) + the loop's 200 ms poll
    await vi.advanceTimersByTimeAsync(1000)
    await vi.dynamicImportSettled()
}

/** Advance virtual time until the promise settles; fail past maxMs. */
async function settle<T>(promise: Promise<T>, maxMs = 10 * 60_000): Promise<T> {
    let done = false
    promise.then(() => { done = true }, () => { done = true })
    for (let elapsed = 0; !done && elapsed < maxMs; elapsed += 1000) {
        await vi.advanceTimersByTimeAsync(1000)
        await vi.dynamicImportSettled()
    }
    if (!done) throw new Error(`did not settle within ${maxMs} ms of virtual time`)
    return promise
}

const originalFetch = globalThis.fetch
const registeredListeners: Array<{ target: EventTarget; type: string; listener: EventListenerOrEventListenerObject }> = []
const origWinAdd = window.addEventListener.bind(window)
const origDocAdd = document.addEventListener.bind(document)

beforeAll(() => {
    // Instances left over from earlier tests must not see this one's saves.
    ;(window as any).BroadcastChannel = undefined
    window.addEventListener = ((type: string, listener: EventListenerOrEventListenerObject, options?: any) => {
        registeredListeners.push({ target: window, type, listener })
        return origWinAdd(type, listener, options)
    }) as typeof window.addEventListener
    document.addEventListener = ((type: string, listener: EventListenerOrEventListenerObject, options?: any) => {
        registeredListeners.push({ target: document, type, listener })
        return origDocAdd(type, listener, options)
    }) as typeof document.addEventListener
})

afterEach(() => {
    for (const { target, type, listener } of registeredListeners.splice(0)) {
        target.removeEventListener(type, listener)
    }
    vi.clearAllTimers()
    vi.useRealTimers()
    globalThis.fetch = originalFetch
    vi.restoreAllMocks()
})

describe('disk flush confirmation', () => {
    let fixture: Awaited<ReturnType<typeof boot>>
    beforeEach(async () => {
        // The first fixture compiles the full autosave module graph.
        vi.useFakeTimers()
        fixture = await boot()
    }, 30_000)

    test('confirms the disk flush after sending the queued changes', async () => {
        const { api, fake } = fixture
        state.db.first = 1

        expect(await settle(api.flushSaves({ persistOnDisk: true }))).toBe(true)
        expect(fake.server.db.first).toBe(1)
        expect(fake.calls.map(call => call.route)).toEqual(['patch', 'flush'])

        fake.faults.flush.push('network-error', 'invalid-flush-response')
        expect(await settle(api.flushSaves({ persistOnDisk: true }))).toBe(false)
        expect(api.saving.diskFlushFailed).toBe(true)
        expect(await settle(api.flushSaves({ persistOnDisk: true }))).toBe(false)
        expect(fake.calls.at(-1)?.route).toBe('flush')
        expect(await settle(api.flushSaves())).toBe(true)
        expect(api.saving.diskFlushFailed).toBe(true)
        expect(await settle(api.flushSaves({ persistOnDisk: true }))).toBe(true)
        expect(api.saving.diskFlushFailed).toBe(false)
    })

    test('an older disk response cannot undo newer confirmation', async () => {
        const { api, fake } = fixture
        let completeFirst: ((response: Response) => void) | undefined
        let flushCalls = 0
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input) === '/api/db/flush' && flushCalls++ === 0) {
                return new Promise<Response>(resolve => { completeFirst = resolve })
            }
            return fake.fetchImpl(input, init)
        }) as typeof fetch
        const first = api.flushSaves({ persistOnDisk: true })
        await vi.advanceTimersByTimeAsync(10)
        expect(completeFirst).toBeDefined()
        expect(await settle(api.flushSaves({ persistOnDisk: true }))).toBe(true)
        completeFirst!(new Response(JSON.stringify({ success: false })))
        expect(await settle(first)).toBe(false)
        expect(api.saving.diskFlushFailed).toBe(false)
    })

    test('includes edits queued while the first patch is awaiting its response', async () => {
        const { api, fake } = fixture
        let releasePatch: (() => void) | undefined
        let holdPatch = true
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input) === '/api/patch' && holdPatch) {
                holdPatch = false
                await new Promise<void>(resolve => { releasePatch = resolve })
            }
            return fake.fetchImpl(input, init)
        }) as typeof fetch

        state.db.first = 1
        const saving = api.flushSaves({ persistOnDisk: true })
        await vi.advanceTimersByTimeAsync(10)
        expect(releasePatch).toBeDefined()
        state.db.later = 2
        await tick()
        releasePatch!()

        expect(await settle(saving)).toBe(true)
        expect(fake.calls.map(call => call.route)).toEqual(['patch', 'patch', 'flush'])
        expect(fake.server.db.first).toBe(1)
        expect(fake.server.db.later).toBe(2)
    })

    test('confirms disk again after newer edits are saved during an older disk request', async () => {
        const { api, fake } = fixture
        let releaseDisk: (() => void) | undefined
        let holdDisk = true
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            const response = await fake.fetchImpl(input, init)
            if (String(input) === '/api/db/flush' && holdDisk) {
                holdDisk = false
                await new Promise<void>(resolve => { releaseDisk = resolve })
            }
            return response
        }) as typeof fetch

        state.db.first = 1
        const saving = api.flushSaves({ persistOnDisk: true })
        await vi.advanceTimersByTimeAsync(50)
        expect(releaseDisk).toBeDefined()
        state.db.later = 2
        await settle(Promise.resolve(api.requestImmediateSave()))
        expect(fake.server.db.later).toBe(2)
        releaseDisk!()

        expect(await settle(saving)).toBe(true)
        expect(fake.calls.map(call => call.route)).toEqual(['patch', 'flush', 'patch', 'flush'])
    })

    test('a successful patch with a persist warning still needs disk confirmation', async () => {
        const { api, fake } = fixture
        state.db.first = 1
        fake.faults.patch.push('persist-warning')
        expect(await settle(api.flushSaves())).toBe(true)
        expect(api.saving.writeFailed).toBe(false)
        expect(api.saving.diskFlushFailed).toBe(true)
        expect(await settle(api.flushSaves({ persistOnDisk: true }))).toBe(true)
        expect(api.saving.diskFlushFailed).toBe(false)
    })
})

describe('autosave failure path (#114)', () => {
    test('keeps a rejected write visible until its queued changes save', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        state.db.first = 1
        fake.faults.patch.push('archive-rejection')
        expect(await settle(api.flushSaves())).toBe(false)
        expect(api.saving.state).toBe(false)
        expect(api.saving.writeFailed).toBe(true)
        expect(fake.server.db.first).toBe(0)
        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db.first).toBe(1)
        expect(api.saving.writeFailed).toBe(false)
    })

    test('a patch that failed before reaching the server is sent again when another device saved meanwhile', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        fake.foreign((db) => { db.remote = 2 })
        // authFetch retries a network error three times; all four fail.
        fake.faults.patch.push('network-error', 'network-error', 'network-error', 'network-error')
        await edit((db) => { db.first = 1 })
        await settle(new Promise((r) => setTimeout(r, 10_000)))
        await edit((db) => { db.later = 1 })

        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db).toMatchObject({ first: 1, later: 1, remote: 2 })
        expect(state.db).toMatchObject({ first: 1, later: 1, remote: 2 })
    })

    test('the retry also carries the failed attempt\'s character and module edits, not only root keys', async () => {
        vi.useFakeTimers()
        const start = {
            ...initialDb(),
            characters: [{ chaId: 'c1', name: 'A', chats: [] }],
            modules: [{ id: 'm1', name: 'M', lorebook: [] }],
        }
        const { api, fake } = await boot(start)
        fake.foreign((db) => { db.remote = 2 })
        fake.faults.patch.push('network-error', 'network-error', 'network-error', 'network-error')
        await edit((db) => { db.characters[0].name = 'B'; db.modules[0].name = 'N'; db.first = 1 })
        await settle(new Promise((r) => setTimeout(r, 10_000)))

        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db).toMatchObject({ first: 1, remote: 2 })
        expect(fake.server.db.characters[0].name).toBe('B')
        expect(fake.server.db.modules[0].name).toBe('N')
        expect(state.db.characters[0].name).toBe('B')
        expect(state.db.modules[0].name).toBe('N')
    })

    test('a failed rebase read keeps the etag held before it, so the retry rebases instead of overwriting the other device', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        fake.foreign((db) => { db.remote = 2 })
        fake.faults.read.push('network-error', 'network-error', 'network-error', 'network-error')
        await edit((db) => { db.first = 1 })

        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db).toMatchObject({ first: 1, remote: 2 })
        expect(state.db).toMatchObject({ first: 1, remote: 2 })
        expect(fake.calls.filter((call) => call.route === 'write')).toEqual([])
    })
})

describe('autosave deadline (#114)', () => {
    test('a patch that never answers fails after the deadline, and the edits made meanwhile reach the server', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        fake.faults.patch.push('hang')
        await edit((db) => { db.first = 1 })
        expect(fake.calls.filter((call) => call.route === 'patch')).toHaveLength(1)
        await edit((db) => { db.later = 1 })

        const immediate = Promise.resolve(api.requestImmediateSave())
        // The wait ends with the attempt that got no answer instead of
        // starting more of them; the edits stay queued.
        expect(await settle(api.flushSaves(), 3 * 60_000)).toBe(false)
        await settle(immediate, 60_000)
        // The loop retries on its own after the backoff.
        await settle(new Promise((r) => setTimeout(r, 10_000)))
        expect(fake.server.db).toMatchObject({ first: 1, later: 1 })
        expect(api.saving.state).toBe(false)
        expect(await settle(api.flushSaves())).toBe(true)
    })

    test('a rebase read that never answers fails, and the retry still keeps the other device\'s change', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        fake.foreign((db) => { db.remote = 2 })
        fake.faults.read.push('hang')
        await edit((db) => { db.first = 1 })
        await settle(new Promise((r) => setTimeout(r, 3 * 60_000)))

        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db).toMatchObject({ first: 1, remote: 2 })
        expect(fake.calls.filter((call) => call.route === 'write')).toEqual([])
    })

    test('a patch the server applied but whose answer was lost ends on the server once, with the other device\'s change', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        fake.faults.patch.push('apply-then-hang')
        await edit((db) => { db.items.push('b'); db.first = 1 })
        expect(fake.server.db.items).toEqual(['a', 'b'])
        fake.foreign((db) => { db.remote = 2 })

        expect(await settle(api.flushSaves())).toBe(false)
        await settle(new Promise((r) => setTimeout(r, 10_000)))
        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db).toMatchObject({ first: 1, remote: 2, items: ['a', 'b'] })
        expect(state.db).toMatchObject({ first: 1, remote: 2, items: ['a', 'b'] })
    })

    test('a full write the server applied but whose answer was lost ends on the server once, with the other device\'s change', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot()
        fake.faults.patch.push('own-conflict')
        fake.faults.write.push('apply-then-hang')
        await edit((db) => { db.items.push('b') })
        expect(fake.server.db.items).toEqual(['a', 'b'])
        fake.foreign((db) => { db.remote = 2 })

        expect(await settle(api.flushSaves())).toBe(false)
        await settle(new Promise((r) => setTimeout(r, 10_000)))
        expect(await settle(api.flushSaves())).toBe(true)
        expect(fake.server.db).toMatchObject({ remote: 2, items: ['a', 'b'] })
        expect(state.db).toMatchObject({ remote: 2, items: ['a', 'b'] })
    })
})

describe('refreshDatabaseFromServer concurrent edits (#phase9)', () => {
    test('preserves concurrent local edits made while /api/read is in flight and persists them on flush', async () => {
        vi.useFakeTimers()
        const start: Db = {
            ...initialDb(),
            characters: [{ chaId: 'c1', name: 'A', chats: [{ id: 'ch1', name: 'ch1', _stub: true }] }],
        }
        const { api, fake } = await boot(start)
        fake.foreign((db) => {
            db.characters[0].chats.push({ id: 'ch2', name: 'ch2', _stub: true })
        })

        let releaseRead!: () => void
        const readGate = new Promise<void>((resolve) => { releaseRead = resolve })
        let readEntered!: () => void
        const readStarted = new Promise<void>((resolve) => { readEntered = resolve })
        let interceptNextRead = true
        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (interceptNextRead && String(input).startsWith('/api/read')) {
                interceptNextRead = false
                readEntered()
                await readGate
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            const refreshPromise = api.refreshDatabaseFromServer()
            await readStarted
            state.db.botPresets[0].name = 'Edited'
            state.db.characters[0].name = 'Renamed A'
            await tick()
            releaseRead()

            expect(await settle(refreshPromise)).toBe(true)
            expect(state.db.botPresets[0].name).toBe('Edited')
            expect(state.db.characters[0].name).toBe('Renamed A')
            expect(state.db.characters[0].chats.map((c: any) => c.id)).toEqual(['ch1', 'ch2'])

            expect(await settle(api.flushSaves())).toBe(true)
            expect(fake.server.db.botPresets[0].name).toBe('Edited')
            expect(fake.server.db.characters[0].name).toBe('Renamed A')
            expect(fake.server.db.characters[0].chats.map((c: any) => c.id)).toEqual(['ch1', 'ch2'])
        } finally {
            globalThis.fetch = baseFetch
        }
    })

    test('preserves server preset/module/plugin additions and local prepended chat order + selection across refresh', async () => {
        vi.useFakeTimers()
        const start: Db = {
            ...initialDb(),
            botPresets: [{ id: 'p1', name: 'P1', mainPrompt: 'base' }],
            botPresetsId: 0,
            modules: [{ id: 'm1', name: 'M1' }],
            plugins: [{ name: 'pl1', script: 'v1' }],
            characters: [{ chaId: 'c1', name: 'A', chatPage: 0, chats: [{ id: 'old1', name: 'old1', _stub: true }, { id: 'old2', name: 'old2', _stub: true }] }],
        }
        const { api, fake } = await boot(start)
        fake.foreign((db) => {
            db.botPresets.push({ id: 'p2', name: 'P2', mainPrompt: 'srv' })
            db.modules.push({ id: 'm2', name: 'M2' })
            db.plugins.push({ name: 'pl2', script: 's2' })
            db.characters[0].chats.push({ id: 'sNew', name: 'sNew', _stub: true })
        })

        let releaseRead!: () => void
        const readGate = new Promise<void>((resolve) => { releaseRead = resolve })
        let readEntered!: () => void
        const readStarted = new Promise<void>((resolve) => { readEntered = resolve })
        let interceptNextRead = true
        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (interceptNextRead && String(input).startsWith('/api/read')) {
                interceptNextRead = false
                readEntered()
                await readGate
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            const refreshPromise = api.refreshDatabaseFromServer()
            await readStarted
            state.db.botPresets[0].mainPrompt = 'edited-p1'
            state.db.modules[0].name = 'M1-edited'
            state.db.plugins[0].script = 'local-v1'
            state.db.characters[0].chats.unshift({ id: 'new0', name: 'new0', _stub: true })
            state.db.characters[0].chatPage = 0
            await tick()
            releaseRead()

            expect(await settle(refreshPromise)).toBe(true)
            expect(state.db.botPresets.map((p: any) => p.id)).toEqual(['p1', 'p2'])
            expect(state.db.botPresets[0].mainPrompt).toBe('edited-p1')
            expect(state.db.modules.map((m: any) => [m.id, m.name])).toEqual([['m1', 'M1-edited'], ['m2', 'M2']])
            expect(state.db.plugins.map((p: any) => [p.name, p.script])).toEqual([['pl1', 'local-v1'], ['pl2', 's2']])
            expect(state.db.characters[0].chats.map((c: any) => c.id)).toEqual(['new0', 'old1', 'old2', 'sNew'])
            expect(state.db.characters[0].chatPage).toBe(0)

            expect(await settle(api.flushSaves())).toBe(true)
            expect(fake.server.db.botPresets.map((p: any) => p.id)).toEqual(['p1', 'p2'])
            expect(fake.server.db.characters[0].chats.map((c: any) => c.id)).toEqual(['new0', 'old1', 'old2', 'sNew'])
        } finally {
            globalThis.fetch = baseFetch
        }
    })
})

describe('refreshDatabaseFromServer without patch sync (#phase10)', () => {
    test('flushes dirty edits without deadlocking, applies server root when clean, and aborts on mid-read edit', async () => {
        vi.useFakeTimers()
        const start: Db = { ...initialDb(), username: 'before' }
        const { api, fake } = await boot(start, { patchSync: false })

        // 1) Dirty edit flushes before reading instead of waiting on refreshTask itself.
        await edit((db) => { db.first = 7 })
        fake.foreign((db) => { db.username = 'server-after' })
        expect(await settle(api.refreshDatabaseFromServer())).toBe(true)
        expect(state.db.username).toBe('server-after')

        // 2) Clean refresh accepts remote root values over local 'before'.
        fake.foreign((db) => { db.username = 'server-clean-2' })
        expect(await settle(api.refreshDatabaseFromServer())).toBe(true)
        expect(state.db.username).toBe('server-clean-2')

        // 3) Mid-read local edit aborts refresh cleanly without clobbering local state.
        let releaseRead!: () => void
        const readGate = new Promise<void>((resolve) => { releaseRead = resolve })
        let readEntered!: () => void
        const readStarted = new Promise<void>((resolve) => { readEntered = resolve })
        let intercept = true
        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (intercept && String(input).startsWith('/api/read')) {
                intercept = false
                readEntered()
                await readGate
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            fake.foreign((db) => { db.username = 'server-overwritten' })
            const refreshPromise = api.refreshDatabaseFromServer()
            await readStarted
            state.db.later = 99
            await tick()
            releaseRead()

            expect(await settle(refreshPromise)).toBe(false)
            expect(state.db.later).toBe(99)
            expect(state.db.username).toBe('server-clean-2')
        } finally {
            globalThis.fetch = baseFetch
        }
    })

    test('flushes once without spinning when entered right after debounce sets changed=true while autosave sleeps (#phase11)', async () => {
        vi.useFakeTimers()
        const { api, fake } = await boot({ ...initialDb(), username: 'before' }, { patchSync: false })

        state.db.first = 7
        await tick()
        // At +500ms the saveTimeout fires (changed=true) while the 200ms autosave loop is asleep (next wake +600ms).
        await vi.advanceTimersByTimeAsync(500)
        expect(fake.calls.filter((c) => c.route === 'write')).toHaveLength(0)

        const baseFetch = globalThis.fetch
        let mutatedOnRead = false
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (!mutatedOnRead && String(input).startsWith('/api/read')) {
                mutatedOnRead = true
                fake.foreign((db) => { db.username = 'server-after' })
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            // Do not advance timers inside settle(): refresh must resolve cleanly without spinning.
            expect(await api.refreshDatabaseFromServer()).toBe(true)
            expect(fake.calls.filter((c) => c.route === 'write')).toHaveLength(1)
            expect(fake.server.db.first).toBe(7)
            expect(state.db.username).toBe('server-after')
        } finally {
            globalThis.fetch = baseFetch
        }
    })
})

describe('foreign conflict baseline rebase & archived warnings (#phase11)', () => {
    test('foreign revision conflict on the same tracked character preserves independently added server chat across retry', async () => {
        vi.useFakeTimers()
        const start: Db = {
            ...initialDb(),
            characters: [{ chaId: 'c1', name: 'A', chatPage: 0, chats: [{ id: 'old', name: 'Old', _stub: true }] }],
        }
        const { api, fake } = await boot(start)
        fake.foreign((db) => {
            db.characters[0].chats.push({ id: 'remote', name: 'Remote', _stub: true })
        })

        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input).startsWith('/api/chat-content/')) {
                return new Response(JSON.stringify({ success: true }), {
                    status: 200,
                    headers: { 'content-type': 'application/json' },
                })
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            state.db.characters[0].name = 'Edited A'
            state.db.characters[0].chats.unshift({ id: 'local', name: 'Local', message: [{ role: 'user', data: 'hi' }] })
            state.db.characters[0].chatPage = 0
            api.trackCharacterForSave('c1')
            await tick()

            expect(await settle(api.flushSaves())).toBe(true)
            expect(fake.calls.filter((c) => c.route === 'patch').length).toBeGreaterThanOrEqual(2)
            expect(fake.calls.some((c) => c.route === 'read')).toBe(true)
            expect(state.db.characters[0].chats.map((c: any) => c.id)).toEqual(['local', 'old', 'remote'])
            expect(fake.server.db.characters[0].chats.map((c: any) => c.id)).toEqual(['local', 'old', 'remote'])
            expect(fake.server.db.characters[0].name).toBe('Edited A')
        } finally {
            globalThis.fetch = baseFetch
        }
    })

    test('refresh emits dropped-edits warning only for actually edited archived characters, not tracked reverted ones', async () => {
        vi.useFakeTimers()
        const start: Db = {
            ...initialDb(),
            characters: [
                { chaId: 'a', name: 'Alpha', desc: 'base', chats: [] },
                { chaId: 'b', name: 'Beta', desc: 'same', chats: [] },
            ],
        }
        const { api, fake } = await boot(start)
        const { notifyError } = await import('./alert')
        vi.mocked(notifyError).mockClear()

        // 1) Tracked then reverted character b is archived remotely on foreign conflict -> NO warning.
        state.db.characters[1].desc = 'temp'
        api.trackCharacterForSave('b')
        await tick()
        state.db.characters[1].desc = 'same'
        await tick()
        fake.foreign((db) => {
            db.remote = 1
            db.characters = [db.characters[0]]
            db.nodeOnlyArchivedCharacters = [{ chaId: 'b', name: 'Beta' }]
        })
        expect(await settle(api.flushSaves())).toBe(true)
        expect(notifyError).not.toHaveBeenCalled()

        // 2) Dirty unsaved edit on character a archived remotely -> warns user once.
        state.db.characters[0].desc = 'dirty-unsaved'
        api.trackCharacterForSave('a')
        await tick()
        fake.foreign((db) => {
            db.characters = []
            db.nodeOnlyArchivedCharacters = [{ chaId: 'b', name: 'Beta' }, { chaId: 'a', name: 'Alpha' }]
        })
        expect(await settle(api.refreshDatabaseFromServer())).toBe(true)
        expect(notifyError).toHaveBeenCalledTimes(1)
    })
})

describe('subsequent root save & hydrated reverted chat durability (#phase12)', () => {
    test('subsequent unrelated settings save does not truncate another client appended reply (#phase12)', async () => {
        vi.useFakeTimers()
        const initialChat = {
            id: 'chat1',
            name: 'Chat 1',
            message: Array.from({ length: 5 }, (_, i) => ({ role: i % 2 ? 'char' : 'user', data: `m${i + 1}`, chatId: `id-${i + 1}` })),
        }
        const start: Db = {
            ...initialDb(),
            characters: [{ chaId: 'c1', name: 'A', chatPage: 0, chats: [structuredClone(initialChat)] }],
        }
        const { api, fake } = await boot(start)
        const { decodeRisuSave, encodeRisuSaveLegacy } = await import('./storage/risuSave')
        const { messageFingerprints, prefixFingerprint } = await import('./storage/chatFingerprint')
        const { selectedCharID } = await import('./stores.svelte')
        selectedCharID.set(0)
        await tick()

        const bodies = new Map<string, any>([['c1\0chat1', structuredClone(initialChat)]])
        let chatPostCalls = 0
        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            if (url.startsWith('/api/chat-content/')) {
                const parts = url.split('?')[0].split('/')
                const chaId = decodeURIComponent(parts[3] ?? '')
                const headers = new Headers(init?.headers)
                const chatId = headers.get('x-chat-id') ?? ''
                const method = (init?.method ?? 'GET').toUpperCase()
                const key = `${chaId}\0${chatId}`
                if (method === 'GET') {
                    const stored = bodies.get(key)
                    if (!stored) return new Response(null, { status: 404 })
                    const countHdr = headers.get('x-chat-base-count')
                    const fpHdr = headers.get('x-chat-base-fp')
                    if (countHdr && fpHdr) {
                        const count = Number(countHdr)
                        const fps = messageFingerprints(stored.message.slice(0, count))
                        if (count <= stored.message.length && prefixFingerprint(fps, count) === fpHdr) {
                            return new Response(encodeRisuSaveLegacy({ ...stored, message: stored.message.slice(count) }), {
                                status: 200,
                                headers: { 'content-type': 'application/octet-stream', 'x-chat-delta-base': String(count) },
                            })
                        }
                    }
                    return new Response(encodeRisuSaveLegacy(stored), {
                        status: 200,
                        headers: { 'content-type': 'application/octet-stream' },
                    })
                }
                if (method === 'POST') {
                    chatPostCalls += 1
                    const bodyBytes = new Uint8Array(init?.body as ArrayBufferLike)
                    const decoded = await decodeRisuSave(bodyBytes) as any
                    const countHdr = headers.get('x-chat-base-count')
                    const fpHdr = headers.get('x-chat-base-fp')
                    if (countHdr && fpHdr) {
                        const stored = bodies.get(key)
                        const count = Number(countHdr)
                        const totalHdr = headers.get('x-chat-base-total-count')
                        const totalFpHdr = headers.get('x-chat-base-total-fp')
                        const totalCount = totalHdr ? Number(totalHdr) : count
                        const totalFp = totalFpHdr ?? fpHdr
                        if (
                            !stored
                            || stored.message.length !== totalCount
                            || prefixFingerprint(messageFingerprints(stored.message.slice(0, count)), count) !== fpHdr
                            || prefixFingerprint(messageFingerprints(stored.message), totalCount) !== totalFp
                        ) {
                            return new Response(JSON.stringify({ code: 'CHAT_DELTA_BASE_MISMATCH' }), {
                                status: 409,
                                headers: { 'content-type': 'application/json' },
                            })
                        }
                        decoded.message = stored.message.slice(0, count).concat(decoded.message)
                    }
                    bodies.set(key, decoded)
                    return new Response(JSON.stringify({ success: true }), {
                        status: 200,
                        headers: { 'content-type': 'application/json' },
                    })
                }
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            // Save #1: Client A edits/saves 5 messages.
            state.db.characters[0].chats[0].message[4].data = 'm5-saved'
            api.trackChatForSave('c1', 'chat1')
            await tick()
            expect(await settle(api.flushSaves())).toBe(true)
            expect(chatPostCalls).toBe(1)
            expect(bodies.get('c1\0chat1').message).toHaveLength(5)

            // Client B appends message 6 on server (plus remote root change).
            bodies.get('c1\0chat1').message.push({ role: 'char', data: 'm6-remote', chatId: 'id-6' })
            fake.foreign((db) => {
                db.characters[0].chats[0].lastDate = 2000
                db.remote = 77
            })

            // Client A edits an unrelated root setting -> Save #2 must NOT re-upload or truncate m6!
            state.db.first = 42
            await tick()
            expect(await settle(api.flushSaves())).toBe(true)
            expect(chatPostCalls).toBe(1)
            expect(bodies.get('c1\0chat1').message.map((m: any) => m.data)).toEqual([
                'm1', 'm2', 'm3', 'm4', 'm5-saved', 'm6-remote',
            ])
            expect(fake.server.db.first).toBe(42)
            expect(fake.server.db.remote).toBe(77)
        } finally {
            globalThis.fetch = baseFetch
        }
    })

    test('hydrated edited-then-reverted chat on archived character with stub baseline emits no warning (#phase12)', async () => {
        vi.useFakeTimers()
        const stubChat = { id: 'a1', name: 'A1', lastDate: 10, _stub: true }
        const start: Db = {
            ...initialDb(),
            characters: [{
                chaId: 'a',
                name: 'Alpha',
                desc: 'same',
                chatPage: 0,
                chats: [{ id: 'a1', name: 'A1', lastDate: 10, _placeholder: true, message: [], note: '', localLore: [], fmIndex: -1 }],
            }],
        }
        const { api, fake } = await boot(start)
        // Server baseline has production _stub: true.
        fake.server.db.characters[0].chats = [structuredClone(stubChat)]
        const { ensureChatHydrated } = await import('./storage/chatStorage')
        const { encodeRisuSaveLegacy } = await import('./storage/risuSave')
        const { notifyError } = await import('./alert')
        vi.mocked(notifyError).mockClear()

        const prevRaf = globalThis.requestAnimationFrame
        globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => setTimeout(() => cb(0), 0) as unknown as number)
        const baseFetch = globalThis.fetch
        const hydratedBody = { id: 'a1', name: 'A1', lastDate: 10, note: '', localLore: [], fmIndex: -1, message: [{ role: 'user', data: 'hydrated-same' }] }
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            if (String(input).startsWith('/api/chat-content/')) {
                return new Response(encodeRisuSaveLegacy(hydratedBody), {
                    status: 200,
                    headers: { 'content-type': 'application/octet-stream' },
                })
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            const hydrated = await settle(ensureChatHydrated(state.db.characters[0].chats, 0, 'a'))
            expect(hydrated?.message?.[0]?.data).toBe('hydrated-same')

            // Edit then revert back to hydrated body -> track -> archive remotely -> zero warning.
            state.db.characters[0].chats[0].message[0].data = 'temp-edit'
            api.trackCharacterForSave('a')
            api.trackChatForSave('a', 'a1')
            await tick()
            state.db.characters[0].chats[0].message[0].data = 'hydrated-same'
            await tick()
            fake.foreign((db) => {
                db.characters = []
                db.nodeOnlyArchivedCharacters = [{ chaId: 'a', name: 'Alpha' }]
            })
            expect(await settle(api.flushSaves())).toBe(true)
            expect(notifyError).not.toHaveBeenCalled()
        } finally {
            globalThis.requestAnimationFrame = prevRaf
            globalThis.fetch = baseFetch
        }
    })

    test('mid-upload edit during parked /api/chat-content POST persists on 2nd flush and survives reload (#phase13)', async () => {
        vi.useFakeTimers()
        const start: Db = {
            ...initialDb(),
            characters: [{
                chaId: 'c1',
                name: 'Aria',
                desc: 'same',
                chatPage: 0,
                chats: [{
                    id: 'chat1',
                    name: 'Main',
                    lastDate: 1000,
                    note: '',
                    localLore: [],
                    fmIndex: -1,
                    message: [
                        { role: 'user', data: 'm1', chatId: 'id-1' },
                        { role: 'char', data: 'm2', chatId: 'id-2' },
                    ],
                }],
            }],
        }
        const { api } = await boot(start)
        const { decodeRisuSave, encodeRisuSaveLegacy } = await import('./storage/risuSave')
        const { messageFingerprints, prefixFingerprint } = await import('./storage/chatFingerprint')

        const bodies = new Map<string, any>()
        let chatPostCalls = 0
        let parkFirstPost = true
        let notifyFirstPostParked!: () => void
        const firstPostParked = new Promise<void>((r) => { notifyFirstPostParked = r })
        let releaseFirstPost!: () => void
        const firstPostGate = new Promise<void>((r) => { releaseFirstPost = r })

        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = (init?.method ?? 'GET').toUpperCase()
            if (url.startsWith('/api/chat-content/')) {
                const headers = new Headers(init?.headers)
                const chatId = headers.get('x-chat-id') ?? 'chat1'
                const chaId = decodeURIComponent(url.split('/')[3] ?? '')
                const key = `${chaId}\0${chatId}`
                if (method === 'GET') {
                    const stored = bodies.get(key)
                    if (!stored) return new Response(JSON.stringify({ error: 'not found' }), { status: 404 })
                    return new Response(encodeRisuSaveLegacy(stored), {
                        status: 200,
                        headers: { 'content-type': 'application/octet-stream' },
                    })
                }
                if (method === 'POST') {
                    chatPostCalls += 1
                    const bodyBytes = new Uint8Array(init?.body as ArrayBufferLike)
                    const decoded = await decodeRisuSave(bodyBytes) as any
                    const countHdr = headers.get('x-chat-base-count')
                    const fpHdr = headers.get('x-chat-base-fp')
                    if (countHdr !== null && fpHdr) {
                        const stored = bodies.get(key)
                        const count = Number(countHdr)
                        const totalHdr = headers.get('x-chat-base-total-count')
                        const totalFpHdr = headers.get('x-chat-base-total-fp')
                        const totalCount = totalHdr ? Number(totalHdr) : count
                        const totalFp = totalFpHdr ?? fpHdr
                        if (
                            !stored
                            || stored.message.length !== totalCount
                            || prefixFingerprint(messageFingerprints(stored.message.slice(0, count)), count) !== fpHdr
                            || prefixFingerprint(messageFingerprints(stored.message), totalCount) !== totalFp
                        ) {
                            return new Response(JSON.stringify({ code: 'CHAT_DELTA_BASE_MISMATCH' }), {
                                status: 409,
                                headers: { 'content-type': 'application/json' },
                            })
                        }
                        decoded.message = stored.message.slice(0, count).concat(decoded.message)
                    }
                    bodies.set(key, decoded)
                    if (parkFirstPost) {
                        parkFirstPost = false
                        notifyFirstPostParked()
                        await firstPostGate
                    }
                    return new Response(JSON.stringify({ success: true }), {
                        status: 200,
                        headers: { 'content-type': 'application/json' },
                    })
                }
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            state.db.characters[0].chats[0].message[1].data = 'm2-upload1'
            api.trackChatForSave('c1', 'chat1')
            await tick()
            const flush1 = api.flushSaves()
            await firstPostParked
            expect(bodies.get('c1\0chat1').message.map((m: any) => m.data)).toEqual(['m1', 'm2-upload1'])

            // While POST #1 is parked after encoding, edit locally and track again.
            state.db.characters[0].chats[0].message.push({ role: 'char', data: 'm3-mid-upload', chatId: 'id-3' })
            api.trackChatForSave('c1', 'chat1')
            await tick()
            releaseFirstPost()
            expect(await settle(flush1)).toBe(true)

            // Flush cycle must persist m3-mid-upload instead of skipping via polluted digest.
            expect(await settle(api.flushSaves())).toBe(true)
            expect(chatPostCalls).toBe(2)
            expect(bodies.get('c1\0chat1').message.map((m: any) => m.data)).toEqual([
                'm1', 'm2-upload1', 'm3-mid-upload',
            ])

            const { fetchChatFromServer } = await import('./storage/chatStorage')
            const reloaded = await settle(fetchChatFromServer('c1', 0, 'chat1'))
            expect(reloaded?.message?.map((m: any) => m.data)).toEqual([
                'm1', 'm2-upload1', 'm3-mid-upload',
            ])
        } finally {
            globalThis.fetch = baseFetch
        }
    })
})

describe('anti-starvation max-wait debounce, streaming deepTouch & parallel chat flush (W3 2D/4A + W5)', () => {
    test('continuous edits every 200ms trigger a debounced save by 3000ms instead of starving forever', async () => {
        vi.useFakeTimers()
        const { fake } = await boot()

        // Edit every 200ms for 3,200ms — shorter than the 500ms debounce each time.
        for (let step = 1; step <= 16; step++) {
            state.db.first = step
            await tick()
            await vi.advanceTimersByTimeAsync(200)
        }
        await vi.dynamicImportSettled()

        // Must have flushed at least once by ~3200ms (anti-starvation cap = 3000ms)
        expect(fake.calls.filter((c) => c.route === 'patch').length).toBeGreaterThanOrEqual(1)
        expect(fake.server.db.first).toBeGreaterThanOrEqual(14)
    })

    test('streaming skips repeated deepTouch/saves and flushImmediate re-enqueues active stream even after mid-stream drain (W5 Guardrail 4A)', async () => {
        vi.useFakeTimers()
        const start: Db = {
            ...initialDb(),
            characters: [{
                chaId: 'c1',
                name: 'Aria',
                chatPage: 0,
                chats: [{
                    id: 'chat1',
                    name: 'Main',
                    note: '',
                    localLore: [],
                    fmIndex: -1,
                    isStreaming: false,
                    message: [
                        { role: 'user', data: 'hello', chatId: 'm1' },
                        { role: 'char', data: '', chatId: 'm2' },
                    ],
                }],
            }],
        }
        const { api } = await boot(start)
        const { selectedCharID } = await import('./stores.svelte')
        const { decodeRisuSave } = await import('./storage/risuSave')

        selectedCharID.set(0)
        await tick()

        const savedBodies = new Map<string, any>()
        let chatPostCalls = 0
        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            if (url.startsWith('/api/chat-content/') && (init?.method ?? 'GET').toUpperCase() === 'POST') {
                chatPostCalls++
                const bodyBytes = new Uint8Array(init?.body as ArrayBufferLike)
                const decoded = await decodeRisuSave(bodyBytes) as any
                const headers = new Headers(init?.headers)
                const chatId = headers.get('x-chat-id') ?? 'chat1'
                const chaId = decodeURIComponent(url.split('?')[0].split('/')[3] ?? '')
                const key = `${chaId}\0${chatId}`
                const countHdr = headers.get('x-chat-base-count')
                if (countHdr !== null && savedBodies.has(key)) {
                    const prev = savedBodies.get(key)
                    decoded.message = prev.message.slice(0, Number(countHdr)).concat(decoded.message)
                }
                savedBodies.set(key, decoded)
                return new Response(JSON.stringify({ success: true }), {
                    status: 200,
                    headers: { 'content-type': 'application/json' },
                })
            }
            if (url.startsWith('/api/db/flush')) {
                return new Response(JSON.stringify({ ok: true }), {
                    status: 200,
                    headers: { 'content-type': 'application/json' },
                })
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            // Start streaming
            state.db.characters[0].chats[0].isStreaming = true
            await tick()

            // Simulate 15 streaming chunk updates while isStreaming = true
            for (let i = 1; i <= 15; i++) {
                state.db.characters[0].chats[0].message[1].data = `chunk-${i}`
                await tick()
                await vi.advanceTimersByTimeAsync(125)
            }
            // Streaming chunks must NOT trigger debounced autosaves on their own
            expect(chatPostCalls).toBe(0)

            // Now an unrelated root setting save runs mid-stream and drains changeTracker.chat
            state.db.first = 5
            await tick()
            expect(await settle(api.flushSaves())).toBe(true)
            expect(savedBodies.get('c1\0chat1')?.message?.[1]?.data).toBe('chunk-15')
            const postsAfterMidDrain = chatPostCalls

            // More chunks arrive AFTER changeTracker.chat was drained
            state.db.characters[0].chats[0].message[1].data = 'chunk-25-latest'
            await tick()
            await vi.advanceTimersByTimeAsync(125)

            // User closes tab / switches away (pagehide -> flushImmediate): W5 guardrail MUST re-enqueue active streaming chat!
            window.dispatchEvent(new Event('pagehide'))
            await vi.advanceTimersByTimeAsync(50)
            await vi.dynamicImportSettled()
            expect(chatPostCalls).toBe(postsAfterMidDrain + 1)
            expect(savedBodies.get('c1\0chat1')?.message?.[1]?.data).toBe('chunk-25-latest')

            // Stream finishes (isStreaming = false) -> effect re-attaches deepTouch & triggers authoritative save
            state.db.characters[0].chats[0].message[1].data = 'final-complete-reply'
            state.db.characters[0].chats[0].isStreaming = false
            await tick()
            await vi.advanceTimersByTimeAsync(1000)
            await vi.dynamicImportSettled()
            expect(savedBodies.get('c1\0chat1')?.message?.[1]?.data).toBe('final-complete-reply')
        } finally {
            globalThis.fetch = baseFetch
        }
    })

    test('bounded parallel chat flush runs up to 4 chats concurrently and aborts queued launches on TimeoutError', async () => {
        vi.useFakeTimers()
        const chars = Array.from({ length: 6 }, (_, i) => ({
            chaId: `char-${i}`,
            name: `Char ${i}`,
            chatPage: 0,
            chats: [{
                id: `chat-${i}`,
                name: `Chat ${i}`,
                note: '',
                localLore: [],
                fmIndex: -1,
                message: [{ role: 'user', data: `init-${i}`, chatId: `m-${i}` }],
            }],
        }))
        const { api } = await boot({ ...initialDb(), characters: chars })

        let inFlight = 0
        let peakInFlight = 0
        let totalPosts = 0
        const gates: Array<() => void> = []
        const baseFetch = globalThis.fetch
        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            if (url.startsWith('/api/chat-content/') && (init?.method ?? 'GET').toUpperCase() === 'POST') {
                totalPosts++
                inFlight++
                peakInFlight = Math.max(peakInFlight, inFlight)
                try {
                    await new Promise<void>((resolve) => { gates.push(resolve) })
                    return new Response(JSON.stringify({ success: true }), {
                        status: 200,
                        headers: { 'content-type': 'application/json' },
                    })
                } finally {
                    inFlight--
                }
            }
            return baseFetch(input, init)
        }) as typeof fetch

        try {
            // 1) 6 dirty chats -> peak concurrency capped at 4, all 6 finish cleanly
            for (let i = 0; i < 6; i++) {
                state.db.characters[i].chats[0].message[0].data = `v2-${i}`
                api.trackChatForSave(`char-${i}`, `chat-${i}`)
            }
            await tick()
            const flushP = api.flushSaves()
            await vi.advanceTimersByTimeAsync(10)
            expect(peakInFlight).toBe(4)
            expect(inFlight).toBe(4)

            // Release first 4, then release remaining 2
            while (gates.length > 0) gates.shift()!()
            await vi.advanceTimersByTimeAsync(10)
            expect(inFlight).toBe(2)
            while (gates.length > 0) gates.shift()!()

            expect(await settle(flushP)).toBe(true)
            expect(totalPosts).toBe(6)
            expect(peakInFlight).toBe(4)

            // 2) TimeoutError aborts remaining queued launches (chats 4 & 5 never start)
            const launchedAfterTimeout = new Set<string>()
            const timeoutGates: Array<() => void> = []
            const deltaSpy = vi.spyOn(api.forageStorage.realStorage, 'saveChatContentDelta')
                .mockImplementation(async (chaId: string) => {
                    launchedAfterTimeout.add(chaId)
                    if (chaId === 'char-0') {
                        throw new DOMException('Request timed out', 'TimeoutError')
                    }
                    await new Promise<void>((resolve) => { timeoutGates.push(resolve) })
                    return 'ok'
                })
            try {
                for (let i = 0; i < 6; i++) {
                    state.db.characters[i].chats[0].message[0].data = `v3-${i}`
                    api.trackChatForSave(`char-${i}`, `chat-${i}`)
                }
                await tick()
                const timeoutFlush = api.flushSaves()
                await vi.advanceTimersByTimeAsync(10)
                // Worker 0 threw TimeoutError immediately; release the other 3 in-flight workers
                while (timeoutGates.length > 0) timeoutGates.shift()!()
                // Advance past triggerSave's 500ms backoff sleep (before the next 200ms poll at 600ms)
                await vi.advanceTimersByTimeAsync(500)
                expect(await timeoutFlush).toBe(false)
                // Only the initial 4 workers launched; queued chats 4 & 5 were aborted before launch
                expect(launchedAfterTimeout.size).toBe(4)
                expect(launchedAfterTimeout.has('char-4')).toBe(false)
                expect(launchedAfterTimeout.has('char-5')).toBe(false)
            } finally {
                deltaSpy.mockRestore()
            }
        } finally {
            globalThis.fetch = baseFetch
        }
    })
})
