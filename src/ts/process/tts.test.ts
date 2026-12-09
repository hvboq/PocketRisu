import { describe, it, expect, vi, beforeAll, beforeEach, afterEach } from 'vitest'
import { get, writable } from 'svelte/store'

const mockPipeline = vi.fn()
const mockDb: any = {
    username: 'Default User',
    userIcon: 'default-icon.png',
    characters: [],
    personas: [
        { id: 'p-a', name: 'Persona A', icon: 'icon-a.png', personaPrompt: '' },
        { id: 'p-b', name: 'Persona B', icon: 'icon-b.png', personaPrompt: '' },
    ],
}
const mockSelectedCharID = writable(0)
const mockGlobalFetch = vi.fn()

vi.mock('@huggingface/transformers', () => ({
    pipeline: mockPipeline,
    env: {
        localModelPath: 'https://sv.risuai.xyz/transformers/',
        useBrowserCache: false,
        useFSCache: false,
        useCustomCache: true,
        allowLocalModels: false,
        customCache: {},
    },
}))
vi.mock('wavefile', () => ({
    WaveFile: class {
        fromScratch() {}
        toBuffer() { return new Uint8Array([1, 2, 3, 4]) }
    },
}))
vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => mockDb,
    getCurrentCharacter: () => mockDb.characters[get(mockSelectedCharID)],
    setDatabase: vi.fn(),
}))
vi.mock('src/ts/stores.svelte', () => ({
    DBState: { get db() { return mockDb } },
    selectedCharID: mockSelectedCharID,
}))
vi.mock('src/ts/globalApi.svelte', () => ({
    globalFetch: mockGlobalFetch,
    loadAsset: vi.fn(async () => new Uint8Array()),
    saveAsset: vi.fn(),
}))
vi.mock('src/ts/alert', () => ({
    alertInput: vi.fn(),
    alertMd: vi.fn(),
    alertNormal: vi.fn(),
    alertSelect: vi.fn(),
    notifyError: vi.fn(),
}))
vi.mock('src/lang', () => ({
    language: { errors: { httpError: 'HTTP Error: ' }, unsupportedFileType: 'Unsupported' },
}))
vi.mock('src/lib/UI/PopupList.svelte', () => ({ default: {} }))
vi.mock('src/ts/characters', () => ({
    createBlankChar: vi.fn(),
    getCharImage: vi.fn(),
}))
vi.mock('src/ts/parser/parser.svelte', () => ({
    risuChatParser: (t: string) => t,
}))
vi.mock('../translator/translator', () => ({
    runTranslator: vi.fn(),
    translateVox: vi.fn(),
}))
vi.mock('src/ts/process/index.svelte', () => ({
    sendChat: vi.fn(),
}))
vi.mock('src/ts/process/lorebook.svelte', () => ({
    loadLoreBookV3Prompt: vi.fn(),
}))
vi.mock('src/ts/process/triggers', () => ({
    runTrigger: vi.fn(),
}))
vi.mock('src/ts/process/triggerOrigin', () => ({
    setTriggerOriginChat: vi.fn(),
}))

function deferred<T>() {
    let resolve!: (v: T) => void
    let reject!: (e: unknown) => void
    const promise = new Promise<T>((res, rej) => { resolve = res; reject = rej })
    return { promise, resolve, reject }
}

