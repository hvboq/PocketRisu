import { writable, get } from 'svelte/store'
import { beforeEach, describe, expect, it, vi } from 'vitest'

const {
    trackCharacterForSaveMock,
    trackChatForSaveMock,
    requestImmediateSaveMock,
    requestChatDataMock,
    clearPendingSendMock,
    claimPendingSendMock,
    registerPendingSendMock,
} = vi.hoisted(() => ({
    trackCharacterForSaveMock: vi.fn(),
    trackChatForSaveMock: vi.fn(),
    requestImmediateSaveMock: vi.fn(),
    requestChatDataMock: vi.fn(),
    clearPendingSendMock: vi.fn(),
    claimPendingSendMock: vi.fn(),
    registerPendingSendMock: vi.fn(),
}))

vi.mock('src/ts/stores.svelte', () => {
    const selected = writable(0)
    const chatDeselected = writable(false)
    const charEmotion = writable({})
    const currentTriggerId = writable<string | null>(null)
    return {
        DBState: { db: {} as any },
        selIdState: { selId: 0 },
        selectedCharID: selected,
        chatDeselected,
        CharEmotion: charEmotion,
        CurrentTriggerIdStore: currentTriggerId,
        HideIconStore: writable(false),
        moduleBackgroundEmbedding: writable(''),
        ReloadGUIPointer: writable(0),
        ReloadChatPointer: writable({}),
        MobileGUIStack: writable(0),
        OpenRealmStore: writable(false),
        claimLoadingOverlay: () => () => {},
        alertStore: writable({ type: 'none', msg: '' }),
    }
})

vi.mock('src/ts/storage/database.svelte', () => ({
    appVer: '2026.2.291',
    getDatabase: () => DBStateRef.db,
    setDatabase: (next: any) => { DBStateRef.db = next },
    getCurrentCharacter: () => {
        const idx = get(selectedCharIDRef)
        return DBStateRef.db.characters?.[idx]
    },
    getCurrentChat: () => {
        const idx = get(selectedCharIDRef)
        const c = DBStateRef.db.characters?.[idx]
        return c?.chats?.[c.chatPage]
    },
    setCurrentCharacter: (c: any) => {
        const idx = get(selectedCharIDRef)
        if (DBStateRef.db.characters?.[idx]) DBStateRef.db.characters[idx] = c
    },
    setCurrentChat: (chat: any) => {
        const idx = get(selectedCharIDRef)
        const c = DBStateRef.db.characters?.[idx]
        if (c) c.chats[c.chatPage] = chat
    },
    changeToPreset: (id: number) => {
        DBStateRef.db.botPresetsId = id
    },
    normalizeChat: (chat: any) => chat,
    loadTogglesFromChat: () => {},
    getCharacterByIndex: (i: number) => DBStateRef.db.characters?.[i],
    setCharacterByIndex: (i: number, c: any) => { DBStateRef.db.characters[i] = c },
    newChatModelDefaults: () => ({}),
    defaultSdDataFunc: () => ({}),
    saveImage: async () => '',
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    aiWatermarkingLawApplies: () => false,
    aiLawApplies: () => false,
    getFileSrc: () => Promise.resolve(''),
    prefetchAssetManifests: () => {},
    resolvePrioritizedAssetManifestNames: async () => ({}),
    readImage: async () => new Uint8Array(),
    trackCharacterForSave: trackCharacterForSaveMock,
    trackChatForSave: trackChatForSaveMock,
    requestImmediateSave: requestImmediateSaveMock,
    checkCharOrder: () => {},
    changeChatTo: () => {},
    downloadFile: async () => {},
    requiresFullEncoderReload: { state: false },
    AppendableBuffer: class {},
    forageStorage: { createAuth: async () => 'test-auth' },
}))

vi.mock('src/ts/tokenizer', () => ({
    ChatTokenizer: class {
        async tokenizeChat(chat: { content?: string }) {
            return Math.max(1, String(chat?.content ?? '').split(/\s+/).filter(Boolean).length)
        }
    },
    tokenize: async (s: string) => Math.max(1, String(s ?? '').split(/\s+/).filter(Boolean).length),
    tokenizeNum: async () => [],
}))

