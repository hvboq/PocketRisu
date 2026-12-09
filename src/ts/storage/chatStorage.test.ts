import { describe, test, expect, vi } from 'vitest'

// Stub out the heavy reactive modules so loading chatStorage.ts doesn't trigger
// unrelated $effect chains that fail in a stripped-down test environment.
// Mirror the production isChatStub semantics including the hybrid guard so
// the chat-data-loss tests below exercise the real intent.
const { fetchChatContentDelta, saveChatContentDelta, mockDb } = vi.hoisted(() => ({
    fetchChatContentDelta: vi.fn(),
    saveChatContentDelta: vi.fn(),
    mockDb: { value: { characters: [] as any[] } },
}))
vi.mock('../globalApi.svelte', () => ({
    forageStorage: { realStorage: { fetchChatContentDelta, saveChatContentDelta } },
}))
vi.mock('./database.svelte', () => ({
    getDatabase: () => mockDb.value,
    isChatStub: (chat: any) => chat
        && chat._stub === true
        && !Array.isArray(chat.message),
}))

const { chatToStub, stubToPlaceholder, convertStubsToPlaceholders, classifyChat } = await import('./chatStorage')
type Chat = any
type ChatStub = any

// Round-trip tests for stub ↔ placeholder conversions. The server merge layer
// relies on key presence ('in' semantics) to distinguish "user cleared this
// field" from "field is absent". Both client converters must preserve key
// presence end-to-end, otherwise null clears get dropped on the way out and
// stale fullChat metadata resurfaces on the next persist.

const blankChat = (overrides: Partial<Chat> = {}): Chat => ({
    message: [],
    note: '',
    name: 'test',
    localLore: [],
    id: 'c1',
    ...overrides,
})

test('a chat autosave suspension waits for an existing save and releases only its own suspension', async () => {
    const { isChatAutosaveSuspended, saveChatToServer, suspendChatAutosave } = await import('./chatStorage')
    let resolveSave!: (result: 'ok') => void
    saveChatContentDelta.mockReturnValueOnce(new Promise((resolve) => { resolveSave = resolve }))
    const pending = saveChatToServer('char-suspend', 0, 'chat-suspend', blankChat({ id: 'chat-suspend' }))
    const suspension = suspendChatAutosave('char-suspend', 'chat-suspend')
    const newer = suspendChatAutosave('char-suspend', 'chat-suspend')
    let idle = false
    void newer.idle.then(() => { idle = true })

    await Promise.resolve()
    expect(idle).toBe(false)
    expect(suspension.resume()).toBe(false)
    expect(isChatAutosaveSuspended('char-suspend', 'chat-suspend')).toBe(true)
    expect(isChatAutosaveSuspended('char-suspend', 'another-chat')).toBe(false)

    resolveSave('ok')
    await Promise.all([pending, newer.idle])
    expect(idle).toBe(true)
    expect(newer.resume()).toBe(true)
    expect(isChatAutosaveSuspended('char-suspend', 'chat-suspend')).toBe(false)
})

describe('chatToStub', () => {
    test('preserves explicit null folderId as a key', () => {
        const stub = chatToStub(blankChat({ folderId: null as any }))
        expect('folderId' in stub).toBe(true)
        expect(stub.folderId).toBeNull()
    })

    test('omits folderId when the chat has no such key', () => {
        const stub = chatToStub(blankChat())
        expect('folderId' in stub).toBe(false)
    })

    test('preserves a non-null folderId', () => {
        const stub = chatToStub(blankChat({ folderId: 'F1' }))
        expect(stub.folderId).toBe('F1')
    })

    test('same key-presence semantics applies to modules', () => {
        expect('modules' in chatToStub(blankChat({ modules: null as any }))).toBe(true)
        expect('modules' in chatToStub(blankChat({ modules: [] }))).toBe(true)
        expect('modules' in chatToStub(blankChat())).toBe(false)
    })

    test('same key-presence semantics applies to lastDate', () => {
        expect('lastDate' in chatToStub(blankChat({ lastDate: null as any }))).toBe(true)
        expect('lastDate' in chatToStub(blankChat({ lastDate: 0 }))).toBe(true)
        expect('lastDate' in chatToStub(blankChat())).toBe(false)
    })

    test('returns input untouched when already a stub', () => {
        const stub: ChatStub = { id: 'c1', name: 't', _stub: true }
        expect(chatToStub(stub)).toBe(stub)
    })
})