describe('concurrent VITS, /speak cancellation, and captured persona attribution', () => {
    beforeAll(async () => {
        // Load command dependencies before timing cancellation or audio work.
        await import('./command')
    })

    beforeEach(() => {
        vi.resetModules()
        mockPipeline.mockReset()
        mockGlobalFetch.mockReset()
        mockDb.characters = []
        mockSelectedCharID.set(0)
        vi.stubGlobal('caches', { open: vi.fn(async () => ({ put: vi.fn(), match: vi.fn() })) })
    })

    afterEach(() => {
        vi.unstubAllGlobals()
    })

    it('keeps per-model VITS pipelines isolated when loads complete out of order and retries failures', async () => {
        const decodeAudioData = vi.fn((_buf: ArrayBuffer, cb?: (d: unknown) => void) => { cb?.({}) })
        const createBufferSource = vi.fn(() => ({ buffer: null, connect: vi.fn(), start: vi.fn() }))
        vi.stubGlobal('AudioContext', class {
            destination = {}
            decodeAudioData = decodeAudioData
            createBufferSource = createBufferSource
            close = vi.fn(async () => {})
        })

        const calls: string[] = []
        const loaderA = deferred<any>()
        const loaderB = deferred<any>()
        let bLoads = 0
        mockPipeline.mockImplementation(async (_task: string, modelId: string) => {
            if (modelId === 'model-a') return loaderA.promise
            if (modelId === 'model-b') {
                bLoads += 1
                if (bLoads === 1) throw new Error('transient model-b error')
                return loaderB.promise
            }
            throw new Error(`unexpected model ${modelId}`)
        })

        const { runVITS } = await import('./transformers')
        // First failure is evicted from cache so subsequent calls reload.
        await expect(runVITS('fail-first', 'model-b')).rejects.toThrow('transient model-b error')

        const pA = runVITS('hello A', 'model-a')
        const pB1 = runVITS('hello B1', 'model-b')

        loaderB.resolve(async (text: string) => { calls.push(`B:${text}`); return { sampling_rate: 16000, audio: new Float32Array(2) } })
        await pB1
        loaderA.resolve(async (text: string) => { calls.push(`A:${text}`); return { sampling_rate: 16000, audio: new Float32Array(2) } })
        await pA
        await runVITS('hello B2', 'model-b')

        expect(calls).toEqual(['B:hello B1', 'A:hello A', 'B:hello B2'])
        expect(mockPipeline).toHaveBeenCalledTimes(3)
    })

    it('forwards Stop signal through /speak to abort in-flight globalFetch before audio playback', async () => {
        const decodeAudioData = vi.fn()
        vi.stubGlobal('AudioContext', class {
            destination = {}
            decodeAudioData = decodeAudioData
            createBufferSource = vi.fn()
            close = vi.fn(async () => {})
        })

        const charA = {
            chaId: 'char-a',
            type: 'character',
            ttsMode: 'openai',
            oaiVoice: 'alloy',
            chatPage: 0,
            chats: [{ id: 'chat-a', name: 'Chat A', message: [] }],
        }
        mockDb.characters = [charA]

        const ctrl = new AbortController()
        mockGlobalFetch.mockImplementationOnce(async (_url: string, arg: { abortSignal?: AbortSignal }) => {
            expect(arg.abortSignal).toBe(ctrl.signal)
            ctrl.abort()
            return { ok: false, data: 'aborted', headers: {}, status: 400 }
        })

        const { processMultiCommand } = await import('./command')
        const out = await processMultiCommand('/speak hello', { chaId: 'char-a', chatId: 'chat-a' }, ctrl.signal)
        expect(out).toBe('')
        expect(mockGlobalFetch).toHaveBeenCalledTimes(1)
        expect(decodeAudioData).not.toHaveBeenCalled()
    })

    it('uses captured chat bindedPersona for getUserName and getUserIcon even after selectedCharID switches', async () => {
        const chatA = { id: 'chat-a', bindedPersona: 'p-a', message: [] }
        const chatB = { id: 'chat-b', bindedPersona: 'p-b', message: [] }
        mockDb.characters = [
            { chaId: 'char-a', chatPage: 0, chats: [chatA] },
            { chaId: 'char-b', chatPage: 0, chats: [chatB] },
        ]
        mockSelectedCharID.set(1) // Foreground selected B

        const { getUserName, getUserIcon } = await import('../util')
        expect(getUserName(chatA as any)).toBe('Persona A')
        expect(getUserIcon(chatA as any)).toBe('icon-a.png')
    })

    it('evicts oldest idle VITS pipeline beyond limit and disposes it without reloading warm ones', async () => {
        const decodeAudioData = vi.fn((_buf: ArrayBuffer, cb?: (d: unknown) => void) => { cb?.({}) })
        const createBufferSource = vi.fn(() => ({ buffer: null, connect: vi.fn(), start: vi.fn() }))
        vi.stubGlobal('AudioContext', class {
            destination = {}
            decodeAudioData = decodeAudioData
            createBufferSource = createBufferSource
            close = vi.fn(async () => {})
        })

        const disposeSpies = new Map<string, ReturnType<typeof vi.fn>>()
        mockPipeline.mockImplementation(async (_task: string, modelId: string) => {
            const dispose = vi.fn(async () => {})
            disposeSpies.set(modelId, dispose)
            const synth: any = async () => ({ sampling_rate: 16000, audio: new Float32Array(2) })
            synth.dispose = dispose
            return synth
        })

        const { runVITS } = await import('./transformers')
        await runVITS('1', 'model-a')
        await runVITS('2', 'model-b')
        await runVITS('3', 'model-c')
        // model-a was evicted and disposed immediately since it was idle.
        expect(disposeSpies.get('model-a')).toHaveBeenCalledTimes(1)
        expect(disposeSpies.get('model-b')).not.toHaveBeenCalled()
        expect(disposeSpies.get('model-c')).not.toHaveBeenCalled()

        // model-b and model-c are still warm (no extra pipeline loads).
        await runVITS('4', 'model-b')
        await runVITS('5', 'model-c')
        expect(mockPipeline).toHaveBeenCalledTimes(3)
    })

    it('defers dispose of an evicted VITS pipeline until its in-flight synthesis completes', async () => {
        const decodeAudioData = vi.fn((_buf: ArrayBuffer, cb?: (d: unknown) => void) => { cb?.({}) })
        const createBufferSource = vi.fn(() => ({ buffer: null, connect: vi.fn(), start: vi.fn() }))
        vi.stubGlobal('AudioContext', class {
            destination = {}
            decodeAudioData = decodeAudioData
            createBufferSource = createBufferSource
            close = vi.fn(async () => {})
        })

        const synthGateA = deferred<{ sampling_rate: number; audio: Float32Array }>()
        const disposeA = vi.fn(async () => {})
        const disposeB = vi.fn(async () => {})
        const disposeC = vi.fn(async () => {})
        mockPipeline.mockImplementation(async (_task: string, modelId: string) => {
            if (modelId === 'model-a') {
                const synth: any = async () => synthGateA.promise
                synth.dispose = disposeA
                return synth
            }
            const synth: any = async () => ({ sampling_rate: 16000, audio: new Float32Array(2) })
            synth.dispose = modelId === 'model-b' ? disposeB : disposeC
            return synth
        })

        const { runVITS } = await import('./transformers')
        const inFlightA = runVITS('slow', 'model-a')
        // Let model-a start synthesizing before loading b and c.
        await vi.waitFor(() => {
            expect(mockPipeline).toHaveBeenCalledWith('text-to-speech', 'model-a')
        })
        await runVITS('b', 'model-b')
        await runVITS('c', 'model-c')

        // model-a was evicted from cache, but must NOT be disposed yet while active > 0.
        expect(disposeA).not.toHaveBeenCalled()
        synthGateA.resolve({ sampling_rate: 16000, audio: new Float32Array(2) })
        await inFlightA
        expect(disposeA).toHaveBeenCalledTimes(1)
        expect(disposeB).not.toHaveBeenCalled()
        expect(disposeC).not.toHaveBeenCalled()
    })

    it('reuses an active synthesizer instead of reloading the model and keeps it across idle LRU eviction', async () => {
        const decodeAudioData = vi.fn((_buf: ArrayBuffer, cb: (data: unknown) => void) => { cb({ duration: 1 }) })
        const createBufferSource = vi.fn(() => {
            const node: any = {
                buffer: null,
                onended: null,
                connect: vi.fn(),
                start: vi.fn(() => {
                    queueMicrotask(() => node.onended?.())
                }),
            }
            return node
        })
        vi.stubGlobal('AudioContext', class {
            destination = {}
            decodeAudioData = decodeAudioData
            createBufferSource = createBufferSource
            close = vi.fn(async () => {})
        })

        const gatesA: Array<ReturnType<typeof deferred<{ sampling_rate: number; audio: Float32Array }>>> = []
        const disposeA = vi.fn(async () => {})
        const disposeB = vi.fn(async () => {})
        const disposeC = vi.fn(async () => {})
        mockPipeline.mockImplementation(async (_task: string, modelId: string) => {
            if (modelId === 'model-a') {
                const synth: any = async () => {
                    const g = deferred<{ sampling_rate: number; audio: Float32Array }>()
                    gatesA.push(g)
                    return g.promise
                }
                synth.dispose = disposeA
                return synth
            }
            const synth: any = async () => ({ sampling_rate: 16000, audio: new Float32Array(2) })
            synth.dispose = modelId === 'model-b' ? disposeB : disposeC
            return synth
        })

        const { runVITS } = await import('./transformers')
        const inFlightA1 = runVITS('slow-1', 'model-a')
        await vi.waitFor(() => {
            expect(gatesA).toHaveLength(1)
        })
        await runVITS('b', 'model-b')
        await runVITS('c', 'model-c')

        // Second synthesis with model-a starts while the first is still running.
        const inFlightA2 = runVITS('slow-2', 'model-a')
        await vi.waitFor(() => {
            expect(gatesA).toHaveLength(2)
        })
        expect(mockPipeline).toHaveBeenCalledTimes(3)
        expect(disposeA).not.toHaveBeenCalled()

        gatesA[0].resolve({ sampling_rate: 16000, audio: new Float32Array(2) })
        gatesA[1].resolve({ sampling_rate: 16000, audio: new Float32Array(2) })
        await Promise.all([inFlightA1, inFlightA2])

        // All 3 models are now idle (MAX_IDLE_SYNTHESIZERS = 2): model-b is oldest idle and disposed; model-a stays cached.
        expect(disposeA).not.toHaveBeenCalled()
        expect(disposeB).toHaveBeenCalledTimes(1)
        expect(disposeC).not.toHaveBeenCalled()
    })
})
