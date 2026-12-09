import { vi } from 'vitest'
import { get, writable } from 'svelte/store'
import type { ModelPreset } from '../../preset/types'
import type { Chat, Database, loreBook } from '../../storage/database.svelte'

const mockIO = vi.hoisted(() => ({
    fetchNative: vi.fn(),
    requestImmediateSave: vi.fn(),
    flushSaves: vi.fn(async () => true),
    trackChatForSave: vi.fn(),
    scoreEmotion: vi.fn(),
    getFileSrc: vi.fn(async (path: string) => '/assets/' + path),
}))

vi.mock('../../globalApi.svelte', () => ({
    ...mockIO, forageStorage: { createAuth: async () => 'test-auth' },
    saveAsset: vi.fn(), prefetchAssetManifests: vi.fn(), aiWatermarkingLawApplies: () => false,
}))
vi.mock('../../stores.svelte', () => {
    const selectedCharID = writable(-1)
    const selIdState = { selId: -1 }
    selectedCharID.subscribe(value => { selIdState.selId = value })
    return { DBState: { db: {} }, selectedCharID, selIdState, CharEmotion: writable({}),
        ReloadGUIPointer: writable(0), ReloadChatPointer: writable({}), CurrentTriggerIdStore: writable(null) }
})
vi.mock('../../plugins/plugins.svelte', () => ({
    pluginV2: Object.fromEntries(['editinput', 'editoutput', 'editprocess', 'editdisplay', 'chatOutput',
        'replacerbeforeRequest', 'replacerafterRequest'].map(key => [key, new Set()])),
}))
vi.mock('../../tokenizer', () => ({
    ChatTokenizer: class { async tokenizeChat() { return 2 } },
    tokenize: async () => 2, tokenizeNum: async () => [1],
}))
vi.mock('../mcp/mcp', () => ({ getTools: async () => [] }))
vi.mock('../memory/hypamemory', () => ({
    HypaProcesser: class { async addText() {} similaritySearchScored = mockIO.scoreEmotion },
}))
// Leave the prompt, CBS, scripts, lore, binding, adapter and stream pipeline real.
// These integrations otherwise initialize browser workers, WASM, or app UI at import.
vi.mock('../../characterCards', () => ({}))
vi.mock('../../characterPackage', () => ({}))
vi.mock('../../interchangeability', () => ({}))
vi.mock('../../proton/protonImport', () => ({}))
vi.mock('../../translator/translator', () => ({}))
vi.mock('../../alert', () => ({ alertError: (message: string) => { throw Error(message) } }))
vi.mock('src/lib/UI/PopupList.svelte', () => ({ default: {} }))
vi.mock('../memory/hypav3', () => ({}))
vi.mock('../request/openAI/requests', () => ({}))
vi.mock('../request/anthropic', () => ({}))
vi.mock('../request/google', () => ({}))
vi.mock('../../characterArchive', () => ({}))
vi.mock('../transformers', () => ({}))
vi.mock('../command', () => ({}))
vi.mock('../stableDiff', () => ({}))
vi.mock('../tts', () => ({}))
vi.mock('../files/inlays', () => ({}))

import { createBlankChar } from '../../characters'
import { normalizeChat, setDatabase } from '../../storage/database.svelte'
import { DBState, CharEmotion, selectedCharID } from '../../stores.svelte'
import { generationStates, endAllGenerations } from '../generationState'
import { resetReplyActivity } from '../../status/replyActivity'
import { sendChat } from '../index.svelte'

export const io = mockIO

export function gate() {
    let open!: () => void
    const reached = new Promise<void>(resolve => { open = resolve })
    return { reached, open }
}

export class StreamLane {
    readonly entered = gate()
    readonly headers = gate()
    readonly encoder = new TextEncoder()
    private controller!: ReadableStreamDefaultController<Uint8Array>
    private closed = false
    readonly stream = new ReadableStream<Uint8Array>({ start: c => { this.controller = c } })
    request?: { url: string, method: string, body: any, generationId: string, signal: AbortSignal }

    async fetch(url: string, init: { body: string, method: string, chatId: string, signal: AbortSignal }) {
        this.request = { url, method: init.method, body: JSON.parse(init.body), generationId: init.chatId, signal: init.signal }
        this.entered.open()
        await this.headers.reached
        return new Response(this.stream, { headers: { 'content-type': 'text/event-stream' } })
    }
    write(text: string) {
        const delta = { choices: [{ index: 0, delta: { content: text } }] }
        this.controller.enqueue(this.encoder.encode('data: ' + JSON.stringify(delta) + '\n\n'))
    }
    finish() {
        if (this.closed) return
        this.closed = true
        this.headers.open()
        this.controller.enqueue(this.encoder.encode('data: [DONE]\n\n'))
        this.controller.close()
    }
}