describe('stubToPlaceholder', () => {
    test('preserves explicit null folderId from server', () => {
        const stub: ChatStub = {
            id: 'c1',
            name: 't',
            _stub: true,
            folderId: null as any,
        }
        const placeholder = stubToPlaceholder(stub)
        expect('folderId' in placeholder).toBe(true)
        expect(placeholder.folderId).toBeNull()
    })

    test('omits folderId when stub has no such key', () => {
        const stub: ChatStub = { id: 'c1', name: 't', _stub: true }
        const placeholder = stubToPlaceholder(stub)
        expect('folderId' in placeholder).toBe(false)
    })

    test('marks placeholder for hydration', () => {
        const stub: ChatStub = { id: 'c1', name: 't', _stub: true }
        const placeholder = stubToPlaceholder(stub)
        expect(placeholder._placeholder).toBe(true)
        expect(placeholder.fmIndex).toBe(-1)
        expect(placeholder.message).toEqual([])
    })

    test('preserves modules key (null and array)', () => {
        const nullStub: ChatStub = { id: 'c1', name: 't', _stub: true, modules: null as any }
        expect('modules' in stubToPlaceholder(nullStub)).toBe(true)
        expect(stubToPlaceholder(nullStub).modules).toBeNull()

        const arrStub: ChatStub = { id: 'c1', name: 't', _stub: true, modules: ['m1'] }
        expect(stubToPlaceholder(arrStub).modules).toEqual(['m1'])
    })
})

// The bug this branch fixes: a user clearing folderId would round-trip into
// a "remove" patch op once the placeholder dropped the null key. With key
// presence preserved end-to-end, the explicit null survives placeholder →
// stub conversion and reaches the server merge layer as a real value.
describe('chat → stub → placeholder → stub round-trip', () => {
    test('null folderId survives the full round-trip', () => {
        const original = blankChat({ folderId: null as any })
        const stub1 = chatToStub(original)
        const placeholder = stubToPlaceholder({ ...stub1, _stub: true })
        const stub2 = chatToStub(placeholder)
        expect('folderId' in stub2).toBe(true)
        expect(stub2.folderId).toBeNull()
    })

    test('null modules survives the full round-trip', () => {
        const original = blankChat({ modules: null as any })
        const stub1 = chatToStub(original)
        const placeholder = stubToPlaceholder({ ...stub1, _stub: true })
        const stub2 = chatToStub(placeholder)
        expect('modules' in stub2).toBe(true)
        expect(stub2.modules).toBeNull()
    })

    test('absent folderId stays absent through the round-trip', () => {
        const original = blankChat()
        const stub1 = chatToStub(original)
        const placeholder = stubToPlaceholder({ ...stub1, _stub: true })
        const stub2 = chatToStub(placeholder)
        expect('folderId' in stub2).toBe(false)
    })

    test('non-null folderId survives the round-trip unchanged', () => {
        const original = blankChat({ folderId: 'F1' })
        const stub1 = chatToStub(original)
        const placeholder = stubToPlaceholder({ ...stub1, _stub: true })
        const stub2 = chatToStub(placeholder)
        expect(stub2.folderId).toBe('F1')
    })
})

