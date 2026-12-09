import { afterEach, beforeAll, describe, expect, test, vi } from 'vitest'
import { get } from 'svelte/store'
import {
    ChatDeltaConflictError,
    createChatDeltaSync,
    isChatDeltaConflictError,
    type ChatCopyStore,
    type ChatDeltaTransport,
} from '../storage/chatDeltaSync'
import {
    chatSyncConflicts,
    clearChatSyncConflict,
    conflictsByCharacter,
    forgetCharacterConflicts,
    getChatSyncConflict,
    recordChatSyncConflict,
    resetChatSyncConflicts,
    totalSyncConflicts,
} from './chatSyncConflict'
import { chatMetadataFingerprint, messageFingerprints, prefixFingerprint } from '../storage/chatFingerprint'

function memoryCopies(): ChatCopyStore {
    const map = new Map<string, any>()
    return {
        get: async (k) => (map.has(k) ? structuredClone(map.get(k)) : null),
        put: async (k, c) => { map.set(k, structuredClone(c)) },
    }
}

function fakeServer(initial: any) {
    let stored = structuredClone(initial)
    const matches = (base: { count: number; fp: string; totalCount?: number; totalFp?: string; metaFp?: string }) =>
        base.count <= stored.message.length
        && prefixFingerprint(messageFingerprints(stored.message.slice(0, base.count)), base.count) === base.fp
        && (typeof base.totalCount !== 'number' || (
            base.totalCount === stored.message.length
            && prefixFingerprint(messageFingerprints(stored.message), base.totalCount) === base.totalFp
        ))
        && (base.metaFp === undefined || chatMetadataFingerprint(stored) === base.metaFp)
    const versionOf = () => ({
        count: stored.message.length,
        fp: prefixFingerprint(messageFingerprints(stored.message), stored.message.length),
        metaFp: chatMetadataFingerprint(stored),
    })
    const transport: ChatDeltaTransport = {
        fetchChatContentDelta: vi.fn(async (_a, _i, _c, base) => {
            const rawMetaFp = chatMetadataFingerprint(stored)
            const serverVersion = versionOf()
            if (base && matches(base)) {
                return {
                    chat: structuredClone({ ...stored, message: stored.message.slice(base.count) }),
                    deltaBase: base.count,
                    rawMetaFp,
                    serverVersion,
                }
            }
            return { chat: structuredClone(stored), deltaBase: null, rawMetaFp, serverVersion }
        }),
        saveChatContentDelta: vi.fn(async (_a, _i, _c, chat, base) => {
            const body = structuredClone(chat)
            if (base) {
                if (!matches(base)) return 'base-mismatch' as const
                body.message = stored.message.slice(0, base.count).concat(body.message)
            }
            stored = body
            return 'ok' as const
        }),
    }
    return { transport, get stored() { return stored }, set stored(v) { stored = v } }
}

afterEach(() => {
    resetChatSyncConflicts()
})

describe('chatSyncConflict store', () => {
    test('records, queries, derives by character, and clears conflicts cleanly', () => {
        expect(get(totalSyncConflicts)).toBe(0)
        recordChatSyncConflict({
            chaId: 'char-a',
            chatId: 'chat-1',
            kind: 'conflicting-append',
            conflictIds: ['m9'],
            missingRefIds: [],
            message: 'conflict 1',
            detectedAt: 100,
            proactive: false,
        })
        recordChatSyncConflict({
            chaId: 'char-a',
            chatId: 'chat-2',
            kind: 'unresolved-ref',
            conflictIds: [],
            missingRefIds: ['m2'],
            message: 'conflict 2',
            detectedAt: 200,
        })
        recordChatSyncConflict({
            chaId: 'char-b',
            chatId: 'chat-3',
            kind: 'retry-exhausted',
            conflictIds: [],
            missingRefIds: [],
            message: 'conflict 3',
            detectedAt: 300,
        })

        expect(get(totalSyncConflicts)).toBe(3)
        expect(getChatSyncConflict(get(chatSyncConflicts), { chaId: 'char-a', chatId: 'chat-1' })?.conflictIds).toEqual(['m9'])
        expect(get(conflictsByCharacter).get('char-a')).toHaveLength(2)
        expect(get(conflictsByCharacter).get('char-b')).toHaveLength(1)

        clearChatSyncConflict({ chaId: 'char-a', chatId: 'chat-1' })
        expect(get(totalSyncConflicts)).toBe(2)
        expect(getChatSyncConflict(get(chatSyncConflicts), { chaId: 'char-a', chatId: 'chat-1' })).toBeUndefined()

        forgetCharacterConflicts('char-a')
        expect(get(totalSyncConflicts)).toBe(1)
        expect(get(conflictsByCharacter).has('char-a')).toBe(false)
        expect(get(conflictsByCharacter).get('char-b')).toHaveLength(1)

        resetChatSyncConflicts()
        expect(get(totalSyncConflicts)).toBe(0)
    })
})

