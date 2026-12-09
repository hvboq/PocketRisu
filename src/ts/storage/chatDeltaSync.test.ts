import { describe, expect, test, vi } from 'vitest'
import {
    CACHE_MIN_MESSAGES,
    ChatDeltaConflictError,
    createChatDeltaSync,
    isChatDeltaConflictError,
    type ChatCopyStore,
    type ChatDeltaTransport,
} from './chatDeltaSync'
import * as chatFingerprint from './chatFingerprint'
import { chatMetadataFingerprint, deterministicLegacyMessageId, messageFingerprints, prefixFingerprint } from './chatFingerprint'
import { computeClientChatBodyDigest } from './chatBodyDigest'

const msg = (i: number, data = `message ${i}`) => ({ role: (i % 2 ? 'char' : 'user') as 'char' | 'user', data, chatId: `m${i}`, time: i })
const chatOf = (n: number, extra: Record<string, unknown> = {}) => ({ id: 'chat', name: 'Chat', note: '', localLore: [], fmIndex: -1, message: Array.from({ length: n }, (_, i) => msg(i)), ...extra }) as any

// A fake server holding one chat that verifies prefixes and metadata fingerprint like server.cjs.
function fakeServer(initial: any) {
    let stored = structuredClone(initial)
    const matches = (base: { count: number, fp: string, totalCount?: number, totalFp?: string, metaFp?: string }) =>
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

function memoryCopies(): ChatCopyStore & { map: Map<string, any> } {
    const map = new Map<string, any>()
    return { map, get: async (k) => (map.has(k) ? structuredClone(map.get(k)) : null), put: async (k, c) => { map.set(k, structuredClone(c)) } }
}

const settle = () => new Promise((r) => setTimeout(r, 0))

describe('chat delta sync — loading', () => {
    test('first open fetches the whole chat and keeps a copy of long chats', async () => {
        const server = fakeServer(chatOf(CACHE_MIN_MESSAGES + 10))
        const copies = memoryCopies()
        const sync = createChatDeltaSync(server.transport, copies)
        const chat = await sync.fetchChat('char', 0, 'chat')
        expect(chat).toEqual(server.stored)
        expect((server.transport.fetchChatContentDelta as any).mock.calls[0][3]).toBeNull()
        await settle()
        expect(copies.map.get('char|chat')).toEqual(server.stored)
    })

    test('reopening with a copy receives only the new messages and assembles the full chat', async () => {
        const server = fakeServer(chatOf(60))
        const copies = memoryCopies()
        const sync = createChatDeltaSync(server.transport, copies)
        await sync.fetchChat('char', 0, 'chat'); await settle()
        server.stored = { ...server.stored, note: 'changed note', message: [...server.stored.message, msg(60), msg(61)] }
        const fetched = await createChatDeltaSync(server.transport, copies).fetchChat('char', 0, 'chat')
        const lastCall = (server.transport.fetchChatContentDelta as any).mock.results.at(-1).value
        expect((await lastCall).deltaBase).toBe(60)
        expect((await lastCall).chat.message).toHaveLength(2)
        expect(fetched).toEqual(server.stored)
    })

    test('a copy that no longer matches (older message edited elsewhere) falls back to the whole chat', async () => {
        const server = fakeServer(chatOf(60))
        const copies = memoryCopies()
        await createChatDeltaSync(server.transport, copies).fetchChat('char', 0, 'chat'); await settle()
        server.stored.message[3] = msg(3, 'edited on another device')
        const fetched = await createChatDeltaSync(server.transport, copies).fetchChat('char', 0, 'chat')
        expect(fetched).toEqual(server.stored)
        expect(fetched!.message[3].data).toBe('edited on another device')
    })

    test('a broken local store never blocks loading', async () => {
        const server = fakeServer(chatOf(60))
        const broken: ChatCopyStore = { get: async () => { throw new Error('quota') }, put: async () => { throw new Error('quota') } }
        expect(await createChatDeltaSync(server.transport, broken).fetchChat('char', 0, 'chat')).toEqual(server.stored)
    })
})

describe('chat delta sync — saving', () => {
    async function opened(n = 60) {
        const server = fakeServer(chatOf(n))
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = await sync.fetchChat('char', 0, 'chat')
        return { server, sync, chat: structuredClone(chat)! }
    }
    const lastSave = (server: ReturnType<typeof fakeServer>) => (server.transport.saveChatContentDelta as any).mock.calls.at(-1)

    test('appended messages go out alone and the server ends up with the whole chat', async () => {
        const { server, sync, chat } = await opened()
        chat.message.push(msg(60), msg(61))
        await sync.saveChat('char', 0, 'chat', chat)
        const [, , , body, base] = lastSave(server)
        expect(base.count).toBe(60)
        expect(body.message).toHaveLength(2)
        expect(server.stored).toEqual(chat)
    })

    test('a reroll (last message replaced) sends only from the changed message', async () => {
        const { server, sync, chat } = await opened()
        chat.message[59] = msg(59, 'rerolled answer')
        await sync.saveChat('char', 0, 'chat', chat)
        const [, , , body, base] = lastSave(server)
        expect(base.count).toBe(59)
        expect(body.message.map((m: any) => m.data)).toEqual(['rerolled answer'])
        expect(server.stored).toEqual(chat)
    })

    test('deleting and editing older messages still leaves the server identical to the client', async () => {
        const { server, sync, chat } = await opened()
        chat.message.splice(10, 5)
        chat.message[2] = msg(2, 'edited early message')
        chat.scriptstate = { hp: 3 }
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSave(server)[4].count).toBe(2)
        expect(server.stored).toEqual(chat)
    })

    test('a server that changed underneath (another device) preserves independent appends and supports explicit local edits (#phase17)', async () => {
        // Subcase A: remote edits m0 while local only appends m60 -> reconciliation preserves both.
        {
            const { server, sync, chat } = await opened()
            server.stored = { ...server.stored, message: server.stored.message.map((m: any, i: number) => (i === 0 ? msg(0, 'other device') : m)) }
            chat.message.push(msg(60))
            await sync.saveChat('char', 0, 'chat', chat)
            expect(server.stored).toEqual(chat)
            expect(server.stored.message[0].data).toBe('other device')
            expect(server.stored.message[60].data).toBe('message 60')
        }
        // Subcase B: both devices edit m0 -> local edit wins via versioned rewrite from index 0.
        {
            const { server, sync, chat } = await opened()
            server.stored = { ...server.stored, message: server.stored.message.map((m: any, i: number) => (i === 0 ? msg(0, 'other device') : m)) }
            chat.message[0] = msg(0, 'local device edit')
            chat.message.push(msg(60))
            const callsBefore = (server.transport.saveChatContentDelta as any).mock.calls.length
            await sync.saveChat('char', 0, 'chat', chat)
            const calls = (server.transport.saveChatContentDelta as any).mock.calls
            expect(calls.length - callsBefore).toBe(2)
            expect(calls.at(-2)[4]).toMatchObject({ count: 0, totalCount: 60 })
            expect(calls.at(-1)[4]).toMatchObject({ count: 0, totalCount: 60 })
            expect(server.stored).toEqual(chat)
        }
    })

    test('a chat never loaded from the server is saved in full, then as deltas', async () => {
        const server = fakeServer({ ...chatOf(0) })
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = chatOf(3)
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSave(server)[4]).toBeNull()
        chat.message.push(msg(3))
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSave(server)[4].count).toBe(3)
        expect(server.stored).toEqual(chat)
    })

    test('meta-only save preserves remotely appended messages, reconciles live chat, and survives a 2nd save (#phase12/#phase13)', async () => {
        const { server, sync, chat } = await opened(5)
        server.stored = { ...server.stored, message: [...server.stored.message, msg(5, 'remote tail')] }
        chat.note = 'local note update'
        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.note).toBe('local note update')
        expect(server.stored.message).toHaveLength(6)
        expect(server.stored.message[5].data).toBe('remote tail')
        expect(chat.message).toHaveLength(6)
        expect(chat.message[5].data).toBe('remote tail')

        // Second metadata-only save on the same chat object must keep the reconciled 6th message.
        chat.note = 'second note update'
        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.note).toBe('second note update')
        expect(server.stored.message).toHaveLength(6)
        expect(server.stored.message[5].data).toBe('remote tail')
    })

    test('intervening local appends during parked remote-tail merge are preserved (#phase13)', async () => {
        const { server, sync, chat } = await opened(5)
        server.stored = { ...server.stored, message: [...server.stored.message, msg(5, 'remote tail')] }

        let releaseMerge!: () => void
        const mergeGate = new Promise<void>((r) => { releaseMerge = r })
        let mergeParked!: () => void
        const mergeStarted = new Promise<void>((r) => { mergeParked = r })
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
            if (base && base.count === 6 && base.totalCount === 6) {
                mergeParked()
                await mergeGate
            }
            return real(a, i, c, body, base)
        })

        chat.note = 'meta-during-stream'
        const pending = sync.saveChat('char', 0, 'chat', chat)
        await mergeStarted
        chat.message.push(msg(6, 'local stream'))
        releaseMerge()
        await pending

        expect(chat.message.map((m: any) => m.data)).toEqual([
            'message 0', 'message 1', 'message 2', 'message 3', 'message 4', 'remote tail', 'local stream',
        ])
        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.message.map((m: any) => m.data)).toEqual([
            'message 0', 'message 1', 'message 2', 'message 3', 'message 4', 'remote tail', 'local stream',
        ])
    })

    test('in-place edit of existing message during parked merge POST preserves both local edit and remote reply on next save (#phase14)', async () => {
        const { server, sync, chat } = await opened(1)
        server.stored = { ...server.stored, message: [...server.stored.message, msg(1, 'remote-reply')] }

        let releaseMerge!: () => void
        const mergeGate = new Promise<void>((r) => { releaseMerge = r })
        let mergeParked!: () => void
        const mergeStarted = new Promise<void>((r) => { mergeParked = r })
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
            if (base && base.count === 2 && base.totalCount === 2) {
                mergeParked()
                await mergeGate
            }
            return real(a, i, c, body, base)
        })

        chat.note = 'note-v1'
        const firstSave = sync.saveChat('char', 0, 'chat', chat)
        await mergeStarted
        chat.message[0].data = 'm0-in-place-edited'
        releaseMerge()
        await firstSave

        // Remote reply must already be spliced in alongside the edited local message.
        expect(chat.message.map((m: any) => m.data)).toEqual(['m0-in-place-edited', 'remote-reply'])

        // Follow-up save must persist both the edited first message and the remote reply.
        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.note).toBe('note-v1')
        expect(server.stored.message.map((m: any) => m.data)).toEqual(['m0-in-place-edited', 'remote-reply'])
    })

    test('in-place edit during parked metadata merge against remote edit on another message keeps both edits on reload (#phase15)', async () => {
        const { server, sync, chat } = await opened(2)
        server.stored = { ...server.stored, message: [msg(0, 'message 0'), msg(1, 'B-remote-edit')] }

        let releaseMerge!: () => void
        const mergeGate = new Promise<void>((r) => { releaseMerge = r })
        let mergeParked!: () => void
        const mergeStarted = new Promise<void>((r) => { mergeParked = r })
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
            if (base && base.count === 2 && base.totalCount === 2) {
                mergeParked()
                await mergeGate
            }
            return real(a, i, c, body, base)
        })

        chat.note = 'note-two-edits'
        const firstSave = sync.saveChat('char', 0, 'chat', chat)
        await mergeStarted
        chat.message[0].data = 'A-local-edit'
        releaseMerge()
        await firstSave

        expect(chat.message.map((m: any) => m.data)).toEqual(['A-local-edit', 'B-remote-edit'])

        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.note).toBe('note-two-edits')
        expect(server.stored.message.map((m: any) => m.data)).toEqual(['A-local-edit', 'B-remote-edit'])
        const reloaded = await createChatDeltaSync(server.transport, memoryCopies()).fetchChat('char', 0, 'chat')
        expect(reloaded?.message.map((m: any) => m.data)).toEqual(['A-local-edit', 'B-remote-edit'])
    })

    test('parked local middle insertion with or without chatId preserves neighbor order on reload (#phase16)', async () => {
        // 2A: Remote edits B -> B', local inserts X (with chatId) between A and B during parked metadata retry.
        {
            const { server, sync, chat } = await opened(2)
            server.stored = { ...server.stored, message: [msg(0, 'message 0'), msg(1, 'B-remote-edit')] }
            let releaseMerge!: () => void
            const mergeGate = new Promise<void>((r) => { releaseMerge = r })
            let mergeParked!: () => void
            const mergeStarted = new Promise<void>((r) => { mergeParked = r })
            const save = server.transport.saveChatContentDelta as any
            const real = save.getMockImplementation()
            save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.count === 2 && base.totalCount === 2) {
                    mergeParked()
                    await mergeGate
                }
                return real(a, i, c, body, base)
            })

            chat.note = 'note-insert-mid-id'
            const firstSave = sync.saveChat('char', 0, 'chat', chat)
            await mergeStarted
            chat.message.splice(1, 0, { role: 'user', data: 'X-inserted', chatId: 'mid-x', time: 99 })
            releaseMerge()
            await firstSave

            expect(chat.message.map((m: any) => m.data)).toEqual(['message 0', 'X-inserted', 'B-remote-edit'])
            await sync.saveChat('char', 0, 'chat', chat)
            expect(server.stored.message.map((m: any) => m.data)).toEqual(['message 0', 'X-inserted', 'B-remote-edit'])
            const reloaded = await createChatDeltaSync(server.transport, memoryCopies()).fetchChat('char', 0, 'chat')
            expect(reloaded?.message.map((m: any) => m.data)).toEqual(['message 0', 'X-inserted', 'B-remote-edit'])
        }

        // 2B: Remote edits B -> B', local inserts script message X (without chatId) between A and B during parked retry.
        {
            const { server, sync, chat } = await opened(2)
            server.stored = { ...server.stored, message: [msg(0, 'message 0'), msg(1, 'B-remote-edit')] }
            let releaseMerge!: () => void
            const mergeGate = new Promise<void>((r) => { releaseMerge = r })
            let mergeParked!: () => void
            const mergeStarted = new Promise<void>((r) => { mergeParked = r })
            const save = server.transport.saveChatContentDelta as any
            const real = save.getMockImplementation()
            save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.count === 2 && base.totalCount === 2) {
                    mergeParked()
                    await mergeGate
                }
                return real(a, i, c, body, base)
            })

            chat.note = 'note-insert-mid-noid'
            const firstSave = sync.saveChat('char', 0, 'chat', chat)
            await mergeStarted
            chat.message.splice(1, 0, { role: 'user', data: 'X-no-id', time: 99 })
            releaseMerge()
            await firstSave

            expect(chat.message.map((m: any) => m.data)).toEqual(['message 0', 'X-no-id', 'B-remote-edit'])
            await sync.saveChat('char', 0, 'chat', chat)
            expect(server.stored.message.map((m: any) => m.data)).toEqual(['message 0', 'X-no-id', 'B-remote-edit'])
            const reloaded = await createChatDeltaSync(server.transport, memoryCopies()).fetchChat('char', 0, 'chat')
            expect(reloaded?.message.map((m: any) => m.data)).toEqual(['message 0', 'X-no-id', 'B-remote-edit'])
        }

        // 2C: Remote appends R1, local inserts X between A and B during parked metadata retry.
        {
            const { server, sync, chat } = await opened(2)
            server.stored = { ...server.stored, message: [msg(0, 'message 0'), msg(1, 'message 1'), msg(2, 'R1-remote')] }
            let releaseMerge!: () => void
            const mergeGate = new Promise<void>((r) => { releaseMerge = r })
            let mergeParked!: () => void
            const mergeStarted = new Promise<void>((r) => { mergeParked = r })
            const save = server.transport.saveChatContentDelta as any
            const real = save.getMockImplementation()
            save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.count === 3 && base.totalCount === 3) {
                    mergeParked()
                    await mergeGate
                }
                return real(a, i, c, body, base)
            })

            chat.note = 'note-insert-mid-append'
            const firstSave = sync.saveChat('char', 0, 'chat', chat)
            await mergeStarted
            chat.message.splice(1, 0, { role: 'user', data: 'X-inserted', chatId: 'mid-x-append', time: 99 })
            releaseMerge()
            await firstSave

            expect(chat.message.map((m: any) => m.data)).toEqual(['message 0', 'X-inserted', 'message 1', 'R1-remote'])
            await sync.saveChat('char', 0, 'chat', chat)
            expect(server.stored.message.map((m: any) => m.data)).toEqual(['message 0', 'X-inserted', 'message 1', 'R1-remote'])
            const reloaded = await createChatDeltaSync(server.transport, memoryCopies()).fetchChat('char', 0, 'chat')
            expect(reloaded?.message.map((m: any) => m.data)).toEqual(['message 0', 'X-inserted', 'message 1', 'R1-remote'])
        }
    })

    test('independent concurrent appends on both non-empty and empty bases merge both messages cleanly (#phase14)', async () => {
        // Non-empty base [M0] + R on server vs [M0] + L on client
        const { server, sync, chat } = await opened(1)
        server.stored = { ...server.stored, message: [...server.stored.message, { role: 'char', data: 'R-server', chatId: 'r-srv', time: 1 }] }
        chat.message.push({ role: 'user', data: 'L-client', chatId: 'l-cli', time: 2 })
        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.message.map((m: any) => m.data)).toEqual(['message 0', 'R-server', 'L-client'])
        expect(chat.message.map((m: any) => m.data)).toEqual(['message 0', 'R-server', 'L-client'])
        const reloaded = await createChatDeltaSync(server.transport, memoryCopies()).fetchChat('char', 0, 'chat')
        expect(reloaded?.message.map((m: any) => m.data)).toEqual(['message 0', 'R-server', 'L-client'])

        // Empty base [] + R on server vs [] + L on client
        const srvEmpty = fakeServer(chatOf(0))
        const syncEmpty = createChatDeltaSync(srvEmpty.transport, memoryCopies())
        const emptyChat = (await syncEmpty.fetchChat('char', 0, 'chat'))!
        srvEmpty.stored = { ...srvEmpty.stored, message: [{ role: 'char', data: 'R-first', chatId: 'r-0', time: 1 }] }
        emptyChat.message.push({ role: 'user', data: 'L-first', chatId: 'l-0', time: 2 })
        await syncEmpty.saveChat('char', 0, 'chat', emptyChat)
        expect(srvEmpty.stored.message.map((m: any) => m.data)).toEqual(['R-first', 'L-first'])
        expect(emptyChat.message.map((m: any) => m.data)).toEqual(['R-first', 'L-first'])
    })

    test('legacy chat without message chatId persists normalized IDs for bookmarks on first save and conflict retry (#phase15)', async () => {
        const { Packr, Unpackr } = await import('msgpackr')
        const makeLegacyHarness = () => {
            const packr = new Packr({ int64AsType: 'number', useRecords: false })
            const unpackr = new Unpackr({ int64AsType: 'number', useRecords: false, mapsAsObjects: false })
            const toPlain = (v: any): any => {
                if (v instanceof Map) {
                    const out: Record<string, any> = {}
                    for (const [k, val] of v.entries()) {
                        Object.defineProperty(out, String(k), { value: toPlain(val), enumerable: true, writable: true, configurable: true })
                    }
                    return out
                }
                if (Array.isArray(v)) return v.map(toPlain)
                return v
            }
            let idSeq = 0
            const normalizeLegacyChat = (c: any) => ({
                ...c,
                message: (c.message ?? []).map((m: any) => ({
                    ...m,
                    chatId: m?.chatId || `legacy-gen-${++idSeq}`,
                })),
            })
            const serverStored: any = {
                id: 'legacy-chat',
                name: 'Legacy',
                note: '',
                localLore: [],
                fmIndex: -1,
                message: [{ role: 'user', data: 'legacy-no-id', time: 1 }],
            }
            const transport: ChatDeltaTransport = {
                fetchChatContentDelta: vi.fn(async (_a, _i, _c, base) => {
                    const rawBytes = packr.encode(serverStored)
                    const rawDecoded = toPlain(unpackr.decode(rawBytes))
                    const rawMessageFingerprints = messageFingerprints(rawDecoded.message ?? [])
                    const serverVersion = { count: rawMessageFingerprints.length, fp: prefixFingerprint(rawMessageFingerprints, rawMessageFingerprints.length) }
                    const normalized = normalizeLegacyChat(rawDecoded)
                    if (base && prefixFingerprint(rawMessageFingerprints.slice(0, base.count), base.count) === base.fp) {
                        return { chat: { ...normalized, message: normalized.message.slice(base.count) }, deltaBase: base.count, rawMessageFingerprints: rawMessageFingerprints.slice(base.count), serverVersion }
                    }
                    return { chat: normalized, deltaBase: null, rawMessageFingerprints, serverVersion }
                }),
                saveChatContentDelta: vi.fn(async (_a, _i, _c, body, base) => {
                    const srvFps = messageFingerprints(serverStored.message ?? [])
                    if (base) {
                        if (
                            base.count > serverStored.message.length
                            || prefixFingerprint(srvFps.slice(0, base.count), base.count) !== base.fp
                            || base.totalCount !== serverStored.message.length
                            || prefixFingerprint(srvFps, base.totalCount) !== base.totalFp
                        ) {
                            return 'base-mismatch' as const
                        }
                        body.message = serverStored.message.slice(0, base.count).concat(body.message)
                    }
                    serverStored.note = body.note
                    serverStored.message = body.message
                    return 'ok' as const
                }),
            }
            return { serverStored, transport }
        }

        // Case 1: First metadata/bookmark save persists generated ID so bookmark resolves on reload.
        const h1 = makeLegacyHarness()
        const sync1 = createChatDeltaSync(h1.transport, memoryCopies())
        const chat1 = (await sync1.fetchChat('char', 0, 'legacy-chat'))!
        const bookmarkedId1 = chat1.message[0].chatId
        expect(bookmarkedId1).toBeTruthy()
        expect(h1.serverStored.message[0].chatId).toBeUndefined()

        chat1.note = 'legacy-note-saved'
        await sync1.saveChat('char', 0, 'legacy-chat', chat1)
        expect((h1.transport.saveChatContentDelta as any).mock.calls).toHaveLength(1)
        expect(h1.serverStored.note).toBe('legacy-note-saved')
        expect(h1.serverStored.message[0].chatId).toBe(bookmarkedId1)

        const reloaded1 = await createChatDeltaSync(h1.transport, memoryCopies()).fetchChat('char', 0, 'legacy-chat')
        expect(reloaded1?.message[0].chatId).toBe(bookmarkedId1)

        // Follow-up append succeeds cleanly with persisted ID.
        chat1.message.push({ role: 'char', data: 'reply-after-legacy', chatId: 'new-uuid-1', time: 2 })
        await sync1.saveChat('char', 0, 'legacy-chat', chat1)
        expect((h1.transport.saveChatContentDelta as any).mock.calls).toHaveLength(2)
        expect(h1.serverStored.message.map((m: any) => m.data)).toEqual(['legacy-no-id', 'reply-after-legacy'])

        // Case 2: Conflict retry when server still holds un-ID'd message AND received remote append.
        const h2 = makeLegacyHarness()
        const sync2 = createChatDeltaSync(h2.transport, memoryCopies())
        const chat2 = (await sync2.fetchChat('char', 0, 'legacy-chat'))!
        const bookmarkedId2 = chat2.message[0].chatId
        h2.serverStored.message.push({ role: 'char', data: 'remote-reply', chatId: 'remote-1', time: 2 })

        chat2.note = 'bookmark-under-conflict'
        await sync2.saveChat('char', 0, 'legacy-chat', chat2)
        expect((h2.transport.saveChatContentDelta as any).mock.calls).toHaveLength(2)
        expect(h2.serverStored.message.map((m: any) => m.chatId)).toEqual([bookmarkedId2, 'remote-1'])
        const reloaded2 = await createChatDeltaSync(h2.transport, memoryCopies()).fetchChat('char', 0, 'legacy-chat')
        expect(reloaded2?.message[0].chatId).toBe(bookmarkedId2)

        // Case 3: Concurrent local append + remote append while server message lacks chatId.
        const h3 = makeLegacyHarness()
        const sync3 = createChatDeltaSync(h3.transport, memoryCopies())
        const chat3 = (await sync3.fetchChat('char', 0, 'legacy-chat'))!
        const bookmarkedId3 = chat3.message[0].chatId
        h3.serverStored.message.push({ role: 'char', data: 'remote-reply', chatId: 'remote-2', time: 2 })
        chat3.message.push({ role: 'user', data: 'local-append', chatId: 'local-2', time: 3 })
        await sync3.saveChat('char', 0, 'legacy-chat', chat3)
        expect(h3.serverStored.message.map((m: any) => m.chatId)).toEqual([bookmarkedId3, 'remote-2', 'local-2'])
        const reloaded3 = await createChatDeltaSync(h3.transport, memoryCopies()).fetchChat('char', 0, 'legacy-chat')
        expect(reloaded3?.message[0].chatId).toBe(bookmarkedId3)
    })

    test('two updated clients on imported ID-less chat preserve concurrent replies and remap bookmarks (#phase16)', async () => {
        const { Packr, Unpackr } = await import('msgpackr')
        const makeTwoClientHarness = () => {
            const packr = new Packr({ int64AsType: 'number', useRecords: false })
            const unpackr = new Unpackr({ int64AsType: 'number', useRecords: false, mapsAsObjects: false })
            const toPlain = (v: any): any => {
                if (v instanceof Map) {
                    const out: Record<string, any> = {}
                    for (const [k, val] of v.entries()) {
                        Object.defineProperty(out, String(k), { value: toPlain(val), enumerable: true, writable: true, configurable: true })
                    }
                    return out
                }
                if (Array.isArray(v)) return v.map(toPlain)
                return v
            }
            const normalizeLegacyChat = (c: any, indexOffset = 0) => {
                const used = new Set<string>()
                for (const m of (c.message ?? [])) {
                    if (m && typeof m.chatId === 'string' && m.chatId) used.add(m.chatId)
                }
                const cid = typeof c.id === 'string' ? c.id : ''
                return {
                    ...c,
                    message: (c.message ?? []).map((m: any, i: number) => ({
                        ...m,
                        chatId: m?.chatId || deterministicLegacyMessageId(cid, indexOffset + i, m, used),
                    })),
                }
            }
            let serverStored: any = {
                id: 'legacy-shared',
                name: 'Legacy Shared',
                note: '',
                localLore: [],
                fmIndex: -1,
                message: [{ role: 'user', data: 'imported-no-id', time: 1 }],
            }
            const transport: ChatDeltaTransport = {
                fetchChatContentDelta: vi.fn(async (_a, _i, _c, base) => {
                    const rawBytes = packr.encode(serverStored)
                    const rawDecoded = toPlain(unpackr.decode(rawBytes))
                    const rawMessageFingerprints = messageFingerprints(rawDecoded.message ?? [])
                    const serverVersion = { count: rawMessageFingerprints.length, fp: prefixFingerprint(rawMessageFingerprints, rawMessageFingerprints.length) }
                    if (base && prefixFingerprint(rawMessageFingerprints.slice(0, base.count), base.count) === base.fp) {
                        const normalized = normalizeLegacyChat({ ...rawDecoded, message: (rawDecoded.message ?? []).slice(base.count) }, base.count)
                        return { chat: normalized, deltaBase: base.count, rawMessageFingerprints: rawMessageFingerprints.slice(base.count), serverVersion }
                    }
                    const normalized = normalizeLegacyChat(rawDecoded, 0)
                    return { chat: normalized, deltaBase: null, rawMessageFingerprints, serverVersion }
                }),
                saveChatContentDelta: vi.fn(async (_a, _i, _c, chat, base) => {
                    const body = structuredClone(chat)
                    const srvFps = messageFingerprints(serverStored.message ?? [])
                    if (base) {
                        if (
                            base.count > serverStored.message.length
                            || prefixFingerprint(srvFps.slice(0, base.count), base.count) !== base.fp
                            || base.totalCount !== serverStored.message.length
                            || prefixFingerprint(srvFps, base.totalCount) !== base.totalFp
                        ) {
                            return 'base-mismatch' as const
                        }
                        body.message = serverStored.message.slice(0, base.count).concat(body.message)
                    }
                    serverStored = body
                    return 'ok' as const
                }),
            }
            return { get stored() { return serverStored }, transport }
        }

        // 1A: Browser B appends R_B and saves (persisting uuid-B); Browser A bookmarks uuid-A and saves -> B's reply survives & A's bookmarks/hypaV3 remap to uuid-B.
        {
            const h = makeTwoClientHarness()
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'legacy-shared'))!
            const chatB = (await syncB.fetchChat('char', 0, 'legacy-shared'))!
            const uuidA = chatA.message[0].chatId
            const uuidB = chatB.message[0].chatId
            expect(uuidA).toBe(uuidB)

            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-1', time: 2 })
            await syncB.saveChat('char', 0, 'legacy-shared', chatB)

            chatA.bookmarks = [uuidA]
            chatA.bookmarkNames = { [uuidA]: 'Fav' }
            chatA.hypaV3Data = { summaries: [{ text: 'sum', chatMemos: [uuidA], isImportant: false }] } as any
            await syncA.saveChat('char', 0, 'legacy-shared', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['imported-no-id', 'R_B'])
            expect(chatA.message[0].chatId).toBe(uuidB)
            expect(chatA.bookmarks).toEqual([uuidB])
            expect(chatA.bookmarkNames).toEqual({ [uuidB]: 'Fav' })
            expect((chatA.hypaV3Data as any).summaries[0].chatMemos).toEqual([uuidB])

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'legacy-shared'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['imported-no-id', 'R_B'])
            expect(reloaded.message[0].chatId).toBe(uuidB)
            expect(reloaded.bookmarks).toEqual([uuidB])
            expect(reloaded.bookmarkNames).toEqual({ [uuidB]: 'Fav' })
            expect((reloaded.hypaV3Data as any).summaries[0].chatMemos).toEqual([uuidB])
        }

        // 1B: Browser B appends R_B and saves; Browser A bookmarks uuid-A AND appends R_A and saves -> [M0(uuid-B), R_B, R_A] & bookmark resolves.
        {
            const h = makeTwoClientHarness()
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'legacy-shared'))!
            const chatB = (await syncB.fetchChat('char', 0, 'legacy-shared'))!
            const uuidA = chatA.message[0].chatId
            const uuidB = chatB.message[0].chatId
            expect(uuidA).toBe(uuidB)

            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-2', time: 2 })
            await syncB.saveChat('char', 0, 'legacy-shared', chatB)

            chatA.bookmarks = [uuidA]
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-2', time: 3 })
            await syncA.saveChat('char', 0, 'legacy-shared', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['imported-no-id', 'R_B', 'R_A'])
            expect(chatA.message[0].chatId).toBe(uuidB)
            expect(chatA.bookmarks).toEqual([uuidB])

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'legacy-shared'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['imported-no-id', 'R_B', 'R_A'])
            expect(reloaded.message[0].chatId).toBe(uuidB)
            expect(reloaded.bookmarks).toEqual([uuidB])
        }

        // 1C: Browser B only saves a note (persisting uuid-B with same message count 1); Browser A bookmarks uuid-A AND appends R_A and saves.
        {
            const h = makeTwoClientHarness()
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'legacy-shared'))!
            const chatB = (await syncB.fetchChat('char', 0, 'legacy-shared'))!
            const uuidA = chatA.message[0].chatId
            const uuidB = chatB.message[0].chatId

            chatB.note = 'b-note'
            await syncB.saveChat('char', 0, 'legacy-shared', chatB)

            chatA.bookmarks = [uuidA]
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-3', time: 3 })
            await syncA.saveChat('char', 0, 'legacy-shared', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['imported-no-id', 'R_A'])
            expect(chatA.message[0].chatId).toBe(uuidB)
            expect(chatA.bookmarks).toEqual([uuidB])
            expect(chatA.note).toBe('b-note')

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'legacy-shared'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['imported-no-id', 'R_A'])
            expect(reloaded.message[0].chatId).toBe(uuidB)
            expect(reloaded.bookmarks).toEqual([uuidB])
            expect(reloaded.note).toBe('b-note')
        }
    })

    test('writer stays open after saving ID-less script message, remote text correction + append, and first-writer metadata survive concurrent saves (#phase17)', async () => {
        const { Packr, Unpackr } = await import('msgpackr')
        const makeSharedHarness = (initialMessages: any[], { deterministic = false } = {}) => {
            const packr = new Packr({ int64AsType: 'number', useRecords: false })
            const unpackr = new Unpackr({ int64AsType: 'number', useRecords: false, mapsAsObjects: false })
            const toPlain = (v: any): any => {
                if (v instanceof Map) {
                    const out: Record<string, any> = {}
                    for (const [k, val] of v.entries()) {
                        Object.defineProperty(out, String(k), { value: toPlain(val), enumerable: true, writable: true, configurable: true })
                    }
                    return out
                }
                if (Array.isArray(v)) return v.map(toPlain)
                return v
            }
            let idSeq = 0
            const normalizeLegacyChat = (c: any, indexOffset = 0) => {
                const used = new Set<string>()
                for (const m of (c.message ?? [])) {
                    if (m && typeof m.chatId === 'string' && m.chatId) used.add(m.chatId)
                }
                const cid = typeof c.id === 'string' ? c.id : ''
                return {
                    ...c,
                    message: (c.message ?? []).map((m: any, i: number) => ({
                        ...m,
                        chatId: m?.chatId || (deterministic
                            ? deterministicLegacyMessageId(cid, indexOffset + i, m, used)
                            : `srv-gen-${++idSeq}`),
                    })),
                }
            }
            let serverStored: any = {
                id: 'shared-chat',
                name: 'Shared',
                note: '',
                localLore: [],
                fmIndex: -1,
                message: structuredClone(initialMessages),
            }
            const transport: ChatDeltaTransport = {
                fetchChatContentDelta: vi.fn(async (_a, _i, _c, base) => {
                    const rawBytes = packr.encode(serverStored)
                    const rawDecoded = toPlain(unpackr.decode(rawBytes))
                    const rawMessageFingerprints = messageFingerprints(rawDecoded.message ?? [])
                    const rawMetaFp = chatMetadataFingerprint(rawDecoded)
                    const serverVersion = {
                        count: rawMessageFingerprints.length,
                        fp: prefixFingerprint(rawMessageFingerprints, rawMessageFingerprints.length),
                        metaFp: rawMetaFp,
                    }
                    if (base && prefixFingerprint(rawMessageFingerprints.slice(0, base.count), base.count) === base.fp) {
                        const normalized = normalizeLegacyChat({ ...rawDecoded, message: (rawDecoded.message ?? []).slice(base.count) }, base.count)
                        return {
                            chat: normalized,
                            deltaBase: base.count,
                            rawMessageFingerprints: rawMessageFingerprints.slice(base.count),
                            rawMetaFp,
                            serverVersion,
                        }
                    }
                    const normalized = normalizeLegacyChat(rawDecoded, 0)
                    return { chat: normalized, deltaBase: null, rawMessageFingerprints, rawMetaFp, serverVersion }
                }),
                saveChatContentDelta: vi.fn(async (_a, _i, _c, chat, base) => {
                    const body = structuredClone(chat)
                    const srvFps = messageFingerprints(serverStored.message ?? [])
                    if (base) {
                        if (
                            base.count > serverStored.message.length
                            || prefixFingerprint(srvFps.slice(0, base.count), base.count) !== base.fp
                            || base.totalCount !== serverStored.message.length
                            || prefixFingerprint(srvFps, base.totalCount) !== base.totalFp
                            || (base.metaFp !== undefined && chatMetadataFingerprint(serverStored) !== base.metaFp)
                        ) {
                            return 'base-mismatch' as const
                        }
                        body.message = serverStored.message.slice(0, base.count).concat(body.message)
                    }
                    serverStored = body
                    return 'ok' as const
                }),
            }
            return { get stored() { return serverStored }, set stored(v) { serverStored = v }, transport }
        }

        // Finding 1A: Writer A saves an ID-less script message S, B opens + appends R_B + saves, A (still open) appends R_A + saves.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M0', chatId: 'm0', time: 1 }])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            chatA.message.push({ role: 'char', data: 'script-S' } as any)
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const persistedScriptId = chatA.message[1].chatId
            expect(persistedScriptId).toBeTruthy()

            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-1a', time: 3 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-1a', time: 4 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['M0', 'script-S', 'R_B', 'R_A'])
            expect(chatA.message[1].chatId).toBe(persistedScriptId)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['M0', 'script-S', 'R_B', 'R_A'])
            expect(reloaded.message[1].chatId).toBe(persistedScriptId)
        }

        // Finding 1B: On shared ID-less import, B corrects imported text AND appends R_B; A only appends R_A -> both changes survive.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M0-typo', time: 1 }])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message[0].data = 'M0-corrected'
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-1b', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-1b', time: 3 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['M0-corrected', 'R_B', 'R_A'])
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['M0-corrected', 'R_B', 'R_A'])
        }

        // Finding 2: First writer's bookmark, bookmarkNames, hypaV3Data and note survive second writer's append AND follow-up append; disjoint bookmarks merge.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'imported-msg', time: 1 }])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const uuidB = chatB.message[0].chatId

            chatB.bookmarks = [uuidB]
            chatB.bookmarkNames = { [uuidB]: 'B-fav' }
            chatB.hypaV3Data = { summaries: [{ text: 'B-sum', chatMemos: [uuidB], isImportant: false }] } as any
            chatB.note = 'B-note'
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-meta', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-meta', time: 3 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.bookmarks).toEqual([uuidB])
            expect(chatA.bookmarkNames).toEqual({ [uuidB]: 'B-fav' })
            expect((chatA.hypaV3Data as any).summaries[0]).toMatchObject({ text: 'B-sum', chatMemos: [uuidB] })
            expect(chatA.note).toBe('B-note')

            // Follow-up append by A still retains all of B's metadata.
            chatA.message.push({ role: 'char', data: 'R_A2', chatId: 'ra2-meta', time: 4 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['imported-msg', 'R_B', 'R_A', 'R_A2'])
            expect(reloaded.bookmarks).toEqual([uuidB])
            expect(reloaded.bookmarkNames).toEqual({ [uuidB]: 'B-fav' })
            expect((reloaded.hypaV3Data as any).summaries[0]).toMatchObject({ text: 'B-sum', chatMemos: [uuidB] })
            expect(reloaded.note).toBe('B-note')
        }

        // Finding 2B: Concurrent disjoint bookmarks, bookmarkNames and scriptstate merge losslessly across two writers.
        {
            const h = makeSharedHarness([msg(0, 'M0'), msg(1, 'M1')])
            h.stored.bookmarks = ['m0']
            h.stored.bookmarkNames = { m0: 'Keep' }
            h.stored.scriptstate = { base: 'ok' }
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.bookmarks = ['m0', 'm1']
            chatB.bookmarkNames = { m0: 'Keep', m1: 'B1' }
            chatB.scriptstate = { base: 'ok', fromB: 1 }
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-disj', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = ['m0']
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-disj', time: 3 })
            chatA.bookmarks.push('ra-disj')
            chatA.bookmarkNames = { m0: 'Keep', 'ra-disj': 'A-reply' }
            chatA.scriptstate = { base: 'ok', fromA: 2 }
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['M0', 'M1', 'R_B', 'R_A'])
            expect(reloaded.bookmarks).toEqual(['m0', 'm1', 'ra-disj'])
            expect(reloaded.bookmarkNames).toEqual({ m0: 'Keep', m1: 'B1', 'ra-disj': 'A-reply' })
            expect(reloaded.scriptstate).toEqual({ base: 'ok', fromB: 1, fromA: 2 })
        }

        // Finding 3A: Parked middle insertion X while pending save carries ID-less script append S and remote appended R -> [A, X, B, R, S].
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            h.stored = { ...h.stored, message: [...h.stored.message, { role: 'char', data: 'R-remote', chatId: 'r-3a', time: 3 }] }

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let retryParked!: () => void
            const waitParked = new Promise<void>((r) => { retryParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const realSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 3) {
                    retryParked()
                    await retryGate
                }
                return realSave(a, i, c, body, base)
            })

            chatA.message.push({ role: 'char', data: 'S-script' } as any)
            const savePromise = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await waitParked
            chatA.message.splice(1, 0, { role: 'user', data: 'X-mid' } as any)
            releaseRetry()
            await savePromise

            expect(chatA.message.map((m: any) => m.data)).toEqual(['A', 'X-mid', 'B', 'R-remote', 'S-script'])
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['A', 'X-mid', 'B', 'R-remote', 'S-script'])
        }

        // Finding 3B: Previously saved ID-less script message S + remote append R + parked insertion X before S -> no duplication, order [A, X, S, R].
        {
            const h = makeSharedHarness([msg(0, 'A')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            chatA.message.push({ role: 'char', data: 'S-script' } as any)
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            chatB.message.push({ role: 'char', data: 'R-remote', chatId: 'r-3b', time: 4 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let retryParked!: () => void
            const waitParked = new Promise<void>((r) => { retryParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const realSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 3) {
                    retryParked()
                    await retryGate
                }
                return realSave(a, i, c, body, base)
            })

            chatA.note = 'note-during-parked-insert'
            const retrySave = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await waitParked
            chatA.message.splice(1, 0, { role: 'user', data: 'X-mid' } as any)
            releaseRetry()
            await retrySave

            expect(chatA.message.map((m: any) => m.data)).toEqual(['A', 'X-mid', 'S-script', 'R-remote'])
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['A', 'X-mid', 'S-script', 'R-remote'])
        }

        // Finding 3C: Pre-existing un-ID'd script message S on server (saved before client ID normalization): B normalizes S + appends R; A inserts X before S during parked metadata retry -> [A, X, S, R], zero duplication.
        {
            const h = makeSharedHarness([msg(0, 'A'), { role: 'char', data: 'S-legacy-script' }])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const uuidSB = chatB.message[1].chatId
            chatB.message.push({ role: 'char', data: 'R-remote', chatId: 'r-3c', time: 5 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let retryParked!: () => void
            const waitParked = new Promise<void>((r) => { retryParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const realSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 3) {
                    retryParked()
                    await retryGate
                }
                return realSave(a, i, c, body, base)
            })

            chatA.note = 'note-3c'
            const retrySave = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await waitParked
            chatA.message.splice(1, 0, { role: 'user', data: 'X-mid' } as any)
            releaseRetry()
            await retrySave

            expect(chatA.message.map((m: any) => m.data)).toEqual(['A', 'X-mid', 'S-legacy-script', 'R-remote'])
            expect(chatA.message[2].chatId).toBe(uuidSB)
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['A', 'X-mid', 'S-legacy-script', 'R-remote'])
            expect(reloaded.message[2].chatId).toBe(uuidSB)
        }

        // Phase 18 Finding 1: Pre-save middle insertion X between A and B preserves B under delta retry GET -> [A, X, B, R].
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message.push({ role: 'char', data: 'R', chatId: 'rb-p18-1', time: 3 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.splice(1, 0, { role: 'user', data: 'X' } as any)
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['A', 'X', 'B', 'R'])
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['A', 'X', 'B', 'R'])
        }

        // Phase 18 Finding 2: Metadata-only first writer on already-normalized chat triggers 409 via metaFp on stale client append and preserves all metadata.
        {
            const h = makeSharedHarness([msg(0, 'M0')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.note = 'B-note'
            chatB.bookmarks = ['m0']
            chatB.bookmarkNames = { m0: 'B-fav' }
            chatB.hypaV3Data = { summaries: [{ text: 'B-sum', chatMemos: ['m0'], isImportant: false }] } as any
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p18-2', time: 2 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['M0', 'R_A'])
            expect(chatA.note).toBe('B-note')
            expect(chatA.bookmarks).toEqual(['m0'])
            expect(chatA.bookmarkNames).toEqual({ m0: 'B-fav' })
            expect((chatA.hypaV3Data as any).summaries[0]).toMatchObject({ text: 'B-sum', chatMemos: ['m0'] })

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['M0', 'R_A'])
            expect(reloaded.note).toBe('B-note')
            expect(reloaded.bookmarks).toEqual(['m0'])
            expect(reloaded.bookmarkNames).toEqual({ m0: 'B-fav' })
            expect((reloaded.hypaV3Data as any).summaries[0]).toMatchObject({ text: 'B-sum', chatMemos: ['m0'] })
        }

        // Phase 18 Finding 3: Pre-save insertion X before imported ID-less S preserves S and remaps only S -> [X, S, R] with distinct IDs.
        {
            const h = makeSharedHarness([{ role: 'char', data: 'S-import', time: 1 }])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const uuidSB = chatB.message[0].chatId

            chatB.message.push({ role: 'user', data: 'R', chatId: 'r-p18-3', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.splice(0, 0, { role: 'user', data: 'X' } as any)
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['X', 'S-import', 'R'])
            expect(chatA.message[1].chatId).toBe(uuidSB)
            expect(chatA.message[0].chatId).toBeTruthy()
            expect(chatA.message[0].chatId).not.toBe(uuidSB)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['X', 'S-import', 'R'])
            expect(reloaded.message[1].chatId).toBe(uuidSB)
            expect(reloaded.message[0].chatId).not.toBe(uuidSB)
        }

        // Phase 18 Finding 4A: Deterministic normalization IDs keep bookmark, name map and summary resolved even if B corrected the imported text and appended R_B.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M0-typo', time: 1 }], { deterministic: true })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const detId = chatA.message[0].chatId
            expect(detId).toBe(chatB.message[0].chatId)

            chatB.message[0].data = 'M0-corrected'
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-p18-4', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [detId]
            chatA.bookmarkNames = { [detId]: 'Fav' }
            chatA.hypaV3Data = { summaries: [{ text: 'Sum', chatMemos: [detId], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p18-4', time: 3 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['M0-corrected', 'R_B', 'R_A'])
            expect(reloaded.message[0].chatId).toBe(detId)
            expect(reloaded.bookmarks).toEqual([detId])
            expect(reloaded.bookmarkNames).toEqual({ [detId]: 'Fav' })
            expect((reloaded.hypaV3Data as any).summaries[0].chatMemos).toEqual([detId])
        }

        // Phase 18 Finding 4B: Under non-deterministic legacy/mixed IDs, correcting an unpersisted import fails closed before writing dangling references.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M0-typo', time: 1 }], { deterministic: false })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const uuidA = chatA.message[0].chatId
            expect(uuidA).not.toBe(chatB.message[0].chatId)

            chatB.message[0].data = 'M0-corrected'
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-p18-4b', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [uuidA]
            chatA.bookmarkNames = { [uuidA]: 'Dangling' }
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p18-4b', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            expect(h.stored.message.map((m: any) => m.data)).toEqual(['M0-corrected', 'R_B'])
            expect(h.stored.bookmarks).toBeUndefined()
        }

        // Phase 19 Finding 1: Unilateral script message reorder survives metadata-only writer and concurrent remote edit+append.
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.note = 'B-meta-only'
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message = [chatA.message[1], chatA.message[0]]
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['B', 'A'])
            expect(chatA.note).toBe('B-meta-only')
            const reloaded1 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded1.message.map((m: any) => m.data)).toEqual(['B', 'A'])
            expect(reloaded1.note).toBe('B-meta-only')

            // Follow-up: B also edits message A content and appends R while A flips back [A, B].
            const chatB2 = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            chatB2.note = 'B-meta-2'
            chatB2.message[1].data = 'A-edited'
            chatB2.message.push({ role: 'char', data: 'R', chatId: 'r-p19-1b', time: 4 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB2)

            chatA.message = [chatA.message[1], chatA.message[0]]
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            expect(chatA.message.map((m: any) => m.data)).toEqual(['A-edited', 'B', 'R'])
            expect(chatA.note).toBe('B-meta-2')
            const reloaded2 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded2.message.map((m: any) => m.data)).toEqual(['A-edited', 'B', 'R'])
            expect(reloaded2.note).toBe('B-meta-2')
        }

        // Phase 19 Finding 2: Deleting first of two identical ID-less imports never redirects references onto surviving second; bookmarking surviving second works.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M_dup', time: 1 }, { role: 'user', data: 'M_dup', time: 1 }], { deterministic: true })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const [id0, id1] = chatA.message.map((m: any) => m.chatId)
            expect(id0).not.toBe(id1)
            expect(chatB.message.map((m: any) => m.chatId)).toEqual([id0, id1])

            chatB.message.splice(0, 1)
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [id0]
            chatA.bookmarkNames = { [id0]: 'FirstDup' }
            chatA.hypaV3Data = { summaries: [{ text: 'FirstSum', chatMemos: [id0], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p19-2', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)

            const reloadedAfterReject = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloadedAfterReject.message.map((m: any) => m.chatId)).toEqual([id1])
            expect(reloadedAfterReject.bookmarks).toBeUndefined()
            expect(reloadedAfterReject.bookmarkNames).toBeUndefined()
            expect(reloadedAfterReject.hypaV3Data).toBeUndefined()

            // Positive control: referencing surviving id1 succeeds without redirecting deleted id0.
            chatA.bookmarks = [id1]
            chatA.bookmarkNames = { [id1]: 'SecondDup' }
            chatA.hypaV3Data = { summaries: [{ text: 'SecondSum', chatMemos: [id1], isImportant: false }] } as any
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloadedControl = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloadedControl.message.map((m: any) => m.chatId)).toEqual([id1, 'ra-p19-2'])
            expect(reloadedControl.bookmarks).toEqual([id1])
            expect(reloadedControl.bookmarkNames).toEqual({ [id1]: 'SecondDup' })
            expect((reloadedControl.hypaV3Data as any).summaries[0].chatMemos).toEqual([id1])
        }
        {
            // Also when older random-ID writer B deletes first of two identical imports, A's reference to deleted id0 fails closed.
            const h = makeSharedHarness([{ role: 'user', data: 'M_dup', time: 1 }, { role: 'user', data: 'M_dup', time: 1 }], { deterministic: false })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const id0 = chatA.message[0].chatId

            chatB.message.splice(0, 1)
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [id0]
            chatA.bookmarkNames = { [id0]: 'FirstDup' }
            chatA.hypaV3Data = { summaries: [{ text: 'FirstSum', chatMemos: [id0], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p19-2b', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            expect(h.stored.bookmarks).toBeUndefined()
        }

        // Phase 19 Finding 3: Dangling references added while retry POST is parked cannot bypass guard on follow-up save until repaired/removed.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M0-typo', time: 1 }], { deterministic: false })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const uuidA = chatA.message[0].chatId
            const uuidB = chatB.message[0].chatId
            expect(uuidA).not.toBe(uuidB)

            chatB.message[0].data = 'M0-corrected'
            chatB.message.push({ role: 'char', data: 'R_B', chatId: 'rb-p19-3', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let markParked!: () => void
            const retryParked = new Promise<void>((r) => { markParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const origSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 2) {
                    markParked()
                    await retryGate
                }
                return origSave(a, i, c, body, base)
            })

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p19-3', time: 3 })
            const pendingRetry = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await retryParked

            chatA.bookmarks = [uuidA]
            chatA.bookmarkNames = { [uuidA]: 'ParkedFav' }
            chatA.hypaV3Data = { summaries: [{ text: 'ParkedSum', chatMemos: [uuidA], isImportant: false }] } as any
            releaseRetry()
            await pendingRetry
            saveSpy.mockImplementation(origSave)

            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            const reloaded0 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded0.bookmarks).toBeUndefined()
            expect(reloaded0.bookmarkNames).toBeUndefined()
            expect(reloaded0.hypaV3Data).toBeUndefined()

            // Removing only bookmarks & bookmarkNames still rejects because chatMemos still references uuidA.
            chatA.bookmarks = []
            delete chatA.bookmarkNames
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)

            // Repairing chatMemos to surviving uuidB succeeds and persists cleanly.
            ;(chatA.hypaV3Data as any).summaries[0].chatMemos = [uuidB]
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded1 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded1.message.map((m: any) => m.data)).toEqual(['M0-corrected', 'R_B', 'R_A'])
            expect((reloaded1.hypaV3Data as any).summaries[0].chatMemos).toEqual([uuidB])
        }

        // Phase 19 Finding 5: Omitted folderId/modules vs explicit null triggers 409 via metaFp and preserves explicit null own keys.
        {
            const h = makeSharedHarness([msg(0, 'M0')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.folderId = null as any
            chatB.modules = null as any
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p19-5', time: 2 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(Object.prototype.hasOwnProperty.call(chatA, 'folderId')).toBe(true)
            expect(chatA.folderId).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(chatA, 'modules')).toBe(true)
            expect(chatA.modules).toBeNull()
            expect(chatA.message.map((m: any) => m.data)).toEqual(['M0', 'R_A'])

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['M0', 'R_A'])
            expect(Object.prototype.hasOwnProperty.call(reloaded, 'folderId')).toBe(true)
            expect(reloaded.folderId).toBeNull()
            expect(Object.prototype.hasOwnProperty.call(reloaded, 'modules')).toBe(true)
            expect(reloaded.modules).toBeNull()
        }

        // Phase 20 Finding 1 (P1): Deleting first of two identical imports and appending an identical copy with explicit ID (same length) still rejects references to deleted first.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'M_dup', time: 1 }, { role: 'user', data: 'M_dup', time: 1 }], { deterministic: false })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const id0 = chatA.message[0].chatId

            chatB.message.splice(0, 1)
            chatB.message.push({ role: 'user', data: 'M_dup', time: 1, chatId: 'explicit-dup-copy' } as any)
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [id0]
            chatA.bookmarkNames = { [id0]: 'DeletedFirst' }
            chatA.hypaV3Data = { summaries: [{ text: 'FirstSum', chatMemos: [id0], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p20-1', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message).toHaveLength(2)
            expect(reloaded.bookmarks).toBeUndefined()
            expect(reloaded.bookmarkNames).toBeUndefined()
            expect(reloaded.hypaV3Data).toBeUndefined()
        }

        // Phase 20 Finding 3 (P2): Pre-existing bookmark on deleted stable message A does not exempt newly added summary memo (or surviving bookmark) from unresolved check.
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            h.stored.bookmarks = ['m0']
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message.splice(0, 1)
            chatB.bookmarks = []
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p20-3', time: 3 })
            chatA.hypaV3Data = { summaries: [{ text: 'Sum', chatMemos: ['m0'], isImportant: false }] } as any
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['B'])
            expect(reloaded.bookmarks).toEqual([])
            expect(reloaded.hypaV3Data).toBeUndefined()
        }
        {
            // Also if a legacy/raw peer deleted m0 without clearing bookmarks and A appends R_A, surviving bookmark fails closed.
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            h.stored.bookmarks = ['m0']
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!

            h.stored = { ...h.stored, message: [h.stored.message[1]] }

            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p20-3b', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
        }

        // Phase 20 Finding 4 (P2): References added while first POST is parked after deleting a stable message reject on follow-up save until repaired.
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!

            let releaseFirst!: () => void
            const firstGate = new Promise<void>((r) => { releaseFirst = r })
            let markFirstParked!: () => void
            const firstParked = new Promise<void>((r) => { markFirstParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const origSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementationOnce(async (a: any, i: any, c: any, body: any, base: any) => {
                markFirstParked()
                await firstGate
                return origSave(a, i, c, body, base)
            })

            chatA.message.splice(0, 1)
            const firstSave = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await firstParked

            chatA.bookmarks = ['m0']
            chatA.bookmarkNames = { m0: 'ParkedFirstPost' }
            chatA.hypaV3Data = { summaries: [{ text: 'ParkedSum', chatMemos: ['m0'], isImportant: false }] } as any
            releaseFirst()
            await firstSave

            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            const reloaded0 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded0.message.map((m: any) => m.data)).toEqual(['B'])
            expect(reloaded0.bookmarks).toBeUndefined()
            expect(reloaded0.bookmarkNames).toBeUndefined()
            expect(reloaded0.hypaV3Data).toBeUndefined()

            // Repairing references to surviving m1 allows follow-up save to succeed.
            chatA.bookmarks = ['m1']
            chatA.bookmarkNames = { m1: 'ValidSecond' }
            ;(chatA.hypaV3Data as any).summaries[0].chatMemos = ['m1']
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded1 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded1.bookmarks).toEqual(['m1'])
            expect(reloaded1.bookmarkNames).toEqual({ m1: 'ValidSecond' })
            expect((reloaded1.hypaV3Data as any).summaries[0].chatMemos).toEqual(['m1'])
        }

        // Phase 20 Finding 5 (P2): Remote move of a locally deleted message does not mask unilateral reorder of surviving messages.
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B'), msg(2, 'C'), msg(3, 'D')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            // B moves M1 ('B') to index 0 -> [B, A, C, D].
            chatB.message = [chatB.message[1], chatB.message[0], chatB.message[2], chatB.message[3]]
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            // A deletes 'B' and swaps C & D -> [A, D, C].
            chatA.message = [chatA.message[0], chatA.message[3], chatA.message[2]]
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['A', 'D', 'C'])
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['A', 'D', 'C'])
        }
        {
            // Also if remote moved AND edited B while local deleted B and swapped C & D, keep [B-edited, A, D, C].
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B'), msg(2, 'C'), msg(3, 'D')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message[1].data = 'B-edited'
            chatB.message = [chatB.message[1], chatB.message[0], chatB.message[2], chatB.message[3]]
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message = [chatA.message[0], chatA.message[3], chatA.message[2]]
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['B-edited', 'A', 'D', 'C'])
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['B-edited', 'A', 'D', 'C'])
        }

        // Phase 21 Finding 1A (variant-deterministic-survivor-edited): B inserts copy Y with S's old text and corrects original X -> A's refs stay on X, never redirect to Y.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'S-old', time: 1 }], { deterministic: true })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const idX = chatA.message[0].chatId
            expect(chatB.message[0].chatId).toBe(idX)

            chatB.message[0].data = 'S-corrected'
            chatB.message.unshift({ role: 'user', data: 'S-old', time: 1, chatId: 'copy-y' } as any)
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [idX]
            chatA.bookmarkNames = { [idX]: 'KeepX' }
            chatA.hypaV3Data = { summaries: [{ text: 'SumX', chatMemos: [idX], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p21-1a', time: 3 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['copy-y', 'S-old'],
                [idX, 'S-corrected'],
                ['ra-p21-1a', 'R_A'],
            ])
            expect(chatA.bookmarks).toEqual([idX])
            expect(chatA.bookmarkNames).toEqual({ [idX]: 'KeepX' })
            expect((chatA.hypaV3Data as any).summaries[0].chatMemos).toEqual([idX])

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['copy-y', 'S-old'],
                [idX, 'S-corrected'],
                ['ra-p21-1a', 'R_A'],
            ])
            expect(reloaded.bookmarks).toEqual([idX])
            expect(reloaded.bookmarkNames).toEqual({ [idX]: 'KeepX' })
            expect((reloaded.hypaV3Data as any).summaries[0].chatMemos).toEqual([idX])
        }

        // Phase 21 Finding 1B (variant-duplicate-insert): Mixed-version peer B inserts identical copy Y before its random ID R1 -> A rejects instead of redirecting X onto Y.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'S-dup', time: 1 }], { deterministic: false })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const idX = chatA.message[0].chatId
            const idR1 = chatB.message[0].chatId
            expect(idX).not.toBe(idR1)

            chatB.message.unshift({ role: 'user', data: 'S-dup', time: 1, chatId: 'copy-y' } as any)
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [idX]
            chatA.bookmarkNames = { [idX]: 'RefX' }
            chatA.hypaV3Data = { summaries: [{ text: 'SumX', chatMemos: [idX], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p21-1b', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['copy-y', 'S-dup'],
                [idR1, 'S-dup'],
            ])
            expect(reloaded.bookmarks).toBeUndefined()
            expect(reloaded.bookmarkNames).toBeUndefined()
            expect(reloaded.hypaV3Data).toBeUndefined()
        }

        // Phase 21 Finding 2 (variant-conflicting-append-with-edit): Editing A does not bypass conflicting-ID append check against B's acknowledged reply r.
        {
            const h = makeSharedHarness([msg(0, 'A')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message.push({ role: 'char', data: 'remote', chatId: 'r-collide', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message[0].data = 'A-edited'
            chatA.message.push({ role: 'char', data: 'local', chatId: 'r-collide', time: 2 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/conflicting message ID/)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A'],
                ['r-collide', 'remote'],
            ])
        }
        {
            // Identical concurrent append with base edit AND simultaneous edit of shared base message continue to succeed.
            const h = makeSharedHarness([msg(0, 'A')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message[0].data = 'A-remote-edit'
            chatB.message.push({ role: 'char', data: 'same-append', chatId: 'r-same', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.message[0].data = 'A-local-edit'
            chatA.message.push({ role: 'char', data: 'same-append', chatId: 'r-same', time: 2 })
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A-local-edit'],
                ['r-same', 'same-append'],
            ])
        }

        // Phase 21 Finding 3 (variant-before-first): References to deleted A added before calling ordinary save reject before first POST until repaired.
        {
            const h = makeSharedHarness([msg(0, 'A'), msg(1, 'B')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const saveSpy = h.transport.saveChatContentDelta as any
            const callsBefore = saveSpy.mock.calls.length

            chatA.message.splice(0, 1)
            chatA.bookmarks = ['m0']
            chatA.bookmarkNames = { m0: 'PreFirst' }
            chatA.hypaV3Data = { summaries: [{ text: 'PreSum', chatMemos: ['m0'], isImportant: false }] } as any

            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)
            expect(saveSpy.mock.calls.length).toBe(callsBefore)

            const reloaded0 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded0.message.map((m: any) => m.data)).toEqual(['A', 'B'])
            expect(reloaded0.bookmarks).toBeUndefined()
            expect(reloaded0.bookmarkNames).toBeUndefined()
            expect(reloaded0.hypaV3Data).toBeUndefined()

            // Repairing all three references to surviving m1 succeeds on subsequent save.
            chatA.bookmarks = ['m1']
            chatA.bookmarkNames = { m1: 'ValidSecond' }
            ;(chatA.hypaV3Data as any).summaries[0].chatMemos = ['m1']
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            const reloaded1 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded1.message.map((m: any) => m.data)).toEqual(['B'])
            expect(reloaded1.bookmarks).toEqual(['m1'])
            expect(reloaded1.bookmarkNames).toEqual({ m1: 'ValidSecond' })
            expect((reloaded1.hypaV3Data as any).summaries[0].chatMemos).toEqual(['m1'])
        }

        // Phase 22 Finding 1A: Editing A and appending conflicting r("local") while retry response is parked preserves acknowledged r("remote") and rejects follow-up until repaired.
        {
            const h = makeSharedHarness([msg(0, 'A')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message.push({ role: 'char', data: 'remote', chatId: 'r-late', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let markParked!: () => void
            const retryParked = new Promise<void>((r) => { markParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const origSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 2) {
                    const out = await origSave(a, i, c, body, base)
                    markParked()
                    await retryGate
                    return out
                }
                return origSave(a, i, c, body, base)
            })

            chatA.note = 'note-retry'
            const pending = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await retryParked

            chatA.message[0].data = 'A-edited'
            chatA.message.push({ role: 'char', data: 'local', chatId: 'r-late', time: 2 })
            releaseRetry()
            await pending
            saveSpy.mockImplementation(origSave)

            // Immediately after first save, server retains B's reply while liveChat preserves both remote and conflicting local.
            const midReload = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(midReload.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A'],
                ['r-late', 'remote'],
            ])
            expect(chatA.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A-edited'],
                ['r-late', 'remote'],
                ['r-late', 'local'],
            ])

            const callsBeforeReject = saveSpy.mock.calls.length
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/conflicting message ID/)
            expect(saveSpy.mock.calls.length).toBe(callsBeforeReject)

            // Repairing local copy's ID lets follow-up save succeed cleanly while retaining B's acknowledged reply.
            chatA.message[2].chatId = 'r-late-fixed'
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const finalReload = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(finalReload.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A-edited'],
                ['r-late', 'remote'],
                ['r-late-fixed', 'local'],
            ])
        }

        // Phase 22 Finding 1B: Prefix-intact late append during parked retry deduplicates identical addition and blocks conflicting addition until repaired.
        {
            const h = makeSharedHarness([msg(0, 'A')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message.push({ role: 'char', data: 'remote', chatId: 'r-prefix', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let markParked!: () => void
            const retryParked = new Promise<void>((r) => { markParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const origSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 2) {
                    const out = await origSave(a, i, c, body, base)
                    markParked()
                    await retryGate
                    return out
                }
                return origSave(a, i, c, body, base)
            })

            chatA.note = 'note-prefix-conflict'
            const pending = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await retryParked
            chatA.message.push({ role: 'char', data: 'local', chatId: 'r-prefix', time: 2 })
            releaseRetry()
            await pending
            saveSpy.mockImplementation(origSave)

            expect(chatA.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A'],
                ['r-prefix', 'remote'],
                ['r-prefix', 'local'],
            ])
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/conflicting message ID/)
            chatA.message.splice(2, 1)
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded0 = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded0.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A'],
                ['r-prefix', 'remote'],
            ])
        }
        {
            // Identical trailing late addition on prefix-intact path deduplicates to a single message.
            const h = makeSharedHarness([msg(0, 'A')])
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!

            chatB.message.push({ role: 'char', data: 'remote', chatId: 'r-dedup', time: 2 })
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            let releaseRetry!: () => void
            const retryGate = new Promise<void>((r) => { releaseRetry = r })
            let markParked!: () => void
            const retryParked = new Promise<void>((r) => { markParked = r })
            const saveSpy = h.transport.saveChatContentDelta as any
            const origSave = saveSpy.getMockImplementation()
            saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
                if (base && base.totalCount === 2) {
                    const out = await origSave(a, i, c, body, base)
                    markParked()
                    await retryGate
                    return out
                }
                return origSave(a, i, c, body, base)
            })

            chatA.note = 'note-dedup'
            const pending = syncA.saveChat('char', 0, 'shared-chat', chatA)
            await retryParked
            chatA.message.push({ role: 'char', data: 'remote', chatId: 'r-dedup', time: 2 })
            releaseRetry()
            await pending
            saveSpy.mockImplementation(origSave)

            expect(chatA.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A'],
                ['r-dedup', 'remote'],
            ])
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['m0', 'A'],
                ['r-dedup', 'remote'],
            ])
        }

        // Phase 22 Finding 2: Mixed-version peer correcting R1 and inserting copy Y with S's old text cannot redirect A's references to Y.
        {
            const h = makeSharedHarness([{ role: 'user', data: 'S-old', time: 1 }], { deterministic: false })
            const syncA = createChatDeltaSync(h.transport, memoryCopies())
            const syncB = createChatDeltaSync(h.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'shared-chat'))!
            const idX = chatA.message[0].chatId
            const idR1 = chatB.message[0].chatId
            expect(idX).not.toBe(idR1)

            chatB.message[0].data = 'S-corrected'
            chatB.message.unshift({ role: 'user', data: 'S-old', time: 1, chatId: 'copy-y' } as any)
            await syncB.saveChat('char', 0, 'shared-chat', chatB)

            chatA.bookmarks = [idX]
            chatA.bookmarkNames = { [idX]: 'KeepX' }
            chatA.hypaV3Data = { summaries: [{ text: 'SumX', chatMemos: [idX], isImportant: false }] } as any
            chatA.message.push({ role: 'user', data: 'R_A', chatId: 'ra-p22-2', time: 3 })
            await expect(syncA.saveChat('char', 0, 'shared-chat', chatA)).rejects.toThrow(/unresolved reference/)

            const reloaded = (await createChatDeltaSync(h.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => [m.chatId, m.data])).toEqual([
                ['copy-y', 'S-old'],
                [idR1, 'S-corrected'],
            ])
            expect(reloaded.bookmarks).toBeUndefined()
            expect(reloaded.bookmarkNames).toBeUndefined()
            expect(reloaded.hypaV3Data).toBeUndefined()
        }
    })

    test('delta GET and retry GET detect generated suffix ID collision against verified prefix and fall back to full GET (#phase19)', async () => {
        const suffixRaw = { role: 'user', data: 'tail-no-id', time: 999 }
        const collidingId = deterministicLegacyMessageId('shared-chat', 60, suffixRaw, new Set())
        const makePrefix60 = () => [
            { ...msg(0, 'M0'), chatId: collidingId },
            ...Array.from({ length: 59 }, (_, i) => msg(i + 1)),
        ]
        const makeNormalizingTransport = (initialMessages: any[]) => {
            let stored: any = {
                id: 'shared-chat',
                name: 'Chat',
                note: '',
                localLore: [],
                fmIndex: -1,
                message: structuredClone(initialMessages),
            }
            const normalizeWithOffset = (c: any, indexOffset = 0) => {
                const used = new Set<string>()
                for (const m of (c.message ?? [])) {
                    if (m && typeof m.chatId === 'string' && m.chatId) used.add(m.chatId)
                }
                const cid = typeof c.id === 'string' ? c.id : ''
                return {
                    ...c,
                    message: (c.message ?? []).map((m: any, i: number) => ({
                        ...m,
                        chatId: m?.chatId || deterministicLegacyMessageId(cid, indexOffset + i, m, used),
                    })),
                }
            }
            const transport: ChatDeltaTransport = {
                fetchChatContentDelta: vi.fn(async (_a, _i, _c, base) => {
                    const rawMessageFingerprints = messageFingerprints(stored.message)
                    const rawMetaFp = chatMetadataFingerprint(stored)
                    const serverVersion = {
                        count: rawMessageFingerprints.length,
                        fp: prefixFingerprint(rawMessageFingerprints, rawMessageFingerprints.length),
                        metaFp: rawMetaFp,
                    }
                    if (base && prefixFingerprint(rawMessageFingerprints.slice(0, base.count), base.count) === base.fp) {
                        return {
                            chat: normalizeWithOffset({ ...stored, message: stored.message.slice(base.count) }, base.count),
                            deltaBase: base.count,
                            rawMessageFingerprints: rawMessageFingerprints.slice(base.count),
                            rawMetaFp,
                            serverVersion,
                        }
                    }
                    return {
                        chat: normalizeWithOffset(stored, 0),
                        deltaBase: null,
                        rawMessageFingerprints,
                        rawMetaFp,
                        serverVersion,
                    }
                }),
                saveChatContentDelta: vi.fn(async (_a, _i, _c, chat, base) => {
                    const body = structuredClone(chat)
                    const srvFps = messageFingerprints(stored.message)
                    if (base) {
                        if (
                            base.count > stored.message.length
                            || prefixFingerprint(srvFps.slice(0, base.count), base.count) !== base.fp
                            || base.totalCount !== stored.message.length
                            || prefixFingerprint(srvFps, base.totalCount) !== base.totalFp
                            || (base.metaFp !== undefined && chatMetadataFingerprint(stored) !== base.metaFp)
                        ) {
                            return 'base-mismatch' as const
                        }
                        body.message = stored.message.slice(0, base.count).concat(body.message)
                    }
                    stored = body
                    return 'ok' as const
                }),
            }
            return { get stored() { return stored }, set stored(v) { stored = v }, transport }
        }

        // Control full GET produces 61 distinct IDs with salted suffix at index 60.
        const controlSrv = makeNormalizingTransport([...makePrefix60(), structuredClone(suffixRaw)])
        const controlChat = (await createChatDeltaSync(controlSrv.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
        const controlIds = controlChat.message.map((m: any) => m.chatId)
        expect(controlIds).toHaveLength(61)
        expect(new Set(controlIds).size).toBe(61)
        expect(controlIds[60]).not.toBe(collidingId)

        // 4A: Initial cached delta GET falls back to full GET on collision and matches control.
        {
            const srv = makeNormalizingTransport([...makePrefix60(), structuredClone(suffixRaw)])
            const copies = memoryCopies()
            await copies.put('char|shared-chat', {
                id: 'shared-chat',
                name: 'Chat',
                note: '',
                localLore: [],
                fmIndex: -1,
                message: makePrefix60(),
            } as any)
            const sync = createChatDeltaSync(srv.transport, copies)
            const chat = (await sync.fetchChat('char', 0, 'shared-chat'))!
            expect((srv.transport.fetchChatContentDelta as any).mock.calls.map((c: any) => c[3]?.count ?? null)).toEqual([60, null])
            expect(chat.message.map((m: any) => m.chatId)).toEqual(controlIds)

            chat.note = 'cached-collision-note'
            await sync.saveChat('char', 0, 'shared-chat', chat)
            const reloaded = (await createChatDeltaSync(srv.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.chatId)).toEqual(controlIds)
            expect(reloaded.note).toBe('cached-collision-note')
        }

        // 4B: Retry delta GET falls back to full GET on collision and persists 61 distinct IDs.
        {
            const srv = makeNormalizingTransport(makePrefix60())
            const sync = createChatDeltaSync(srv.transport, memoryCopies())
            const chat = (await sync.fetchChat('char', 0, 'shared-chat'))!
            srv.stored = { ...srv.stored, message: [...srv.stored.message, structuredClone(suffixRaw)] }

            chat.note = 'retry-collision-note'
            await sync.saveChat('char', 0, 'shared-chat', chat)
            expect(chat.message.map((m: any) => m.chatId)).toEqual(controlIds)
            const reloaded = (await createChatDeltaSync(srv.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.chatId)).toEqual(controlIds)
            expect(reloaded.note).toBe('retry-collision-note')
        }

        // Phase 20 Finding 2 (P1): Prefix generated ID X collides with concurrent suffix explicitly carrying X -> retry forces full GET and saves 2 distinct IDs.
        {
            const rawPrefix = { role: 'user', data: 'prefix-no-id', time: 10 }
            const prefixGeneratedId = deterministicLegacyMessageId('shared-chat', 0, rawPrefix, new Set())
            const suffixExplicit = { role: 'char', data: 'suffix-with-X', chatId: prefixGeneratedId, time: 20 }
            const srv = makeNormalizingTransport([structuredClone(rawPrefix)])
            const syncA = createChatDeltaSync(srv.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!
            expect(chatA.message[0].chatId).toBe(prefixGeneratedId)

            // Concurrent writer keeps raw prefix without chatId and appends suffix explicitly carrying X.
            srv.stored = { ...srv.stored, message: [...srv.stored.message, structuredClone(suffixExplicit)] }

            chatA.note = 'note-save-no-dup-id'
            await syncA.saveChat('char', 0, 'shared-chat', chatA)
            const idsLive = chatA.message.map((m: any) => m.chatId)
            expect(idsLive).toHaveLength(2)
            expect(new Set(idsLive).size).toBe(2)
            expect(idsLive[1]).toBe(prefixGeneratedId)
            expect(idsLive[0]).not.toBe(prefixGeneratedId)

            const reloaded = (await createChatDeltaSync(srv.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.note).toBe('note-save-no-dup-id')
            expect(reloaded.message.map((m: any) => m.chatId)).toEqual(idsLive)
        }
        {
            // When A also referenced/edited the raw prefix under X, full reread remaps A's reference & edit onto the newly salted prefix ID while preserving X on suffix.
            const rawPrefix = { role: 'user', data: 'prefix-no-id', time: 10 }
            const prefixGeneratedId = deterministicLegacyMessageId('shared-chat', 0, rawPrefix, new Set())
            const suffixExplicit = { role: 'char', data: 'suffix-with-X', chatId: prefixGeneratedId, time: 20 }
            const srv = makeNormalizingTransport([structuredClone(rawPrefix)])
            const syncA = createChatDeltaSync(srv.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'shared-chat'))!

            srv.stored = { ...srv.stored, message: [...srv.stored.message, structuredClone(suffixExplicit)] }

            chatA.message[0].data = 'prefix-edited-by-A'
            chatA.bookmarks = [prefixGeneratedId]
            chatA.note = 'edit-plus-bookmark'
            await syncA.saveChat('char', 0, 'shared-chat', chatA)

            expect(chatA.message.map((m: any) => m.data)).toEqual(['prefix-edited-by-A', 'suffix-with-X'])
            expect(new Set(chatA.message.map((m: any) => m.chatId)).size).toBe(2)
            expect(chatA.message[1].chatId).toBe(prefixGeneratedId)
            expect(chatA.bookmarks).toEqual([chatA.message[0].chatId])

            const reloaded = (await createChatDeltaSync(srv.transport, memoryCopies()).fetchChat('char', 0, 'shared-chat'))!
            expect(reloaded.message.map((m: any) => m.data)).toEqual(['prefix-edited-by-A', 'suffix-with-X'])
            expect(reloaded.message.map((m: any) => m.chatId)).toEqual(chatA.message.map((m: any) => m.chatId))
            expect(reloaded.bookmarks).toEqual([reloaded.message[0].chatId])
        }
    })

    test('512-message conflict retry avoids O(N^2) prefix rehashing for both stable IDs and divergent imports (#phase22)', async () => {
        const pad = 'x'.repeat(480)
        // 3A: 512 stable-ID messages under note + append conflict.
        {
            const initial = Array.from({ length: 512 }, (_, i) => ({
                role: i % 2 === 0 ? 'user' : 'char',
                data: `msg-${i}-${pad}`,
                chatId: `stable-${i}`,
                time: i + 1,
            }))
            const server = fakeServer(chatOf(0, { message: initial }))
            const syncA = createChatDeltaSync(server.transport, memoryCopies())
            const syncB = createChatDeltaSync(server.transport, memoryCopies())
            const chatA = (await syncA.fetchChat('char', 0, 'chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'chat'))!

            chatB.note = 'remote-note-512'
            await syncB.saveChat('char', 0, 'chat', chatB)

            chatA.message.push({ role: 'user', data: `append-${pad}`, chatId: 'stable-512', time: 513 })
            const t0 = performance.now()
            await syncA.saveChat('char', 0, 'chat', chatA)
            const elapsedMs = performance.now() - t0
            expect(elapsedMs).toBeLessThan(1500)
            expect(server.stored.note).toBe('remote-note-512')
            expect(server.stored.message).toHaveLength(513)
        }
        // 3B: 512 ID-less messages normalized with divergent random IDs on retry also scale linearly.
        {
            let seqA = 0
            let seqB = 0
            const rawMsgs = Array.from({ length: 512 }, (_, i) => ({
                role: i % 2 === 0 ? 'user' : 'char',
                data: `legacy-${i}-${pad}`,
                time: i + 1,
            }))
            const server = fakeServer(chatOf(0, { message: rawMsgs }))
            const realFetch = server.transport.fetchChatContentDelta
            const makeMixedSync = (prefixTag: 'a' | 'b') => createChatDeltaSync({
                saveChatContentDelta: server.transport.saveChatContentDelta,
                fetchChatContentDelta: async (a, idx, cid, base) => {
                    const res = await realFetch(a, idx, cid, base)
                    if (!res) return null
                    return {
                        ...res,
                        chat: {
                            ...res.chat,
                            message: res.chat.message.map((m: any) => ({
                                ...m,
                                chatId: m.chatId || `${prefixTag}-gen-${prefixTag === 'a' ? ++seqA : ++seqB}`,
                            })),
                        },
                    }
                },
            }, memoryCopies())

            const syncA = makeMixedSync('a')
            const syncB = makeMixedSync('b')
            const chatA = (await syncA.fetchChat('char', 0, 'chat'))!
            const chatB = (await syncB.fetchChat('char', 0, 'chat'))!
            chatB.note = 'b-note'
            await syncB.saveChat('char', 0, 'chat', chatB)

            chatA.message.push({ role: 'user', data: `append-${pad}`, chatId: 'append-mixed-512', time: 513 })
            const t0 = performance.now()
            await syncA.saveChat('char', 0, 'chat', chatA)
            const elapsedMs = performance.now() - t0
            expect(elapsedMs).toBeLessThan(2000)
            expect(server.stored.note).toBe('b-note')
            expect(server.stored.message).toHaveLength(513)
        }
    })

    test('failed reconciliation GET rejects instead of issuing an unconditioned POST (#phase13)', async () => {
        const { server, sync, chat } = await opened(5)
        server.stored = { ...server.stored, message: [...server.stored.message, msg(5, 'remote-keep')] }
        const fetchMock = server.transport.fetchChatContentDelta as any
        fetchMock.mockRejectedValueOnce(new Error('network'))

        chat.note = 'should-not-clobber'
        await expect(sync.saveChat('char', 0, 'chat', chat)).rejects.toThrow('network')
        expect(server.stored.message.map((m: any) => m.data)).toContain('remote-keep')
        expect(server.stored.note).toBe('')
        const saveCalls = (server.transport.saveChatContentDelta as any).mock.calls
        expect(saveCalls.every((call: any) => call[4] !== null)).toBe(true)
    })

    test('second remote append between reconciliation GET and merged POST triggers CAS re-read (#phase13)', async () => {
        const { server, sync, chat } = await opened(5)
        server.stored = { ...server.stored, message: [...server.stored.message, msg(5, 'r1')] }
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        let injectedSecond = false
        save.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
            if (!injectedSecond && base && base.totalCount === 6) {
                injectedSecond = true
                server.stored = { ...server.stored, message: [...server.stored.message, msg(6, 'r2')] }
            }
            return real(a, i, c, body, base)
        })

        chat.note = 'cas-note'
        await sync.saveChat('char', 0, 'chat', chat)
        expect(server.stored.note).toBe('cas-note')
        expect(server.stored.message.map((m: any) => m.data)).toEqual([
            'message 0', 'message 1', 'message 2', 'message 3', 'message 4', 'r1', 'r2',
        ])
        expect(chat.message).toHaveLength(7)
    })

    test('empty-base (0) saves remain version-conditioned against concurrent writes (#phase13)', async () => {
        const server = fakeServer(chatOf(0))
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = (await sync.fetchChat('char', 0, 'chat'))!
        server.stored = { ...server.stored, message: [msg(0, 'other-tab')] }

        chat.note = 'empty-base-note'
        await sync.saveChat('char', 0, 'chat', chat)
        const saveCalls = (server.transport.saveChatContentDelta as any).mock.calls
        expect(saveCalls[0][4]).toMatchObject({ count: 0, totalCount: 0 })
        expect(server.stored.message.map((m: any) => m.data)).toEqual(['other-tab'])
        expect(chat.message.map((m: any) => m.data)).toEqual(['other-tab'])
        expect(server.stored.note).toBe('empty-base-note')
    })

    test('mid-upload mutation of live chat does not contaminate returned persisted digest (#phase13)', async () => {
        const { server, sync, chat } = await opened(5)
        const { computeClientChatBodyDigest } = await import('./chatBodyDigest')
        const beforeDigest = computeClientChatBodyDigest(chat)

        let parkUpload!: () => void
        const uploadParked = new Promise<void>((r) => { parkUpload = r })
        let releaseUpload!: () => void
        const uploadGate = new Promise<void>((r) => { releaseUpload = r })
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        save.mockImplementationOnce(async (a: any, i: any, c: any, body: any, base: any) => {
            const res = await real(a, i, c, body, base)
            parkUpload()
            await uploadGate
            return res
        })

        chat.note = 'in-flight'
        const expectedDigest = computeClientChatBodyDigest(chat)
        const pending = sync.saveChat('char', 0, 'chat', chat)
        await uploadParked
        chat.message.push(msg(5, 'mid-upload-edit'))
        releaseUpload()

        const result = await pending
        expect(result.chat.message).toHaveLength(5)
        expect(result.digest).toBe(expectedDigest)
        expect(result.digest).not.toBe(beforeDigest)
        expect(result.digest).not.toBe(computeClientChatBodyDigest(chat))
    })

    test('clearing the chat saves versioned when server prefix was known', async () => {
        const { server, sync, chat } = await opened()
        chat.message = []
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSave(server)[4]).toMatchObject({ count: 0, totalCount: 60 })
        expect(server.stored.message).toEqual([])
    })
})