function preset(id: string): ModelPreset {
    return {
        id: 'preset-' + id, name: 'Preset ' + id, createdAt: 1, updatedAt: 1,
        useStreaming: true, maxContext: id === 'a' ? 4096 : 8192, userValues: {}, inlineCredential: 'fixture',
        profileSnapshot: {
            providerBaseId: 'fixture', providerBaseVersion: 1, profileId: 'profile-' + id, profileVersion: 1,
            modelId: 'wire-' + id, adapterKind: 'openai-compatible',
            auth: { kind: 'bearer', fields: ['apiKey'] },
            endpoint: { kind: 'static', url: 'https://provider.test/' + id + '/main' },
            schema: [], uiSchema: { groups: [], fields: [] }, defaults: { max_tokens: id === 'a' ? 128 : 256 },
            capabilities: ['streaming'], headerTemplate: { 'Content-Type': 'application/json' },
        },
    }
}
function lore(content: string): loreBook {
    return { content, key: '', comment: content, alwaysActive: true, insertorder: 100,
        secondkey: '', mode: 'normal', selective: false }
}

export function createHarness() {
    setDatabase({ characters: [], promptTemplate: [
        { type: 'plain', role: 'system', type2: 'normal', text: '{{char}}|{{user}}|{{getvar::score}}|{{getglobalvar::toggle_mode}}|{{getglobalvar::toggle_detail}}|{{getvar::faction}}|{{previouscharchat}}' },
        { type: 'persona' }, { type: 'lorebook' }, { type: 'chat', rangeStart: 0, rangeEnd: 'end' },
    ], promptInfoInsideChat: true, nodeOnlyServerSideRequests: false, streamingDisplayOptimizationMode: 'off',
        showRequestStatus: false, requestLogEnabled: false,
        customPromptTemplateToggle: 'mode=Mode\ndetail=Detail', globalChatVariables: { toggle_mode: 'B-mode', toggle_detail: '1' },
        username: 'Poison user', aiModel: 'gpt4', maxContext: 65000,
    } as unknown as Database)
    const db = DBState.db
    for (const id of ['a', 'b', 'c']) {
        const c = createBlankChar()
        c.name = 'Character ' + id
        c.chaId = 'char-' + id
        c.reloadKeys = 0
        c.defaultVariables = 'faction=faction-' + id
        c.firstMessage = 'greeting-' + id
        c.chatPage = id === 'a' ? 1 : 0
        db.personas.push({ id: 'persona-' + id, name: 'User ' + id, personaPrompt: 'persona-prompt-' + id,
            icon: '', embeddedModule: { id: '$embedded', name: id, description: '', lorebook: [lore('embedded-lore-' + id)] } })
        db.modelPresets.push(preset(id))
        c.chats = [1, 2].map(n => normalizeChat({
            id: 'chat-' + id + n, name: id + n, fmIndex: -1,
            scriptstate: { $score: id + n + '-score' }, bindedPersona: 'persona-' + id,
            savedToggleValues: { toggle_mode: id.toUpperCase() + '-mode' },
            savedToggleUnsetKeys: ['toggle_detail'],
            useModelPreset: true, modelBinding: { main: 'preset-' + id, sub: 'preset-' + id, separateAux: false, aux: {} },
            message: [{ role: 'char', data: 'prior-' + id + n, chatId: 'prior-' + id + n },
                { role: 'user', data: 'question-' + id + n, chatId: 'question-' + id + n }],
            localLore: [lore('local-lore-' + id + n)],
        }))
        db.characters.push(c)
    }
    selectedCharID.set(1)
    CharEmotion.set({})
    resetReplyActivity()
    endAllGenerations()
    vi.clearAllMocks()
    const lanes = { a: new StreamLane(), b: new StreamLane() }
    const allLanes = new Set(Object.values(lanes))
    const sends: Promise<boolean>[] = []
    io.fetchNative.mockImplementation((url: string, input) => {
        const id = new URL(url).pathname.split('/')[1]
        if (id !== 'a' && id !== 'b') throw Error('Unexpected provider endpoint ' + url)
        return lanes[id].fetch(url, input)
    })
    const unexpected: string[] = []
    const server = vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
        const url = String(input)
        if (init?.method === 'DELETE' && /^\/api\/pending-sends\/chat-[ab]1\?generationId=/.test(url)) return Response.json({})
        unexpected.push(url)
        throw Error('Unexpected fetch ' + url)
    })
    const char = (id: string) => DBState.db.characters.find(c => c.chaId === 'char-' + id)!
    const chat = (id: string, n = 1): Chat => char(id).chats.find(c => c.id === 'chat-' + id + n)!
    const send = (id: 'a' | 'b', options: Parameters<typeof sendChat>[1] = {}, index = -1, n = 1) => {
        const p = sendChat(index, { targetChaId: 'char-' + id, targetChatId: 'chat-' + id + n, ...options })
        sends.push(p)
        void p.catch(() => {}) // The caller awaits the original promise after the interleaving gates.
        return p
    }
    return { lanes, get db() { return DBState.db }, char, chat, send, replaceLane(id: 'a' | 'b') {
        const lane = lanes[id] = new StreamLane()
        allLanes.add(lane)
        return lane
    }, async cleanup() {
        for (const lane of allLanes) lane.finish()
        await Promise.allSettled(sends)
        server.mockRestore()
        if (get(generationStates).size) throw Error('Generation still registered after completion')
        if (unexpected.length) throw Error('Unexpected fetches: ' + unexpected.join(', '))
    } }
}