describe('ChatDeltaConflictError & onLateConflict', () => {
    test('preserves exact legacy error messages while exposing structured fields', async () => {
        const server = fakeServer({
            id: 'chat1',
            name: 'Chat',
            note: '',
            localLore: [],
            fmIndex: -1,
            message: [{ role: 'user', data: 'm0', chatId: 'id-0' }],
        })
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = structuredClone((await sync.fetchChat('char-1', 0, 'chat1'))!)

        // Trigger conflicting-append on concurrent append
        server.stored.message.push({ role: 'char', data: 'remote-v1', chatId: 'dup-id' })
        chat.message.push({ role: 'char', data: 'local-v2', chatId: 'dup-id' })
        let caught: unknown
        try {
            await sync.saveChat('char-1', 0, 'chat1', chat)
        } catch (err) {
            caught = err
        }
        expect(isChatDeltaConflictError(caught)).toBe(true)
        const conflictErr = caught as ChatDeltaConflictError
        expect(conflictErr.message).toBe('Chat delta save conflict: conflicting message ID on concurrent append')
        expect(conflictErr.kind).toBe('conflicting-append')
        expect(conflictErr.chaId).toBe('char-1')
        expect(conflictErr.chatId).toBe('chat1')
        expect(conflictErr.conflictIds).toEqual(['dup-id'])

        // Trigger retry-exhausted
        const alwaysMismatch: ChatDeltaTransport = {
            fetchChatContentDelta: vi.fn(async () => ({
                chat: structuredClone(server.stored),
                deltaBase: null,
            })),
            saveChatContentDelta: vi.fn(async () => 'base-mismatch' as const),
        }
        const retrySync = createChatDeltaSync(alwaysMismatch, memoryCopies())
        const c2 = structuredClone((await retrySync.fetchChat('char-2', 0, 'chat2'))!)
        c2.note = 'changed'
        let retryErr: unknown
        try {
            await retrySync.saveChat('char-2', 0, 'chat2', c2)
        } catch (err) {
            retryErr = err
        }
        expect(isChatDeltaConflictError(retryErr)).toBe(true)
        expect((retryErr as ChatDeltaConflictError).kind).toBe('retry-exhausted')
        expect((retryErr as ChatDeltaConflictError).message).toBe('Chat delta save conflict after reconciliation retries')
    })

    test('onLateConflict fires proactively on mid-save late collision and clears on subsequent clean save', async () => {
        const server = fakeServer({
            id: 'chat1',
            name: 'Chat',
            note: '',
            localLore: [],
            fmIndex: -1,
            message: [{ role: 'user', data: 'm0', chatId: 'id-0' }],
        })
        const lateEvents: { chaId: string; chatId: string; conflictIds: string[] }[] = []
        const sync = createChatDeltaSync(server.transport, memoryCopies(), {
            onLateConflict: (info) => {
                lateEvents.push(info)
                recordChatSyncConflict({
                    chaId: info.chaId,
                    chatId: info.chatId,
                    kind: 'conflicting-append',
                    conflictIds: info.conflictIds,
                    missingRefIds: [],
                    message: 'Chat delta save conflict: conflicting message ID on concurrent append',
                    detectedAt: Date.now(),
                    proactive: true,
                })
            },
        })
        const liveChat = structuredClone((await sync.fetchChat('char-1', 0, 'chat1'))!)

        // Remote appends id-shared while local edits note -> triggers reconciliation
        server.stored.message.push({ role: 'char', data: 'remote-shared', chatId: 'id-shared' })
        liveChat.note = 'local-note'

        let parkMergeSave!: () => void
        const mergeSaveParked = new Promise<void>((r) => { parkMergeSave = r })
        let releaseMergeSave!: () => void
        const mergeSaveGate = new Promise<void>((r) => { releaseMergeSave = r })
        const saveSpy = server.transport.saveChatContentDelta as any
        const realSave = saveSpy.getMockImplementation()
        let callNo = 0
        saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
            callNo++
            const res = await realSave(a, i, c, body, base)
            if (callNo === 2) {
                parkMergeSave()
                await mergeSaveGate
            }
            return res
        })

        const savePromise = sync.saveChat('char-1', 0, 'chat1', liveChat)
        await mergeSaveParked
        // While merge save is in flight, liveChat receives a colliding late addition with id-shared
        liveChat.message.push({ role: 'char', data: 'late-local-diverged', chatId: 'id-shared' })
        releaseMergeSave()
        await savePromise

        expect(lateEvents).toEqual([{ chaId: 'char-1', chatId: 'chat1', conflictIds: ['id-shared'] }])
        const recorded = getChatSyncConflict(get(chatSyncConflicts), { chaId: 'char-1', chatId: 'chat1' })
        expect(recorded?.proactive).toBe(true)
        expect(recorded?.conflictIds).toEqual(['id-shared'])

        // Next save fails closed until the duplicate colliding id-shared is resolved
        await expect(sync.saveChat('char-1', 0, 'chat1', liveChat)).rejects.toMatchObject({
            kind: 'conflicting-append',
            conflictIds: ['id-shared'],
        })

        // Resolve the duplicate ID in liveChat -> subsequent save succeeds
        const dupIdx = liveChat.message.findIndex((m: any) => m.data === 'late-local-diverged')
        liveChat.message[dupIdx].chatId = 'id-fresh'
        await sync.saveChat('char-1', 0, 'chat1', liveChat)
        clearChatSyncConflict({ chaId: 'char-1', chatId: 'chat1' })
        expect(getChatSyncConflict(get(chatSyncConflicts), { chaId: 'char-1', chatId: 'chat1' })).toBeUndefined()
    })
})