vi.mock('src/ts/parser/assetListHydration', () => ({
    hydrateAssetListsForCbs: async () => {},
    serializeForCbsScan: (v: unknown) => JSON.stringify(v ?? ''),
}))

vi.mock('src/ts/process/embedding/addinfo', () => ({
    additionalInformations: async () => '',
}))

vi.mock('src/ts/process/scriptings', () => ({
    runLuaEditTrigger: async (_char: any, _mode: string, content: any) => content,
    runScripted: async () => ({ stopSending: false, chat: undefined, res: undefined }),
}))

vi.mock('src/ts/process/files/inlays', () => ({
    getInlayAsset: async () => null,
}))

vi.mock('src/ts/process/inlayScreen', () => ({
    runInlayScreen: (_char: any, text: string) => ({ text, promise: null }),
    updateInlayScreen: (c: any) => c,
}))

vi.mock('src/ts/process/transformers', () => ({
    runImageEmbedding: async () => [{ generated_text: '' }],
}))

vi.mock('src/ts/process/stableDiff', () => ({
    stableDiff: async () => false as const,
}))

vi.mock('src/ts/process/tts', () => ({
    sayTTS: async () => {},
}))

vi.mock('src/ts/process/memory/hypav3', () => ({
    hypaMemoryV3: async () => ({ chats: [], currentTokens: 0 }),
}))

vi.mock('src/ts/process/memory/memoryPresets', () => ({
    getActiveHypaV3Preset: () => null,
}))

vi.mock('src/ts/process/request/pendingSends', () => ({
    registerPendingSend: registerPendingSendMock,
    clearPendingSend: clearPendingSendMock,
    claimPendingSend: claimPendingSendMock,
}))

vi.mock('src/ts/plugins/plugins.svelte', () => ({
    pluginV2: {
        chatOutput: new Set(),
        replacerbeforeRequest: new Set(),
        replacerafterRequest: new Set(),
        editdisplay: new Set(),
        editoutput: new Set(),
        editinput: new Set(),
        editprocess: new Set(),
        providers: new Map(),
        providerOptions: new Map(),
    },
}))

vi.mock('src/ts/alert', () => ({
    alertError: () => {},
    alertConfirm: async () => false,
    alertSelect: async () => '0',
    alertAddCharacter: async () => '',
    alertWait: () => {},
    notifyError: () => {},
    notifyInfo: () => {},
    notifySuccess: () => {},
    alertStore: writable({ type: 'none', msg: '' }),
}))

vi.mock('src/ts/process/request/request', () => ({
    requestChatData: requestChatDataMock,
}))

vi.mock('src/ts/model/modellist', async (importOriginal) => {
    const actual = await importOriginal<typeof import('src/ts/model/modellist')>()
    return {
        ...actual,
        getModelInfo: (id?: string | null) => ({
            id: id ?? '',
            name: id ?? 'MockModel',
            shortName: id ?? 'MockModel',
            fullName: id ?? 'MockModel',
            internalID: id ?? 'MockModel',
            provider: 0,
            format: 0,
            flags: [],
            parameters: [],
            tokenizer: 0,
        }),
    }
})

import { DBState as DBStateRef, selectedCharID as selectedCharIDRef } from 'src/ts/stores.svelte'
import { sendChat } from './index.svelte'
import { abortGeneration, chatGenKey, endAllGenerations, endGeneration, generationStates, isCharacterGenerating, startGeneration, stopGeneration } from './generationState'
import { refreshModules } from './modules'
import { changeChar } from '../characters'
import { postChatFile } from './files/multisend'

function deferred<T = void>() {
    let resolve!: (v: T) => void
    let reject!: (e: unknown) => void
    const promise = new Promise<T>((res, rej) => {
        resolve = res
        reject = rej
    })
    return { promise, resolve, reject }
}