describe('chat delta sync — conditional background writes', () => {
    test('resumes reconciliation after an editor closes following a committed write without a cached base', async () => {
        const server = fakeServer(chatOf(2))
        const live = structuredClone(server.stored)
        const delta = createChatDeltaSync(server.transport, memoryCopies())
        const save = vi.mocked(server.transport.saveChatContentDelta)
        const write = save.getMockImplementation()!
        let editorOpen = false
        save.mockImplementationOnce(async (...args) => {
            const status = await write(...args)
            editorOpen = true
            return status
        })
        const reconcile = () => delta.updateChatFromServer('uncached-editor', 0, 'chat', live, remote => {
            if (remote.unclaimedRecoveredJobIds?.includes('job')) return false
            remote.message[1].data = 'Recovered'
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => !editorOpen)

        expect(await reconcile()).toBeNull()
        expect(live.message[1].data).toBe('message 1')
        expect(server.stored.message[1].data).toBe('Recovered')
        editorOpen = false
        expect((await reconcile())?.chat.unclaimedRecoveredJobIds).toEqual(['job'])
        expect(live.message[1].data).toBe('Recovered')
        expect(save).toHaveBeenCalledTimes(1)
    })

    test('re-evaluates a stale recovery against the edited message after a version conflict', async () => {
        const server = fakeServer(chatOf(2))
        const live = structuredClone(server.stored)
        const delta = createChatDeltaSync(server.transport, memoryCopies())
        const save = server.transport.saveChatContentDelta
        const writes: Parameters<ChatDeltaTransport['saveChatContentDelta']>[4][] = []
        server.transport.saveChatContentDelta = async (...args) => {
            writes.push(args[4])
            if (writes.length === 1) {
                expect(live.message[1].data).toBe('message 1')
                server.stored.message[1].data = 'User edit'
            }
            return save(...args)
        }

        const saved = await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            if (remote.message[1].data === 'message 1') remote.message[1].data = 'Journal reply'
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => true)

        expect(writes).toHaveLength(2)
        expect(writes.every(base => base?.totalCount === 2 && base.totalFp && base.metaFp)).toBe(true)
        expect(server.stored.message[1].data).toBe('User edit')
        expect(live.message[1].data).toBe('User edit')
        expect(saved?.chat.unclaimedRecoveredJobIds).toEqual(['job'])
    })

    test.each(['tail', 'prefix'])('reads only the verified suffix unless a concurrent edit changed the %s', async edit => {
        const messageCount = CACHE_MIN_MESSAGES + 2
        const editedIndex = edit === 'tail' ? messageCount - 1 : 0
        const server = fakeServer(chatOf(messageCount))
        const live = structuredClone(server.stored)
        const delta = createChatDeltaSync(server.transport, memoryCopies())
        await delta.saveChat('c', 0, 'chat', live)
        const fetch = server.transport.fetchChatContentDelta
        const save = server.transport.saveChatContentDelta
        const lengths: number[] = []
        server.transport.fetchChatContentDelta = async (...args) => {
            const read = await fetch(...args)
            lengths.push(read?.chat.message.length)
            return read
        }
        vi.mocked(save).mockImplementationOnce(async (...args) => {
            server.stored.message[editedIndex].data = 'Concurrent edit'
            return (vi.mocked(save).getMockImplementation() as ChatDeltaTransport['saveChatContentDelta'])(...args)
        })

        const saved = await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            if (remote.message[editedIndex].data !== 'Concurrent edit') remote.message[editedIndex].data = 'Recovered'
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => true)
        await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            delete remote.unclaimedRecoveredJobIds
            return true
        }, () => true, saved?.chat)

        expect(lengths).toEqual([1, edit === 'tail' ? 1 : messageCount, 1])
        expect(live.message[editedIndex].data).toBe('Concurrent edit')
        expect(server.stored.message[editedIndex].data).toBe('Concurrent edit')
        expect(server.stored).not.toHaveProperty('unclaimedRecoveredJobIds')
    })

    test('a normalized suffix colliding with a verified prefix is reread in full', async () => {
        const messageCount = CACHE_MIN_MESSAGES + 2
        const server = fakeServer(chatOf(messageCount))
        const live = structuredClone(server.stored)
        const delta = createChatDeltaSync(server.transport, memoryCopies())
        await delta.saveChat('c', 0, 'chat', live)
        const fetch = vi.mocked(server.transport.fetchChatContentDelta)
        const realRead = fetch.getMockImplementation()!
        fetch.mockImplementationOnce(async (...args) => {
            const read = (await realRead(...args))!
            expect(read.deltaBase).toBe(messageCount - 1)
            const rawMessageFingerprints = messageFingerprints(read.chat.message)
            read.chat.message[0].chatId = live.message[0].chatId
            return { ...read, rawMessageFingerprints }
        })

        await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => true)

        expect(fetch.mock.calls.map(call => call[3]?.count ?? null)).toEqual([messageCount - 1, null])
        expect(live.message).toEqual(chatOf(messageCount).message)
    })

    test('a receipt can be cleaned up while live status and stub metadata differ from the stored chat', async () => {
        const server = fakeServer(chatOf(2, { isStreaming: true }))
        const live = chatOf(2, { name: 'Local title', isStreaming: false })
        const delta = createChatDeltaSync(server.transport, memoryCopies())

        await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => true)
        await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            delete remote.unclaimedRecoveredJobIds
            return true
        }, () => true)

        expect(server.transport.saveChatContentDelta).toHaveBeenCalledTimes(2)
        expect(server.stored.name).toBe('Chat')
        expect(server.stored).not.toHaveProperty('isStreaming')
        expect(live.name).toBe('Local title')
        expect(live.isStreaming).toBe(false)
        expect(live).not.toHaveProperty('unclaimedRecoveredJobIds')
    })

    test('cleans a receipt without losing local edits made after the recovery save', async () => {
        const server = fakeServer(chatOf(2))
        const live = structuredClone(server.stored)
        const delta = createChatDeltaSync(server.transport, memoryCopies())
        const saved = await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => true)

        live.message[1].data = 'Unsaved edit'
        await delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            delete remote.unclaimedRecoveredJobIds
            return true
        }, () => true, saved?.chat)

        expect(server.transport.saveChatContentDelta).toHaveBeenCalledTimes(2)
        expect(server.stored.message[1].data).toBe('message 1')
        expect(live.message[1].data).toBe('Unsaved edit')
        expect(live).not.toHaveProperty('unclaimedRecoveredJobIds')
    })

    test('a refused conditional write leaves the live reply and its receipt untouched', async () => {
        const server = fakeServer(chatOf(2))
        const live = structuredClone(server.stored)
        const delta = createChatDeltaSync(server.transport, memoryCopies())
        vi.mocked(server.transport.saveChatContentDelta).mockRejectedValueOnce(new Error('Locked'))

        await expect(delta.updateChatFromServer('c', 0, 'chat', live, remote => {
            remote.message[1].data = 'Journal reply'
            remote.unclaimedRecoveredJobIds = ['job']
            return true
        }, () => true)).rejects.toThrow('Locked')

        expect(live).toEqual(chatOf(2))
        expect(server.stored).toEqual(live)
    })
})