// Hybrid corruption: a chat with `_stub: true` AND a real message array.
// Came from v1.4.x disk corruption. The lazy-loading invariants assume
// `_stub: true` means "metadata only", so the hybrid leaks Chat fields into
// patcher diffs and trips the chat-data guard. The fix self-heals by
// excluding hybrids from isChatStub (so chatToStub strips them properly)
// and by stripping the corrupt _stub flag in convertStubsToPlaceholders
// (preserving the real message data instead of resetting to placeholder).
describe('hybrid corruption (chat with _stub:true + message)', () => {
    const hybridChat = (overrides: any = {}): any => ({
        message: [{ role: 'user', data: 'hello' }],
        note: 'old note',
        name: 'h',
        localLore: [{ key: 'k' }],
        id: 'c-hybrid',
        _stub: true,
        ...overrides,
    })

    test('classifyChat tags _stub + message as "hybrid"', () => {
        expect(classifyChat(hybridChat())).toBe('hybrid')
    })

    test('chatToStub collapses hybrid down to a real stub (drops message)', () => {
        const result = chatToStub(hybridChat()) as any
        expect(result._stub).toBe(true)
        expect('message' in result).toBe(false)
        expect('note' in result).toBe(false)
        expect('localLore' in result).toBe(false)
        expect(result.id).toBe('c-hybrid')
        expect(result.name).toBe('h')
    })

    test('convertStubsToPlaceholders keeps hybrid as a Chat with message preserved', () => {
        const [recovered] = convertStubsToPlaceholders([hybridChat()])
        // _stub flag must be gone — leaving it would re-enter the hybrid loop.
        expect((recovered as any)._stub).toBeUndefined()
        // Original message must survive — converting to a placeholder would
        // reset it to [], which IS the data-loss bug we're guarding against.
        expect(Array.isArray(recovered.message)).toBe(true)
        expect(recovered.message.length).toBe(1)
        expect(recovered.message[0].data).toBe('hello')
        expect(recovered.note).toBe('old note')
        expect(recovered.localLore.length).toBe(1)
    })

    test('convertStubsToPlaceholders still converts real stubs to placeholders', () => {
        const realStub: ChatStub = { id: 'c1', name: 't', _stub: true }
        const [result] = convertStubsToPlaceholders([realStub])
        expect((result as any)._placeholder).toBe(true)
        expect(result.message).toEqual([])
        expect(result.fmIndex).toBe(-1)
    })

    test('convertStubsToPlaceholders leaves real Chats alone', () => {
        const realChat: Chat = {
            message: [], note: '', name: 'x', localLore: [], id: 'c2',
        }
        const [result] = convertStubsToPlaceholders([realChat])
        expect(result).toBe(realChat)   // same reference, untouched
    })

    test('hybrid round-trip self-heals: convert → chatToStub → no message leakage', () => {
        // Simulate the actual v1.4.x bug path:
        //   disk → decoded chat is hybrid → convertStubsToPlaceholders → patcher diff
        const [recovered] = convertStubsToPlaceholders([hybridChat()])
        const stub = chatToStub(recovered) as any
        expect(stub._stub).toBe(true)
        expect('message' in stub).toBe(false)
        expect('note' in stub).toBe(false)
        // Once stripped, the chat-data guard would see no chat-internal field
        // ops in a baseline-vs-current diff between two of these stubs.
    })
})

test('hydration resolves the placeholder by ID again after yielding a frame', async () => {
    const { ensureChatHydrated, isHydrating } = await import('./chatStorage')
    const sibling = blankChat({ id: 'sibling', message: [{ role: 'user', data: 'keep this' }] })
    const chats = [stubToPlaceholder({ id: 'target', name: 'target', _stub: true }), sibling]
    const restored = blankChat({ id: 'target', message: [{ role: 'char', data: 'restored' }], isStreaming: true })
    fetchChatContentDelta.mockResolvedValueOnce({ chat: restored, deltaBase: null })
    let paint!: FrameRequestCallback
    const frame = new Promise<void>(resolve => {
        vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => { paint = callback; resolve(); return 1 })
    })
    try {
        const hydration = ensureChatHydrated(chats, 0, 'char-a')
        await frame
        expect(isHydrating('char-a', 'target')).toBe(true)
        chats.reverse()
        paint(0)
        expect(await hydration).toBe(restored)
        expect(chats[0]).toBe(sibling)
        expect(chats[1]).toBe(restored)
        expect(restored.isStreaming).toBe(false)
        expect(isHydrating('char-a', 'target')).toBe(false)
    } finally { vi.unstubAllGlobals() }
})

test('canonical client SHA-256 digest matches Node and Rust shared fixed vectors including __proto__ and f64 parity (#phase13)', async () => {
    const { computeClientChatBodyDigest } = await import('./chatBodyDigest')
    const vec1 = JSON.parse('{"id":"v1","name":"Ignored","lastDate":123,"folderId":"f1","modules":["m"],"_stub":true,"message":[{"role":"char","data":"안녕😀"}],"scriptstate":{"10":1,"2":2,"안녕":"세상","😀":"emoji","neg":-0,"frac":1e-7}}')
    const protoObj = JSON.parse('{"id":"v2","message":[],"scriptstate":{"__proto__":"own"}}')
    const emptyState = JSON.parse('{"id":"v2","message":[],"scriptstate":{}}')
    const bigIntObj = JSON.parse('{"id":"v3","message":[],"big":9007199254740993}')
    const bigRounded = JSON.parse('{"id":"v3","message":[],"big":9007199254740992}')

    expect(computeClientChatBodyDigest(vec1)).toBe('v2:f7e8c8fa984cde7a568e681db70b83ab13d49be7665062a124a34b25d9734c84')
    expect(computeClientChatBodyDigest(protoObj)).toBe('v2:427bdd06e33c36ad810a4f49be12fd960e391b9979a069942a5c3e834b9ebd9b')
    expect(computeClientChatBodyDigest(emptyState)).toBe('v2:97cc4d29a2c331b84ad644488eff3ab73364d91a3325dd4ccd9378d4f1525bac')
    expect(computeClientChatBodyDigest(protoObj)).not.toBe(computeClientChatBodyDigest(emptyState))
    expect(computeClientChatBodyDigest(bigIntObj)).toBe('v2:793436249b026eb0925bf0cfd786c5bb9c5bada1f9cac357f12c1c5be3b317b8')
    expect(computeClientChatBodyDigest(bigIntObj)).toBe(computeClientChatBodyDigest(bigRounded))
})