function buildMultiCharDb() {
    const charA = {
        chaId: 'char-a',
        name: 'Alice',
        type: 'character',
        chatPage: 0,
        reloadKeys: 0,
        desc: 'Alice desc',
        personality: '',
        scenario: '',
        firstMessage: 'Hi from Alice',
        alternateGreetings: [],
        exampleMessage: '',
        systemPrompt: '',
        replaceGlobalNote: '',
        additionalText: '',
        globalLore: [],
        emotionImages: [],
        customscript: [],
        triggerscript: [],
        bias: [],
        modules: ['mod-a'],
        viewScreen: 'none',
        ttsMode: '',
        sdData: {},
        defaultVariables: 'roleVar=aliceDefault',
        chats: [
            {
                id: 'chat-a1',
                name: 'Alice Chat 1',
                note: 'Alice note',
                bindedPersona: 'persona-a',
                bindedBotPreset: 'preset-a',
                modules: [],
                localLore: [],
                fmIndex: -1,
                scriptstate: { $turnVar: 'alpha' },
                savedToggleValues: { toggle_style: 'styleA' },
                message: [
                    { role: 'user', data: 'Hello Alice', chatId: 'u-a1' },
                ],
            },
            {
                id: 'chat-a2',
                name: 'Alice Chat 2',
                note: 'Alice second chat',
                modules: [],
                localLore: [],
                fmIndex: -1,
                scriptstate: {},
                message: [{ role: 'user', data: 'Hello Alice 2', chatId: 'u-a2' }],
            },
        ],
    }

    const charB = {
        chaId: 'char-b',
        name: 'Bob',
        type: 'character',
        chatPage: 0,
        reloadKeys: 0,
        desc: 'Bob desc',
        personality: '',
        scenario: '',
        firstMessage: 'Hi from Bob',
        alternateGreetings: [],
        exampleMessage: '',
        systemPrompt: '',
        replaceGlobalNote: '',
        additionalText: '',
        globalLore: [],
        emotionImages: [],
        customscript: [],
        triggerscript: [],
        bias: [],
        modules: ['mod-b'],
        viewScreen: 'none',
        ttsMode: '',
        sdData: {},
        defaultVariables: 'roleVar=bobDefault',
        chats: [
            {
                id: 'chat-b1',
                name: 'Bob Chat 1',
                note: 'Bob note',
                bindedPersona: 'persona-b',
                bindedBotPreset: 'preset-b',
                modules: [],
                localLore: [],
                fmIndex: -1,
                scriptstate: { $turnVar: 'beta' },
                savedToggleValues: { toggle_style: 'styleB' },
                message: [
                    { role: 'user', data: 'Hello Bob', chatId: 'u-b1' },
                ],
            },
        ],
    }

    DBStateRef.db = {
        statics: { messages: 0, imports: 0 },
        aiModel: 'gpt-4o',
        subModel: 'gpt-4o-mini',
        maxContext: 8000,
        maxResponse: 500,
        mainPrompt: 'GLOBAL_MAIN',
        jailbreak: '',
        globalNote: '',
        additionalPrompt: '',
        descriptionPrefix: '',
        promptPreprocess: false,
        promptTemplate: null,
        promptSettings: {
            assistantPrefill: '',
            postEndInnerFormat: '',
            sendChatAsSystem: false,
            sendName: false,
            utilOverride: false,
            maxThoughtTagDepth: -1,
        },
        formatingOrder: ['main', 'description', 'chats', 'lastChat'],
        bias: [],
        customPromptTemplateToggle: '',
        templateDefaultVariables: '',
        moduleIntergration: '',
        igpPrompt: '',
        jailbreakToggle: false,
        chainOfThought: false,
        automaticCachePoint: false,
        removeIncompleteResponse: false,
        autoContinueMinTokens: 0,
        autoContinueChat: false,
        promptInfoInsideChat: false,
        promptTextInfoInsideChat: false,
        outputImageModal: false,
        rememberToolUsage: false,
        streamingDisplayOptimizationMode: 'balanced',
        ttsAutoSpeech: false,
        notification: false,
        globalChatVariables: { toggle_style: 'styleGlobal' },
        username: 'UserGlobal',
        personaPrompt: 'GlobalPersona',
        personas: [
            { id: 'persona-a', name: 'PersonaA', personaPrompt: 'PA_PROMPT', note: '', icon: '' },
            { id: 'persona-b', name: 'PersonaB', personaPrompt: 'PB_PROMPT', note: '', icon: '' },
        ],
        selectedPersona: 0,
        botPresetsId: 0,
        botPresets: [
            {
                id: 'preset-global',
                name: 'PresetGlobal',
                mainPrompt: 'GLOBAL_MAIN',
                jailbreak: '',
                globalNote: '',
                promptPreprocess: false,
                formatingOrder: ['main', 'lastChat'],
                bias: [],
                maxContext: 8000,
                maxResponse: 500,
                aiModel: 'gpt-4o',
                subModel: 'gpt-4o-mini',
                temperature: 80,
                frequencyPenalty: 0,
                PresensePenalty: 0,
                top_p: 1,
                top_k: 0,
                min_p: 0,
                top_a: 0,
                repetition_penalty: 1,
                outputImageModal: false,
                regex: [],
                customPromptTemplateToggle: '',
                templateDefaultVariables: '',
                moduleIntergration: '',
                promptTemplate: null,
            },
            {
                id: 'preset-a',
                name: 'PresetA',
                mainPrompt: 'PRESET_A char={{char}} turn={{getvar::turnVar}} tog={{getglobalvar::toggle_style}}',
                jailbreak: '',
                globalNote: '',
                promptPreprocess: false,
                formatingOrder: ['main', 'lastChat'],
                bias: [],
                maxContext: 8000,
                maxResponse: 500,
                aiModel: 'gpt-4o',
                subModel: 'gpt-4o-mini',
                temperature: 80,
                frequencyPenalty: 0,
                PresensePenalty: 0,
                top_p: 1,
                top_k: 0,
                min_p: 0,
                top_a: 0,
                repetition_penalty: 1,
                outputImageModal: false,
                regex: [],
                customPromptTemplateToggle: '',
                templateDefaultVariables: '',
                moduleIntergration: '',
                promptTemplate: null,
            },
            {
                id: 'preset-b',
                name: 'PresetB',
                mainPrompt: 'PRESET_B char={{char}} turn={{getvar::turnVar}} tog={{getglobalvar::toggle_style}}',
                jailbreak: '',
                globalNote: '',
                promptPreprocess: false,
                formatingOrder: ['main', 'lastChat'],
                bias: [],
                maxContext: 8000,
                maxResponse: 500,
                aiModel: 'gpt-4o',
                subModel: 'gpt-4o-mini',
                temperature: 80,
                frequencyPenalty: 0,
                PresensePenalty: 0,
                top_p: 1,
                top_k: 0,
                min_p: 0,
                top_a: 0,
                repetition_penalty: 1,
                outputImageModal: false,
                regex: [],
                customPromptTemplateToggle: '',
                templateDefaultVariables: '',
                moduleIntergration: '',
                promptTemplate: null,
            },
        ],
        modules: [],
        enabledModules: [],
        characters: [charA, charB],
        characterOrder: ['char-a', 'char-b'],
        banCharacterset: [],
    } as any
    selectedCharIDRef.set(0)
    refreshModules()
}