describe('chat delta sync — a save whose answer was lost (#114)', () => {
    test('the retry after an applied save keeps each message once', async () => {
        const server = fakeServer(chatOf(50))
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        await sync.fetchChat('char', 0, 'chat')
        const save = server.transport.saveChatContentDelta as ReturnType<typeof vi.fn>
        const apply = save.getMockImplementation()! as ChatDeltaTransport['saveChatContentDelta']
        // The server applies the save, then the answer never arrives.
        save.mockImplementationOnce(async (...args: Parameters<ChatDeltaTransport['saveChatContentDelta']>) => {
            await apply(...args)
            throw new DOMException('No response', 'TimeoutError')
        })

        const once = { ...server.stored, message: [...server.stored.message, msg(50)] }
        await expect(sync.saveChat('char', 0, 'chat', once)).rejects.toThrow('No response')
        expect(server.stored.message).toHaveLength(51)

        const twice = { ...once, message: [...once.message, msg(51)] }
        await sync.saveChat('char', 0, 'chat', twice)
        expect(server.stored).toEqual(twice)
        expect(server.stored.message.map((m: any) => m.chatId)).toEqual(Array.from({ length: 52 }, (_, i) => `m${i}`))
    })
})

describe('chat delta sync — save ordering', () => {
    // A slow earlier save (a plugin writing an unopened chat) must not land
    // after a newer one (the autosave after the user opened and edited it).
    test('saves of the same chat reach the server in call order', async () => {
        const server = fakeServer(chatOf(3))
        const order: string[] = []
        let releaseFirst!: () => void
        const firstGate = new Promise<void>((r) => { releaseFirst = r })
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        save.mockImplementation(async (a: any, i: any, c: any, chat: any, base: any) => {
            if (chat.note === 'older') await firstGate
            const out = await real(a, i, c, chat, base)
            order.push(chat.note)
            return out
        })
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const older = sync.saveChat('char', 0, 'chat', chatOf(3, { note: 'older' }))
        const newer = sync.saveChat('char', 0, 'chat', chatOf(4, { note: 'newer' }))
        await settle()
        expect(save).toHaveBeenCalledTimes(1)
        releaseFirst()
        await Promise.all([older, newer])
        expect(order).toEqual(['older', 'newer'])
        expect(server.stored.note).toBe('newer')
        expect(server.stored.message).toHaveLength(4)
    })

    test('a failed save does not block the next one, and other chats are not queued behind it', async () => {
        const server = fakeServer(chatOf(3))
        const save = server.transport.saveChatContentDelta as any
        const real = save.getMockImplementation()
        save.mockImplementationOnce(async () => { throw new Error('network') })
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const failed = sync.saveChat('char', 0, 'chat', chatOf(3, { note: 'failed' }))
        const next = sync.saveChat('char', 0, 'chat', chatOf(3, { note: 'next' }))
        await expect(failed).rejects.toThrow('network')
        await next
        expect(server.stored.note).toBe('next')

        let release!: () => void
        const gate = new Promise<void>((r) => { release = r })
        save.mockImplementation(async (a: any, i: any, c: any, chat: any, base: any) => {
            if (c === 'slow') await gate
            return real(a, i, c, chat, base)
        })
        const slow = sync.saveChat('char', 0, 'slow', chatOf(1))
        await sync.saveChat('char', 0, 'chat', chatOf(3, { note: 'unblocked' }))
        expect(server.stored.note).toBe('unblocked')
        release()
        await slow
    })
})