test('browser encodeRisuSaveLegacy + decodeRisuSave preserves distinct own __proto__ and __proto_ keys (#phase14)', async () => {
    const { encodeRisuSaveLegacy, decodeRisuSave } = await import('./risuSave')
    const { computeClientChatBodyDigest } = await import('./chatBodyDigest')
    const { messageFingerprint } = await import('./chatFingerprint')
    const original = JSON.parse('{"id":"p-rt","message":[{"role":"user","chatId":"m1","data":"hi","extra":{"__proto__":"v1","__proto_":"v2"}}],"scriptstate":{"__proto__":"s1","__proto_":"s2","ok":42}}')

    const encoded = encodeRisuSaveLegacy(original, 'noCompression')
    const decoded = await decodeRisuSave(encoded)
    expect(Object.getPrototypeOf(decoded.scriptstate)).toBe(Object.prototype)
    expect(Object.getOwnPropertyDescriptor(decoded.scriptstate, '__proto__')?.value).toBe('s1')
    expect(Object.getOwnPropertyDescriptor(decoded.scriptstate, '__proto_')?.value).toBe('s2')
    expect(decoded.scriptstate.ok).toBe(42)
    expect(computeClientChatBodyDigest(decoded)).toBe(computeClientChatBodyDigest(original))
    expect(messageFingerprint(decoded.message[0])).toBe(messageFingerprint(original.message[0]))
})

test('hydration preserves concurrent stub metadata edits and deletes made while fetch is parked (#phase15)', async () => {
    const { ensureChatHydrated } = await import('./chatStorage')
    const placeholder = stubToPlaceholder({
        id: 'target-meta',
        name: 'OldPlaceholderName',
        folderId: 'F-old',
        modules: ['m-old'],
        lastDate: 1111,
        _stub: true,
    })
    const chats = [placeholder]
    const restored = blankChat({
        id: 'target-meta',
        name: 'StaleServerName',
        folderId: 'F-old',
        modules: ['m-old'],
        lastDate: 555,
        message: [{ role: 'char', data: 'restored' }],
    })
    let releaseFetch!: () => void
    const fetchGate = new Promise<void>((r) => { releaseFetch = r })
    let fetchParked!: () => void
    const waitFetchParked = new Promise<void>((r) => { fetchParked = r })
    fetchChatContentDelta.mockImplementationOnce(async () => {
        fetchParked()
        await fetchGate
        return { chat: restored, deltaBase: null }
    })
    let paint!: FrameRequestCallback
    const frame = new Promise<void>(resolve => {
        vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => { paint = callback; resolve(); return 1 })
    })
    try {
        const hydration = ensureChatHydrated(chats, 0, 'char-meta')
        await waitFetchParked
        placeholder.name = 'RenamedDuringHydration'
        placeholder.folderId = 'F-moved'
        delete (placeholder as any).modules
        placeholder.lastDate = 9999
        releaseFetch()
        await frame
        paint(0)
        const installed = (await hydration)!
        expect(installed.name).toBe('RenamedDuringHydration')
        expect(installed.folderId).toBe('F-moved')
        expect('modules' in installed).toBe(true)
        expect(installed.modules).toBeNull()
        expect(installed.lastDate).toBe(9999)
        const stub = JSON.parse(JSON.stringify(chatToStub(installed)))
        expect('modules' in stub).toBe(true)
        expect(stub.modules).toBeNull()
        expect(stub.folderId).toBe('F-moved')
    } finally { vi.unstubAllGlobals() }
})