describe('concurrent multi-character send isolation', () => {
    beforeEach(() => {
        endAllGenerations()
        trackCharacterForSaveMock.mockReset()
        trackChatForSaveMock.mockReset()
        requestImmediateSaveMock.mockReset()
        requestChatDataMock.mockReset()
        clearPendingSendMock.mockReset()
        registerPendingSendMock.mockReset()
        claimPendingSendMock.mockReset()
        buildMultiCharDb()
    })

    it('rejects a deleted target instead of sending to the selected chat', async () => {
        const before = structuredClone(DBStateRef.db.characters[0].chats[0].message)
        const result = await sendChat(-1, { target: { chaId: 'char-b', chatId: 'deleted-chat' } })
        expect(result).toBe(false)
        expect(requestChatDataMock).not.toHaveBeenCalled()
        expect(DBStateRef.db.characters[0].chats[0].message).toEqual(before)
    })

    it('does not clear pending sends while generating a preview', async () => {
        expect(await sendChat(-1, { preview: true })).toBe(true)
        expect(clearPendingSendMock).not.toHaveBeenCalled()
    })

    it('does not clear a newer send tombstone when a stopped request returns late', async () => {
        const oldRequest = deferred<any>()
        const newRequest = deferred<any>()
        requestChatDataMock.mockImplementationOnce(() => oldRequest.promise).mockImplementationOnce(() => newRequest.promise)
        const oldSend = sendChat(-1)
        await vi.waitFor(() => expect(requestChatDataMock).toHaveBeenCalledTimes(1))
        stopGeneration('chat-a1', { graceMs: 0 })
        await vi.waitFor(() => expect(isCharacterGenerating('char-a')).toBe(false))
        const newSend = sendChat(-1)
        await vi.waitFor(() => expect(requestChatDataMock).toHaveBeenCalledTimes(2))
        clearPendingSendMock.mockClear()
        oldRequest.resolve({ type: 'success', result: 'Old reply.' })
        expect(await oldSend).toBe(false)
        expect(clearPendingSendMock).not.toHaveBeenCalled()
        expect(isCharacterGenerating('char-a')).toBe(true)
        newRequest.resolve({ type: 'success', result: 'New reply.' })
        expect(await newSend).toBe(true)
    })

    it('scopes a late cleanup even when the newer generation has detached', async () => {
        const oldRequest = deferred<any>()
        const newRequest = deferred<any>()
        requestChatDataMock.mockImplementationOnce(() => oldRequest.promise).mockImplementationOnce(() => newRequest.promise)
        const oldSend = sendChat(-1)
        await vi.waitFor(() => expect(requestChatDataMock).toHaveBeenCalledTimes(1))
        const oldId = get(generationStates).get('chat-a1')!.generationId
        stopGeneration('chat-a1', { graceMs: 0 })
        await vi.waitFor(() => expect(isCharacterGenerating('char-a')).toBe(false))
        const newSend = sendChat(-1)
        await vi.waitFor(() => expect(requestChatDataMock).toHaveBeenCalledTimes(2))
        const newId = get(generationStates).get('chat-a1')!.generationId
        endGeneration('chat-a1', { generationId: newId })
        clearPendingSendMock.mockClear()
        oldRequest.resolve({ type: 'success', result: 'Old reply.' })
        expect(await oldSend).toBe(false)
        expect(clearPendingSendMock).toHaveBeenCalledWith('chat-a1', oldId)
        expect(clearPendingSendMock).not.toHaveBeenCalledWith('chat-a1', newId)
        newRequest.resolve({ type: 'success', result: 'New reply.' })
        expect(await newSend).toBe(false)
    })

    it('does not release an active generation when translating a PO file', async () => {
        startGeneration('chat-a1', 'existing', { chaId: 'char-a' })
        const before = structuredClone(DBStateRef.db.characters[0].chats[0].message)
        await postChatFile({ name: 'sample.po', data: new TextEncoder().encode('msgid "hello"\nmsgstr ""\n\n') })
        expect(get(generationStates).get('chat-a1')?.generationId).toBe('existing')
        expect(DBStateRef.db.characters[0].chats[0].message).toEqual(before)
        expect(requestChatDataMock).not.toHaveBeenCalled()
    })

    it('keeps PO translation on the originating chat after selection changes', async () => {
        let calls = 0
        requestChatDataMock.mockImplementation(async (arg: any) => {
            expect(arg.currentChar.chaId).toBe('char-a')
            calls++
            selectedCharIDRef.set(1)
            return { type: 'success', result: 'Translated.' }
        })
        await postChatFile({ name: 'sample.po', data: new TextEncoder().encode('msgid "one"\nmsgstr ""\n\nmsgid "two"\nmsgstr ""\n\n') })
        expect(calls).toBe(2)
        expect(DBStateRef.db.characters[1].chats[0].message).toHaveLength(1)
    })

    it('holds the character guard while a resume claim is pending', async () => {
        const claim = deferred<boolean>()
        claimPendingSendMock.mockReturnValueOnce(claim.promise)
        requestChatDataMock.mockResolvedValue({ type: 'success', result: 'Reply.' })
        const resumed = sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, resume: { generationId: 'old-gen' } })
        await vi.waitFor(() => expect(claimPendingSendMock).toHaveBeenCalledWith('chat-a1', 'old-gen'))
        expect(isCharacterGenerating('char-a')).toBe(true)
        expect(registerPendingSendMock).not.toHaveBeenCalled()
        expect(await sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a2' } })).toBe(false)
        expect(await sendChat(-1, { target: { chaId: 'char-b', chatId: 'chat-b1' } })).toBe(true)
        claim.resolve(true)
        expect(await resumed).toBe(true)
        expect(claimPendingSendMock).toHaveBeenCalledTimes(1)
        expect(isCharacterGenerating('char-a')).toBe(false)
    })

    it('releases the guard without registering or clearing a tombstone when the claim fails', async () => {
        claimPendingSendMock.mockResolvedValueOnce(false)
        expect(await sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, resume: { generationId: null } })).toBe(false)
        expect(isCharacterGenerating('char-a')).toBe(false)
        expect(registerPendingSendMock).not.toHaveBeenCalled()
        expect(clearPendingSendMock).not.toHaveBeenCalled()
        expect(requestChatDataMock).not.toHaveBeenCalled()
        requestChatDataMock.mockResolvedValueOnce({ type: 'success', result: 'Reply.' })
        expect(await sendChat(-1)).toBe(true)
    })

    it('rechecks the original user tail after a blocked resume claim', async () => {
        const claim = deferred<boolean>()
        claimPendingSendMock.mockReturnValueOnce(claim.promise)
        const resumed = sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, resume: { generationId: 'old-gen' } })
        await vi.waitFor(() => expect(claimPendingSendMock).toHaveBeenCalledTimes(1))
        DBStateRef.db.characters[0].chats[0].message.push({ role: 'user', data: 'A different turn', chatId: 'new-turn' })
        claim.resolve(true)
        expect(await resumed).toBe(false)
        expect(registerPendingSendMock).not.toHaveBeenCalled()
        expect(requestChatDataMock).not.toHaveBeenCalled()
        expect(isCharacterGenerating('char-a')).toBe(false)
    })

    it('does not resume after its pending claim loses the generation guard', async () => {
        const claim = deferred<boolean>()
        const newRequest = deferred<any>()
        claimPendingSendMock.mockReturnValueOnce(claim.promise)
        requestChatDataMock.mockReturnValueOnce(newRequest.promise)
        const resumed = sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, resume: { generationId: 'old-gen' } })
        await vi.waitFor(() => expect(claimPendingSendMock).toHaveBeenCalledTimes(1))
        stopGeneration('chat-a1', { graceMs: 0 })
        await vi.waitFor(() => expect(isCharacterGenerating('char-a')).toBe(false))
        const next = sendChat(-1)
        await vi.waitFor(() => expect(requestChatDataMock).toHaveBeenCalledTimes(1))
        const newId = get(generationStates).get('chat-a1')?.generationId
        claim.resolve(true)
        expect(await resumed).toBe(false)
        expect(get(generationStates).get('chat-a1')?.generationId).toBe(newId)
        expect(requestChatDataMock).toHaveBeenCalledTimes(1)
        newRequest.resolve({ type: 'success', result: 'Reply.' })
        expect(await next).toBe(true)
    })

    it('claims only once when a resumed response auto-continues', async () => {
        DBStateRef.db.autoContinueChat = true
        claimPendingSendMock.mockResolvedValueOnce(true)
        requestChatDataMock.mockResolvedValueOnce({ type: 'success', result: 'Unfinished' })
            .mockResolvedValueOnce({ type: 'success', result: ' complete.' })
        expect(await sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, resume: { generationId: 'old-gen' } })).toBe(true)
        expect(claimPendingSendMock).toHaveBeenCalledTimes(1)
        expect(requestChatDataMock).toHaveBeenCalledTimes(2)
    })

    it('does not claim a resume that was already stopped', async () => {
        const controller = new AbortController()
        controller.abort()
        expect(await sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, signal: controller.signal, resume: { generationId: 'old-gen' } })).toBe(false)
        expect(claimPendingSendMock).not.toHaveBeenCalled()
        expect(registerPendingSendMock).not.toHaveBeenCalled()
        expect(isCharacterGenerating('char-a')).toBe(false)
    })

    it('runs two characters concurrently across changeChar with isolated presets, toggles, and streamed replies', async () => {
        const enc = (s: string) => ({ res: s })
        const gateA = deferred<void>()
        const gateB = deferred<void>()
        const capturedPrompts: Record<string, string> = {}

        requestChatDataMock.mockImplementation(async (arg: any) => {
            const chaId = arg.currentChar?.chaId as string
            capturedPrompts[chaId] = arg.formated.map((m: any) => m.content).join('\n')
            const stream = new ReadableStream<{ [key: string]: string }>({
                async start(controller) {
                    if (chaId === 'char-a') {
                        controller.enqueue(enc('Alice part 1.'))
                        await gateA.promise
                        controller.enqueue(enc('Alice part 1. Alice part 2.'))
                    } else {
                        controller.enqueue(enc('Bob part 1.'))
                        await gateB.promise
                        controller.enqueue(enc('Bob part 1. Bob part 2.'))
                    }
                    controller.close()
                },
            })
            return { type: 'streaming', result: stream }
        })

        // Start Char A (index 0)
        selectedCharIDRef.set(0)
        const promiseA = sendChat(-1)

        // Immediately switch selection to Char B via changeChar while Char A is still generating
        changeChar(1)
        expect(get(selectedCharIDRef)).toBe(1)

        // Start Char B (index 1) concurrently
        const promiseB = sendChat(-1)

        try {
            await vi.waitFor(() => {
                expect(isCharacterGenerating('char-a')).toBe(true)
                expect(isCharacterGenerating('char-b')).toBe(true)
                expect(capturedPrompts['char-a']).toBeDefined()
                expect(capturedPrompts['char-b']).toBeDefined()
            })

            // Verify prompt isolation (each got its own bound preset, char name, chatVar, and toggle)
            expect(capturedPrompts['char-a']).toContain('PRESET_A char=Alice turn=alpha tog=styleA')
            expect(capturedPrompts['char-b']).toContain('PRESET_B char=Bob turn=beta tog=styleB')
            expect(capturedPrompts['char-a']).not.toContain('Bob')
            expect(capturedPrompts['char-b']).not.toContain('Alice')
        } finally {
            // Always release deferred streams so assertions never leak active jobs
            gateB.resolve()
            gateA.resolve()
        }
        const [okA, okB] = await Promise.all([promiseA, promiseB])
        expect(okA).toBe(true)
        expect(okB).toBe(true)

        const charA = DBStateRef.db.characters.find((c: any) => c.chaId === 'char-a')
        const charB = DBStateRef.db.characters.find((c: any) => c.chaId === 'char-b')
        expect(charA.chats[0].message.at(-1)?.data).toBe('Alice part 1. Alice part 2.')
        expect(charB.chats[0].message.at(-1)?.data).toBe('Bob part 1. Bob part 2.')
        expect(isCharacterGenerating('char-a')).toBe(false)
        expect(isCharacterGenerating('char-b')).toBe(false)
        // Char A was hidden while selectedCharID === 1, so it must be queued for save
        expect(trackCharacterForSaveMock).toHaveBeenCalledWith('char-a')
        expect(trackChatForSaveMock).toHaveBeenCalledWith('char-a', 'chat-a1')
    })

    it('enforces at most 1 active request per character (blocks same chat & sibling chat, allows other char)', async () => {
        const gateA = deferred<void>()
        requestChatDataMock.mockImplementation(async (arg: any) => {
            if (arg.currentChar?.chaId === 'char-a') {
                await gateA.promise
            }
            return { type: 'success', result: `Reply for ${arg.currentChar?.name}.` }
        })

        selectedCharIDRef.set(0)
        const firstA = sendChat(-1)
        await vi.waitFor(() => expect(isCharacterGenerating('char-a')).toBe(true))

        // Second request to same chat of Char A must be rejected
        const sameChatSecondA = await sendChat(-1)
        expect(sameChatSecondA).toBe(false)

        // Autopilot uses a non-negative process index and must honor the same guard.
        expect(await sendChat(0)).toBe(false)

        // Second request to a sibling chat of Char A (chat-a2) must also be rejected
        const siblingChatA = await sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a2' } })
        expect(siblingChatA).toBe(false)

        // Request to Char B must succeed concurrently while Char A is in flight
        const firstB = await sendChat(-1, { target: { chaId: 'char-b', chatId: 'chat-b1' } })
        expect(firstB).toBe(true)

        gateA.resolve()
        expect(await firstA).toBe(true)
        expect(requestChatDataMock).toHaveBeenCalledTimes(2)
    })

    it('survives characters array reordering mid-stream and writes to the original character', async () => {
        const gateA = deferred<void>()
        requestChatDataMock.mockImplementation(async () => {
            const stream = new ReadableStream<{ [key: string]: string }>({
                async start(controller) {
                    controller.enqueue({ res: 'Chunk 1.' })
                    await gateA.promise
                    controller.enqueue({ res: 'Chunk 1. Final.' })
                    controller.close()
                },
            })
            return { type: 'streaming', result: stream }
        })

        selectedCharIDRef.set(0)
        const promiseA = sendChat(-1)
        await vi.waitFor(() => expect(isCharacterGenerating('char-a')).toBe(true))

        // Reorder DBState.db.characters so Char A moves from index 0 to index 1 and select Bob (now index 0)
        const [origA, origB] = DBStateRef.db.characters
        DBStateRef.db.characters = [origB, origA]
        selectedCharIDRef.set(0)

        gateA.resolve()
        expect(await promiseA).toBe(true)

        expect(origA.chats[0].message.at(-1)?.data).toBe('Chunk 1. Final.')
        expect(origB.chats[0].message).toHaveLength(1) // Bob untouched
        expect(trackCharacterForSaveMock).toHaveBeenCalledWith('char-a')
        expect(trackChatForSaveMock).toHaveBeenCalledWith('char-a', 'chat-a1')
    })

    it('isolates abort per character so aborting Char A leaves Char B streaming to completion', async () => {
        const gateA = deferred<void>()
        const gateB = deferred<void>()
        const ctlA = new AbortController()
        const ctlB = new AbortController()

        requestChatDataMock.mockImplementation(async (arg: any, _mode: any, abortSignal: AbortSignal) => {
            const chaId = arg.currentChar?.chaId
            if (chaId === 'char-a') {
                const stream = new ReadableStream<{ [key: string]: string }>({
                    async start(controller) {
                        controller.enqueue({ res: 'Alice partial' })
                        abortSignal?.addEventListener('abort', () => {
                            try { controller.error(new DOMException('Aborted', 'AbortError')) } catch {}
                        }, { once: true })
                        await gateA.promise
                    },
                })
                return { type: 'streaming', result: stream }
            }
            const streamB = new ReadableStream<{ [key: string]: string }>({
                async start(controller) {
                    await gateB.promise
                    controller.enqueue({ res: 'Bob done.' })
                    controller.close()
                },
            })
            return { type: 'streaming', result: streamB }
        })

        const pA = sendChat(-1, { target: { chaId: 'char-a', chatId: 'chat-a1' }, signal: ctlA.signal })
        const pB = sendChat(-1, { target: { chaId: 'char-b', chatId: 'chat-b1' }, signal: ctlB.signal })
        await vi.waitFor(() => {
            expect(isCharacterGenerating('char-a')).toBe(true)
            expect(isCharacterGenerating('char-b')).toBe(true)
        })

        ctlA.abort()
        abortGeneration(chatGenKey('chat-a1'))
        expect(await pA).toBe(false)
        expect(isCharacterGenerating('char-a')).toBe(false)
        expect(isCharacterGenerating('char-b')).toBe(true)

        gateB.resolve()
        expect(await pB).toBe(true)
        expect(DBStateRef.db.characters[1].chats[0].message.at(-1)?.data).toBe('Bob done.')
    })

    it('targets the originating character during hidden auto-continue while another character is selected', async () => {
        DBStateRef.db.autoContinueChat = true
        let callCount = 0
        const gateFirst = deferred<void>()

        requestChatDataMock.mockImplementation(async (arg: any) => {
            callCount++
            expect(arg.currentChar?.chaId).toBe('char-a')
            if (callCount === 1) {
                await gateFirst.promise
                // No trailing punctuation -> triggers autoContinueChat
                return { type: 'success', result: 'First unfinished thought' }
            }
            expect(arg.continue).toBe(true)
            return { type: 'success', result: ' completed cleanly.' }
        })

        selectedCharIDRef.set(0)
        const pA = sendChat(-1)
        await vi.waitFor(() => expect(callCount).toBe(1))

        // Switch UI selection to Char B before first turn ends & auto-continue begins
        selectedCharIDRef.set(1)
        gateFirst.resolve()

        expect(await pA).toBe(true)
        expect(callCount).toBe(2)
        expect(DBStateRef.db.characters[0].chats[0].message.at(-1)?.data).toBe('First unfinished thought completed cleanly.')
        expect(DBStateRef.db.characters[1].chats[0].message).toHaveLength(1)
    })
})