describe('chat delta sync — CoW structural sharing, guardrails & LRU (W3 2B/2C + W5)', () => {
    test('detects every in-place mutation on a 500-message chat without stale identity caching', async () => {
        const baseChat = chatOf(500)
        baseChat.message[123] = {
            ...baseChat.message[123],
            saying: 'charA',
            time: 1000,
            generationInfo: {
                model: 'gpt-4',
                stageTiming: { stage1: 10, stage2: 20, stage3: 30 },
            },
        }
        const server = fakeServer(baseChat)
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = structuredClone((await sync.fetchChat('char', 0, 'chat'))!)
        const lastSaveCall = () => (server.transport.saveChatContentDelta as any).mock.calls.at(-1)

        // 1) Mutate msg.data in place
        chat.message[250].data = 'mutated-data'
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSaveCall()[4].count).toBe(250)
        expect(server.stored.message[250].data).toBe('mutated-data')

        // 2) Mutate msg.saying in place
        chat.message[123].saying = 'charB'
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSaveCall()[4].count).toBe(123)
        expect(server.stored.message[123].saying).toBe('charB')

        // 3) Mutate msg.time in place
        chat.message[123].time = 2000
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSaveCall()[4].count).toBe(123)
        expect(server.stored.message[123].time).toBe(2000)

        // 4) Mutate msg.chatId in place
        chat.message[300].chatId = 'm300-renamed'
        await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSaveCall()[4].count).toBe(300)
        expect(server.stored.message[300].chatId).toBe('m300-renamed')

        // 5) Mutate deeply nested msg.generationInfo.stageTiming.stage3 in place
        chat.message[123].generationInfo.stageTiming.stage3 = 999
        const res = await sync.saveChat('char', 0, 'chat', chat)
        expect(lastSaveCall()[4].count).toBe(123)
        expect(server.stored.message[123].generationInfo.stageTiming.stage3).toBe(999)
        expect(res.digest).toBe(computeClientChatBodyDigest(chat))
    })

    test('appending 1 message to a 2,000-message chat hashes only 1 message via CoW reuse', async () => {
        const server = fakeServer(chatOf(2000))
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = structuredClone((await sync.fetchChat('char', 0, 'chat'))!)

        const fpSpy = vi.spyOn(chatFingerprint, 'messageFingerprint')
        try {
            chat.message.push(msg(2000, 'brand-new-tail'))
            const res = await sync.saveChat('char', 0, 'chat', chat, { skipResultChat: true })
            expect(fpSpy).toHaveBeenCalledTimes(1)
            expect(res.skipped).toBeUndefined()
            const [, , , body, base] = (server.transport.saveChatContentDelta as any).mock.calls.at(-1)
            expect(base.count).toBe(2000)
            expect(body.message).toHaveLength(1)
            expect(server.stored.message).toHaveLength(2001)

            // Unchanged save with matching skipIfDigestMatches skips upload & hashes 0 messages
            fpSpy.mockClear()
            const saveCallsBefore = (server.transport.saveChatContentDelta as any).mock.calls.length
            const skipped = await sync.saveChat('char', 0, 'chat', chat, {
                skipIfDigestMatches: res.digest,
                skipResultChat: true,
            })
            expect(skipped.skipped).toBe(true)
            expect(skipped.digest).toBe(res.digest)
            expect(fpSpy).toHaveBeenCalledTimes(0)
            expect((server.transport.saveChatContentDelta as any).mock.calls.length).toBe(saveCallsBefore)
        } finally {
            fpSpy.mockRestore()
        }
    })

    test('W5 Guardrail #1: skipIfDigestMatches cannot bypass unresolved-ref or conflicting-append guards', async () => {
        // Case 1: unresolved-ref
        const server1 = fakeServer({
            ...chatOf(2),
            bookmarks: ['m1'],
        })
        const sync1 = createChatDeltaSync(server1.transport, memoryCopies())
        const chat1 = structuredClone((await sync1.fetchChat('c1', 0, 'ch1'))!)
        // Remove m1 from message while leaving dangling bookmark ref -> unresolved-ref
        chat1.message.pop()
        const badDigest1 = computeClientChatBodyDigest(chat1)
        await expect(
            sync1.saveChat('c1', 0, 'ch1', chat1, { skipIfDigestMatches: badDigest1 }),
        ).rejects.toMatchObject({
            kind: 'unresolved-ref',
            missingRefIds: ['m1'],
        })

        // Case 2: conflicting-append via late conflict during reconciliation
        const server2 = fakeServer(chatOf(2))
        const sync2 = createChatDeltaSync(server2.transport, memoryCopies())
        const chat2 = structuredClone((await sync2.fetchChat('c2', 0, 'ch2'))!)
        server2.stored.message.push({ role: 'char', data: 'remote-dup', chatId: 'shared-id' })
        chat2.note = 'meta-change'
        let park!: () => void
        const parked = new Promise<void>((r) => { park = r })
        let release!: () => void
        const gate = new Promise<void>((r) => { release = r })
        const saveSpy = server2.transport.saveChatContentDelta as any
        const realSave = saveSpy.getMockImplementation()
        let call = 0
        saveSpy.mockImplementation(async (a: any, i: any, c: any, body: any, base: any) => {
            call++
            const res = await realSave(a, i, c, body, base)
            if (call === 2) {
                park()
                await gate
            }
            return res
        })
        const p = sync2.saveChat('c2', 0, 'ch2', chat2)
        await parked
        chat2.message.push({ role: 'char', data: 'local-dup-diverged', chatId: 'shared-id' })
        release()
        await p

        // Even if caller passes the exact digest of chat2 as skipIfDigestMatches, conflict MUST still throw!
        const badDigest2 = computeClientChatBodyDigest(chat2)
        await expect(
            sync2.saveChat('c2', 0, 'ch2', chat2, { skipIfDigestMatches: badDigest2 }),
        ).rejects.toMatchObject({
            kind: 'conflicting-append',
            conflictIds: ['shared-id'],
        })
    })

    test('W5 Guardrail #2: default saveChat result.chat does not alias localBaseMessagesMap elements', async () => {
        const server = fakeServer(chatOf(5))
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = structuredClone((await sync.fetchChat('char', 0, 'chat'))!)

        chat.message.push(msg(5, 'added'))
        const result = await sync.saveChat('char', 0, 'chat', chat)
        // External caller mutates returned result.chat.message[0]
        result.chat.message[0].data = 'CORRUPTED-BY-CALLER'

        // Next save of live chat (which still has original 'message 0') must NOT think index 0 changed
        chat.message.push(msg(6, 'second-add'))
        await sync.saveChat('char', 0, 'chat', chat)
        const [, , , body, base] = (server.transport.saveChatContentDelta as any).mock.calls.at(-1)
        expect(base.count).toBe(6)
        expect(body.message).toHaveLength(1)
        expect(server.stored.message[0].data).toBe('message 0')
    })

    test('bounded LRU evicts idle bases beyond maxInMemoryBases while pinning active saveQueues', async () => {
        const store = new Map<string, any>()
        for (const id of ['c1', 'c2', 'c3', 'c4']) {
            store.set(id, chatOf(3, { id }))
        }
        let releaseSlow!: () => void
        const slowGate = new Promise<void>((r) => { releaseSlow = r })
        let slowEntered!: () => void
        const waitSlowEntered = new Promise<void>((r) => { slowEntered = r })
        const transport: ChatDeltaTransport = {
            fetchChatContentDelta: vi.fn(async (_a, _i, chatId) => ({
                chat: structuredClone(store.get(chatId)),
                deltaBase: null,
            })),
            saveChatContentDelta: vi.fn(async (_a, _i, chatId, body, base) => {
                if (chatId === 'c1' && body.note === 'hold-in-queue') {
                    slowEntered()
                    await slowGate
                }
                const next = structuredClone(body)
                if (base) {
                    next.message = store.get(chatId).message.slice(0, base.count).concat(next.message)
                }
                store.set(chatId, next)
                return 'ok' as const
            }),
        }
        const sync = createChatDeltaSync(transport, memoryCopies(), { maxInMemoryBases: 2 })
        const ch1 = structuredClone((await sync.fetchChat('char', 0, 'c1'))!)
        const ch2 = structuredClone((await sync.fetchChat('char', 0, 'c2'))!)

        // Pin c1 in saveQueues while fetching c3 and c4 -> c2 gets evicted, c1 stays pinned
        ch1.note = 'hold-in-queue'
        const pendingC1 = sync.saveChat('char', 0, 'c1', ch1)
        await waitSlowEntered
        await sync.fetchChat('char', 0, 'c3')
        await sync.fetchChat('char', 0, 'c4')

        // waitForIdleSave waits until pendingC1 settles
        let idleResolved = false
        const idleP = sync.waitForIdleSave('char', 'c1').then(() => { idleResolved = true })
        await settle()
        expect(idleResolved).toBe(false)
        releaseSlow()
        await Promise.all([pendingC1, idleP])
        expect(idleResolved).toBe(true)

        // c2 was evicted, so saving c2 falls back cleanly to a full save (base === null)
        ch2.message.push(msg(3, 'after-eviction'))
        await sync.saveChat('char', 0, 'c2', ch2)
        const [, , , , c2Base] = (transport.saveChatContentDelta as any).mock.calls.at(-1)
        expect(c2Base).toBeNull()
        expect(store.get('c2').message).toHaveLength(4)
    })

    test('scoped clearConflictTracking deletes only specified missingRefIds', async () => {
        const server = fakeServer({
            ...chatOf(3),
            bookmarks: ['m1', 'm2'],
        })
        const sync = createChatDeltaSync(server.transport, memoryCopies())
        const chat = structuredClone((await sync.fetchChat('char', 0, 'chat'))!)

        // Delete m1 and m2 on server & local via a saved chat where m1/m2 are absent -> first save drops m1/m2 without bookmark ref
        chat.bookmarks = []
        chat.message = [chat.message[0]]
        await sync.saveChat('char', 0, 'chat', chat)
        // Both m1 and m2 are now in unresolvedMissingIdsMap!
        chat.bookmarks = ['m1', 'm2']
        await expect(sync.saveChat('char', 0, 'chat', chat)).rejects.toMatchObject({
            kind: 'unresolved-ref',
            missingRefIds: ['m1', 'm2'],
        })

        // Scoped clear of ONLY 'm1': 'm2' MUST remain guarded!
        sync.clearConflictTracking('char', 'chat', { missingRefIds: ['m1'] })
        let err: unknown
        try {
            await sync.saveChat('char', 0, 'chat', chat)
        } catch (e) {
            err = e
        }
        expect(isChatDeltaConflictError(err)).toBe(true)
        expect((err as ChatDeltaConflictError).missingRefIds).toEqual(['m2'])
    })
})