test('forceReloadChatFromServer awaits in-flight save, clears streaming flags, updates digest & clears conflict', async () => {
    const { saveChatToServer, forceReloadChatFromServer } = await import('./chatStorage')
    const { chatSyncConflicts, recordChatSyncConflict, resetChatSyncConflicts } = await import('../status/chatSyncConflict')
    const { getSyncedChatBodyDigest, computeClientChatBodyDigest } = await import('./chatBodyDigest')
    const { get } = await import('svelte/store')

    resetChatSyncConflicts()
    const liveChat = blankChat({
        id: 'reload-1',
        name: 'My Chat',
        message: [{ role: 'user', data: 'local-dirty', chatId: 'm1' }],
    })
    mockDb.value = {
        characters: [{ chaId: 'char-r', chats: [liveChat] }],
    }

    let releaseSave!: () => void
    const saveGate = new Promise<void>((r) => { releaseSave = r })
    let saveEntered!: () => void
    const waitSaveEntered = new Promise<void>((r) => { saveEntered = r })
    saveChatContentDelta.mockImplementationOnce(async () => {
        saveEntered()
        await saveGate
        return 'ok'
    })

    const serverChat = blankChat({
        id: 'reload-1',
        name: 'Server Name',
        isStreaming: true,
        activeStreamingDisplayOptimizationMode: 'fast',
        message: [{ role: 'user', data: 'server-truth', chatId: 'm1' }],
    })
    fetchChatContentDelta.mockResolvedValueOnce({ chat: serverChat, deltaBase: null })

    recordChatSyncConflict({
        chaId: 'char-r',
        chatId: 'reload-1',
        kind: 'conflicting-append',
        conflictIds: ['m1'],
        missingRefIds: [],
        message: 'conflict',
        detectedAt: Date.now(),
    })

    // Start an in-flight save, then call forceReloadChatFromServer
    const saveP = saveChatToServer('char-r', 0, 'reload-1', liveChat)
    await waitSaveEntered

    const fetchCallsBefore = fetchChatContentDelta.mock.calls.length
    const reloadP = forceReloadChatFromServer('char-r', 'reload-1')
    await new Promise((r) => setTimeout(r, 0))
    // Must NOT start fetching while saveChat is still in flight (W5 Guardrail 1D#1)
    expect(fetchChatContentDelta.mock.calls.length).toBe(fetchCallsBefore)

    releaseSave()
    await saveP
    expect(await reloadP).toBe(true)

    const installed = mockDb.value.characters[0].chats[0]
    expect(installed.message[0].data).toBe('server-truth')
    expect(installed.isStreaming).toBe(false)
    expect(installed.activeStreamingDisplayOptimizationMode).toBeUndefined()
    expect(getSyncedChatBodyDigest('char-r', 'reload-1')).toBe(computeClientChatBodyDigest(installed))
    expect(get(chatSyncConflicts).size).toBe(0)
})

test.each(['pending', 'acknowledged'])('force reload leaves the original intact when a newer save is %s', async (saveStatus) => {
    const { saveChatToServer, forceReloadChatFromServer, isHydrating } = await import('./chatStorage')
    const { getSyncedChatBodyDigest, computeClientChatBodyDigest } = await import('./chatBodyDigest')
    const chaId = 'char-reload-race'
    const chatId = `reload-${saveStatus}`
    const live = blankChat({ id: chatId, message: [{ role: 'user', data: 'new text', chatId: 'm1' }] })
    const stale = blankChat({ id: chatId, message: [{ role: 'user', data: 'old text', chatId: 'm1' }] })
    mockDb.value = { characters: [{ chaId, chats: [live] }] }

    let finishFetch!: () => void
    const fetchGate = new Promise<void>(resolve => { finishFetch = resolve })
    let beginFetch!: () => void
    const fetchStarted = new Promise<void>(resolve => { beginFetch = resolve })
    fetchChatContentDelta.mockImplementationOnce(async () => {
        beginFetch()
        await fetchGate
        return { chat: stale, deltaBase: null }
    })
    const reload = forceReloadChatFromServer(chaId, chatId, () => true)
    await fetchStarted
    expect(isHydrating(chaId, chatId)).toBe(false)

    let finishSave!: () => void
    const saveGate = new Promise<void>(resolve => { finishSave = resolve })
    let beginSave!: () => void
    const saveStarted = new Promise<void>(resolve => { beginSave = resolve })
    saveChatContentDelta.mockImplementationOnce(async () => {
        beginSave()
        await saveGate
        return 'ok'
    })
    const saving = saveChatToServer(chaId, 0, chatId, live)
    await saveStarted
    if (saveStatus === 'acknowledged') {
        finishSave()
        await saving
    }
    finishFetch()
    try {
        expect(await reload).toBe(false)
        expect(mockDb.value.characters[0].chats[0]).toBe(live)
    } finally {
        finishSave()
        await saving
    }
    expect(getSyncedChatBodyDigest(chaId, chatId)).toBe(computeClientChatBodyDigest(live))
})