describe('save-loop fail-closed conflict isolation (W5 Guardrail 1C)', () => {
    const originalFetch = globalThis.fetch

    beforeAll(() => {
        ;(window as any).BroadcastChannel = undefined
    })

    afterEach(() => {
        vi.clearAllTimers()
        vi.useRealTimers()
        globalThis.fetch = originalFetch
        vi.restoreAllMocks()
    })

    test('healthy chat B persists to server while conflicted chat A rejects root commit without 5x retry storm and flushSaves returns false', async () => {
        vi.useFakeTimers()
        vi.resetModules()

        const startDb: any = {
            characters: [
                {
                    chaId: 'char-a',
                    name: 'Alice',
                    chatPage: 0,
                    chats: [{
                        id: 'chat-a',
                        name: 'Alice Chat',
                        note: '',
                        localLore: [],
                        fmIndex: -1,
                        message: [{ role: 'user', data: 'a0', chatId: 'a0' }],
                    }],
                },
                {
                    chaId: 'char-b',
                    name: 'Bob',
                    chatPage: 0,
                    chats: [{
                        id: 'chat-b',
                        name: 'Bob Chat',
                        note: '',
                        localLore: [],
                        fmIndex: -1,
                        message: [{ role: 'user', data: 'b0', chatId: 'b0' }],
                    }],
                },
            ],
            botPresets: [{ id: 'p1', name: 'P' }],
            modules: [],
            first: 0,
        }

        const state = (await import('svelte/internal/client')).proxy({ db: structuredClone(startDb) })
        const tick = (await import('svelte')).tick
        const notifyError = vi.fn()
        const alertError = vi.fn()

        vi.doMock('../stores.svelte', async () => ({
            DBState: { get db() { return state.db }, set db(v: any) { state.db = v } },
            selectedCharID: (await import('svelte/store')).writable(-1),
        }))
        vi.doMock('../storage/database.svelte', () => ({
            getDatabase: () => state.db,
            setDatabase: (db: any) => { state.db = db },
            getCurrentCharacter: () => null,
            isChatStub: (chat: any) => Boolean(chat && chat._stub === true && !Array.isArray(chat.message)),
            normalizeChat: (chat: any) => chat,
        }))
        vi.doMock('../alert', () => ({ alertError, notifyError, notifyInfo: vi.fn() }))
        for (const id of [
            'streamsaver', '../plugins/plugins.svelte', '../parser/parser.svelte',
            '../characterCards', '../update', '../gui/animation', '../gui/colorscheme', '../gui/guisize',
            '../observer.svelte', '../characters', '../hotkey', '../process/modules', '../requestLog',
        ]) vi.doMock(id, () => ({}))
        vi.doMock('../log', () => ({ addLog: vi.fn() }))
        vi.doMock('../util', () => ({ sleep: (ms: number) => new Promise((r) => setTimeout(r, ms)) }))
        vi.doMock('../platform', () => ({ supportsPatchSync: true }))

        const api = await import('../globalApi.svelte')
        const { chatSyncConflicts: liveConflicts } = await import('./chatSyncConflict')
        const { decodeRisuSave, encodeRisuSaveLegacy } = await import('../storage/risuSave')
        const { messageFingerprints: fpsFn, prefixFingerprint: prefFn } = await import('../storage/chatFingerprint')

        const serverBodies = new Map<string, any>([
            ['char-a\0chat-a', structuredClone(startDb.characters[0].chats[0])],
            ['char-b\0chat-b', structuredClone(startDb.characters[1].chats[0])],
        ])
        let patchCalls = 0
        let writeCalls = 0
        let chatAPostCalls = 0
        let chatBPostCalls = 0

        globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
            const url = String(input)
            const method = (init?.method ?? 'GET').toUpperCase()
            if (url.startsWith('/api/patch')) {
                patchCalls++
                return new Response(JSON.stringify({ success: true, etag: 'e1' }), {
                    status: 200,
                    headers: { 'content-type': 'application/json' },
                })
            }
            if (url.startsWith('/api/write')) {
                writeCalls++
                return new Response(JSON.stringify({ success: true, etag: 'e1' }), {
                    status: 200,
                    headers: { 'content-type': 'application/json' },
                })
            }
            if (url.startsWith('/api/chat-content/')) {
                const headers = new Headers(init?.headers)
                const chatId = headers.get('x-chat-id') ?? ''
                const chaId = decodeURIComponent(url.split('?')[0].split('/')[3] ?? '')
                const key = `${chaId}\0${chatId}`
                if (method === 'GET') {
                    const stored = serverBodies.get(key)
                    if (!stored) return new Response(null, { status: 404 })
                    return new Response(encodeRisuSaveLegacy(stored), {
                        status: 200,
                        headers: { 'content-type': 'application/octet-stream' },
                    })
                }
                if (method === 'POST') {
                    if (chaId === 'char-a') chatAPostCalls++
                    if (chaId === 'char-b') chatBPostCalls++
                    const bodyBytes = new Uint8Array(init?.body as ArrayBufferLike)
                    const decoded = await decodeRisuSave(bodyBytes) as any
                    const countHdr = headers.get('x-chat-base-count')
                    const fpHdr = headers.get('x-chat-base-fp')
                    if (countHdr !== null && fpHdr) {
                        const stored = serverBodies.get(key)
                        const count = Number(countHdr)
                        const totalHdr = headers.get('x-chat-base-total-count')
                        const totalFpHdr = headers.get('x-chat-base-total-fp')
                        const totalCount = totalHdr ? Number(totalHdr) : count
                        const totalFp = totalFpHdr ?? fpHdr
                        if (
                            !stored
                            || stored.message.length !== totalCount
                            || prefFn(fpsFn(stored.message.slice(0, count)), count) !== fpHdr
                            || prefFn(fpsFn(stored.message), totalCount) !== totalFp
                        ) {
                            return new Response(JSON.stringify({ code: 'CHAT_DELTA_BASE_MISMATCH' }), {
                                status: 409,
                                headers: { 'content-type': 'application/json' },
                            })
                        }
                        decoded.message = stored.message.slice(0, count).concat(decoded.message)
                    }
                    serverBodies.set(key, decoded)
                    return new Response(JSON.stringify({ success: true }), {
                        status: 200,
                        headers: { 'content-type': 'application/json' },
                    })
                }
            }
            return new Response(JSON.stringify({ error: `unexpected ${url}` }), { status: 404 })
        }) as typeof fetch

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

        // Seed base for chat-a via a clean initial save
        state.db.characters[0].chats[0].message.push({ role: 'char', data: 'a1', chatId: 'a1' })
        api.trackChatForSave('char-a', 'chat-a')
        await tick()
        expect(await api.flushSaves()).toBe(true)
        patchCalls = 0
        chatAPostCalls = 0

        // Now create a conflicting-append on server for chat-a, AND a healthy edit on chat-b
        serverBodies.get('char-a\0chat-a').message.push({ role: 'char', data: 'remote-conflict', chatId: 'dup-x' })
        state.db.characters[0].chats[0].message.push({ role: 'char', data: 'local-conflict', chatId: 'dup-x' })
        state.db.characters[1].chats[0].message.push({ role: 'char', data: 'b1-healthy', chatId: 'b1' })
        state.db.first = 99
        api.trackChatForSave('char-a', 'chat-a')
        api.trackChatForSave('char-b', 'chat-b')
        await tick()

        // Flush MUST return false (fail-closed, blocking premature model-job claims)
        expect(await api.flushSaves()).toBe(false)

        // Healthy chat B WAS persisted to server despite chat A's conflict!
        expect(chatBPostCalls).toBe(1)
        expect(serverBodies.get('char-b\0chat-b').message.map((m: any) => m.data)).toEqual(['b0', 'b1-healthy'])

        // Root DB patch/write was NOT committed (fail-closed)
        expect(patchCalls).toBe(0)
        expect(writeCalls).toBe(0)

        // Conflict recorded in reactive store + throttled toast fired once (no modal alertError)
        const recorded = get(liveConflicts).get('char-a\0chat-a')
        expect(recorded?.kind).toBe('conflicting-append')
        expect(recorded?.conflictIds).toEqual(['dup-x'])
        expect(notifyError).toHaveBeenCalledTimes(1)
        expect(alertError).not.toHaveBeenCalled()

        // No 5x retry storm even after advancing 20s of virtual time!
        const postsAfterFlush = chatAPostCalls
        await vi.advanceTimersByTimeAsync(20_000)
        expect(chatAPostCalls).toBe(postsAfterFlush)
    })
})
