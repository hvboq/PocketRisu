import { describe, it, expect, vi, beforeAll, beforeEach } from 'vitest'
import type { ModelPreset } from '../preset/types'
import type { TranslatorPreset } from './presets'

const store = new Map<string, unknown>()
const readPersistentJson = vi.fn(async (key: string) => store.get(key) ?? null)
const writePersistentJson = vi.fn(async (key: string, value: unknown) => { store.set(key, value) })
const clearPersistentPrefix = vi.fn(async () => { store.clear() })
const getPersistentItemVersion = vi.fn(async (_key: string): Promise<string | null> => null)
const writePersistentJsonIfVersion = vi.fn(async (_key: string, _value: unknown, _version: string) => false)
vi.mock('../storage/persistentKv', () => ({
    makeHashedStorageKey: async (prefix: string, text: string) => prefix + text,
    readPersistentJson,
    writePersistentJson,
    clearPersistentPrefix,
    getPersistentItemVersion,
    writePersistentJsonIfVersion,
    listPersistentKeys: async () => [...store.keys()],
}))
const requestChatData = vi.fn(async (..._args: unknown[]) => ({ type: 'success', result: '' }))
vi.mock('../process/request/request', () => ({ requestChatData }))
const processScriptFull = vi.fn(async (_char: unknown, data: string, _mode?: unknown, _chatId?: unknown, _cbs?: unknown, _target?: unknown) => ({ data, emoChanged: false }))
const notifyError = vi.fn()
const mockDb: {
    translatorType: string
    translator: string
    translatorInputLanguage: string
    aiModel: string
    subModel?: string
    seperateModelsForAxModels?: boolean
    seperateModels?: { translate?: string }
    modelPresets?: ModelPreset[]
    deeplXOptions?: { url: string, token: string }
    noWaitForTranslate?: boolean
    useExperimentalGoogleTranslator?: boolean
    combineTranslation?: boolean
    characters: {
        chaId: string
        type: string
        translatorNote?: string
        chatPage: number
        chats: { id: string, modelBinding?: string, message: unknown[] }[]
    }[]
    translatorPrompt: string
    translatorPresets?: TranslatorPreset[]
    translatorPresetId?: number
} = {
    translatorType: 'llm',
    translator: 'ko',
    translatorInputLanguage: 'en',
    aiModel: 'gpt4',
    combineTranslation: false,
    characters: [],
    translatorPrompt: '',
}
const getCurrentCharacter = vi.fn()
vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => mockDb,
    getCurrentCharacter,
}))
const globalFetch = vi.fn()
const loadAsset = vi.fn()
vi.mock('../globalApi.svelte', () => ({ globalFetch, loadAsset }))
vi.mock('../characters', () => ({ createBlankChar: vi.fn(), getCharImage: vi.fn() }))
vi.mock('src/lang', () => ({ language: { errors: { httpError: 'HTTP Error: ' } } }))
vi.mock('../process/transformers', () => ({ runVITS: vi.fn() }))
vi.mock('../alert', () => ({ notifyError }))
vi.mock('../process/index.svelte', () => ({ doingChat: { subscribe: (fn: (v: boolean) => void) => { fn(false); return () => {} } } }))
const generatingChars = new Set<string>()
vi.mock('../process/generationState', async (orig) => ({
    ...(await orig<object>()),
    isCharacterGenerating: (id?: string) => !!id && generatingChars.has(id),
}))
vi.mock('../parser/parser.svelte', () => ({ applyMarkdownToNode: vi.fn(), risuChatParser: (t: string) => t }))
let selectedChar = 0
vi.mock('../stores.svelte', () => ({
    selectedCharID: { subscribe: (fn: (v: number) => void) => { fn(selectedChar); return () => {} } },
}))
vi.mock('../process/modules', () => ({ getModuleRegexScripts: () => [] }))
vi.mock('../process/scripts', () => ({ processScriptFull }))
vi.mock('../notificationSound', () => ({ playNotificationSound: vi.fn() }))

// A fresh module stands in for a reload: the persistent store survives it.
const load = async () => {
    vi.resetModules()
    return import('./translator')
}

describe('LLM translation cache', () => {
    beforeAll(async () => {
        // Keep the cold module transform outside the translation scenarios.
        await import('./translator')
    })

    beforeEach(() => {
        store.clear()
        requestChatData.mockReset()
        globalFetch.mockReset()
        processScriptFull.mockClear()
        notifyError.mockClear()
        generatingChars.clear()
        selectedChar = 0
        mockDb.translatorType = 'llm'
        mockDb.subModel = 'classic-translation'
        mockDb.seperateModelsForAxModels = false
        mockDb.seperateModels = {}
        mockDb.modelPresets = []
        mockDb.translatorPrompt = ''
        mockDb.translatorPresets = undefined
        mockDb.translatorPresetId = 0
        mockDb.useExperimentalGoogleTranslator = false
        mockDb.combineTranslation = false
        mockDb.characters = []
    })

    it('remembers an empty reply for the session only and never stores it', async () => {
        let t = await load()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '' })
        expect(await t.runTranslator('Hello there', false, 'ko', 'en')).toBe('')
        expect(store.size).toBe(0)
        expect(await t.getLLMCache('Hello there')).toBeNull()
        // Same text again in this session (a different runTranslator input, so its
        // own result list does not answer): no second request.
        expect(await t.runTranslator('Hello there\n', false, 'ko', 'en')).toBe('')
        expect(requestChatData).toHaveBeenCalledTimes(1)

        t = await load()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '안녕하세요' })
        expect(await t.runTranslator('Hello there', false, 'ko', 'en')).toBe('안녕하세요')
        expect(requestChatData).toHaveBeenCalledTimes(2)
        expect(await t.getLLMCache('Hello there')).toBe('안녕하세요')
    })

    it('keeps delayed translations and reverse lookups scoped to the requested language pair', async () => {
        mockDb.translatorType = 'google'
        mockDb.translator = 'ko'
        let resolveKorean!: (translation: string) => void
        const korean = new Promise<string>(resolve => { resolveKorean = resolve })
        const fetchTranslation = vi.fn(async (url: string) => ({
            json: async () => new URL(url).searchParams.get('tl') === 'ko' ? korean : 'Bonjour',
        }))
        vi.stubGlobal('fetch', fetchTranslation)

        try {
            const { translate } = await load()
            const first = translate('Hello', false)
            expect(fetchTranslation).toHaveBeenCalledTimes(1)
            mockDb.translator = 'fr'
            expect(await translate('Hello', false)).toBe('Bonjour')
            resolveKorean('Annyeong')
            expect(await first).toBe('Annyeong')
            expect(await translate('Hello', false)).toBe('Bonjour')
            expect(await translate('Bonjour', true)).toBe('Hello')
            mockDb.translator = 'ko'
            expect(await translate('Hello', false)).toBe('Annyeong')
            expect(fetchTranslation).toHaveBeenCalledTimes(2)
        } finally {
            mockDb.translator = 'ko'
            vi.unstubAllGlobals()
        }
    })

    it('reports reverse translation failures without hiding them behind the LLM fallback', async () => {
        const { translate } = await load()
        const context = { throwOnFailure: true }
        requestChatData.mockResolvedValueOnce({ type: 'fail', result: 'Model unavailable' })
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '   ' })
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'Same name' })

        await expect(translate('Same name', true, context)).rejects.toThrow('Model unavailable')
        await expect(translate('Same name', true, context)).rejects.toThrow('The translator returned no text')
        await expect(translate('Same name', true, context)).resolves.toBe('Same name')
        expect(requestChatData).toHaveBeenCalledTimes(3)
        expect(notifyError).not.toHaveBeenCalled()
    })

    it('allows manual HTML translation to retry after an empty LLM reply', async () => {
        const { translateHTML } = await load()
        const context = { throwOnFailure: true }
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '   ' })
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'Same name' })

        await expect(translateHTML('Same name', false, '', -1, false, context))
            .rejects.toThrow('The translator returned no text')
        await expect(translateHTML('Same name', false, '', -1, false, context)).resolves.toBe('Same name')
        expect(requestChatData).toHaveBeenCalledTimes(2)
    })

    it('retries an empty DeepLX translation and keeps the display fallback on HTTP errors', async () => {
        mockDb.translatorType = 'deeplX'
        mockDb.deeplXOptions = { url: 'https://translator.example', token: '' }
        mockDb.noWaitForTranslate = true
        globalFetch.mockClear()
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: '' } })
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'Recovered' } })
        globalFetch.mockResolvedValueOnce({ ok: false, data: 'Unavailable' })
        const { translate } = await load()

        await expect(translate('Source', true, { throwOnFailure: true })).rejects.toThrow('The translator returned no text')
        await expect(translate('Source', true, { throwOnFailure: true })).resolves.toBe('Recovered')
        await expect(translate('Other source', false)).resolves.toBe('Other source')
        expect(globalFetch).toHaveBeenCalledTimes(3)
        expect(notifyError).toHaveBeenCalledOnce()
    })

    it('looks up the same text again when the configured DeepLX endpoint changes', async () => {
        mockDb.translatorType = 'deeplX'
        mockDb.deeplXOptions = { url: 'https://first.example', token: '' }
        mockDb.noWaitForTranslate = true
        globalFetch.mockClear()
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'First result' } })
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'Second result' } })
        const { translate } = await load()

        expect(await translate('Original text', false)).toBe('First result')
        mockDb.deeplXOptions.url = 'https://second.example'
        expect(await translate('Original text', false)).toBe('Second result')
        expect(await translate('Original text', false)).toBe('Second result')
        expect(globalFetch.mock.calls.map(([url]) => url)).toEqual([
            'https://first.example/translate', 'https://second.example/translate',
        ])
    })

    it('keeps newlines, repeated blank lines, and media markers in multiline translation', async () => {
        mockDb.translatorType = 'deeplX'
        mockDb.deeplXOptions = { url: 'https://translator.example', token: '' }
        mockDb.noWaitForTranslate = true
        globalFetch.mockClear()
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'Translated first\nTranslated second' } })
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'Translated final' } })
        const { translate } = await load()
        const boundaries = ['', '', '{{img::sticker}}', '{{audio::voice}}', '  ']
        const source = ['First line', 'Second line', ...boundaries, 'Final line'].join('\r\n')

        expect(await translate(source, true, { throwOnFailure: true })).toBe(
            ['Translated first', 'Translated second', ...boundaries, 'Translated final'].join('\n'),
        )
        expect(globalFetch.mock.calls.map(([, options]) => options.body.text)).toEqual([
            'First line\nSecond line',
            'Final line',
        ])
    })

    it('sends the input language and output language in the right order for Google translation', async () => {
        mockDb.translatorType = 'google'
        mockDb.translator = 'ko'
        mockDb.translatorInputLanguage = 'fr'
        const fetchTranslation = vi.fn(async (_url: string) => ({
            json: async () => 'translated text',
        }))
        vi.stubGlobal('fetch', fetchTranslation)

        try {
            const { translate, runTranslator } = await load()
            await translate('forward draft', false)
            await translate('reverse draft', true)
            mockDb.translatorInputLanguage = 'auto'
            await translate('autodetected draft', false)
            await translate('reverse with automatic forward detection', true)
            await runTranslator('playground text', false, 'de', 'ja')

            expect(fetchTranslation.mock.calls.map(([url]) => {
                const params = new URL(url).searchParams
                return [params.get('sl'), params.get('tl')]
            })).toEqual([
                ['fr', 'ko'], ['ko', 'fr'], ['auto', 'ko'], ['ko', 'en'], ['ja', 'de'],
            ])
        } finally {
            mockDb.translatorInputLanguage = 'en'
            vi.unstubAllGlobals()
        }
    })

    it.each(['no separator', 'extra ■ separator ■ here ■'])(
        'completes combined DeepLX display translation when the batch returns %s',
        async (batchReply) => {
            mockDb.translatorType = 'deeplX'
            mockDb.deeplXOptions = { url: 'https://translator.example', token: '' }
            mockDb.noWaitForTranslate = true
            mockDb.combineTranslation = true
            globalFetch.mockClear()
            globalFetch.mockResolvedValueOnce({ ok: true, data: { data: batchReply } })
            for (const data of ['First translated', 'Second translated', 'Third translated']) {
                globalFetch.mockResolvedValueOnce({ ok: true, data: { data } })
            }
            const { translateHTML } = await load()
            const html = await translateHTML('<p>First<br>Second</p><p>Third</p>', false, '', -1)
            const paragraphs = new DOMParser().parseFromString(html, 'text/html').querySelectorAll('p')

            expect([...paragraphs].map(node => node.textContent)).toEqual(['First translatedSecond translated', 'Third translated'])
            expect(globalFetch.mock.calls.map(([, options]) => options.body.text)).toEqual([
                'First\n■\nSecond\n■\nThird', 'First', 'Second', 'Third',
            ])
            expect(processScriptFull).toHaveBeenCalledTimes(3)
        },
    )

    it('flushes DeepLX display batches with more than eleven text nodes', async () => {
        mockDb.translatorType = 'deeplX'
        mockDb.deeplXOptions = { url: 'https://translator.example', token: '' }
        mockDb.noWaitForTranslate = true
        globalFetch.mockClear()
        globalFetch.mockImplementationOnce(async (_url, options) => ({
            ok: true,
            data: { data: options.body.text.replaceAll('Source ', 'Translated ') },
        }))
        const { translateHTML } = await load()
        const numbers = Array.from({ length: 13 }, (_, index) => index)
        const html = await translateHTML(numbers.map(index => `<span>Source ${index} </span>`).join(''), false, '', -1)
        const spans = new DOMParser().parseFromString(html, 'text/html').querySelectorAll('span')
        expect([...spans].map(node => node.textContent)).toEqual(numbers.map(index => `Translated ${index} `))
        expect(globalFetch).toHaveBeenCalledOnce()
    })

    it('refreshes the non-LLM display cache only after a successful explicit retranslation', async () => {
        mockDb.translatorType = 'deeplX'
        mockDb.deeplXOptions = { url: 'https://translator.example', token: '' }
        mockDb.noWaitForTranslate = true
        globalFetch.mockClear()
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'First translation' } })
        globalFetch.mockResolvedValueOnce({ ok: true, data: { data: 'Revised translation' } })
        globalFetch.mockResolvedValueOnce({ ok: false, data: 'Unavailable' })
        const { translate, translateHTML } = await load()

        expect(await translateHTML('Summary source', false, '', -1)).toBe('First translation')
        expect(await translateHTML('Summary source', false, '', -1, true)).toBe('Revised translation')
        expect(await translateHTML('Summary source', false, '', -1)).toBe('Revised translation')
        expect(await translate('Revised translation', true)).toBe('Summary source')
        expect(await translateHTML('Summary source', false, '', -1, true)).toBe('Summary source')
        expect(await translateHTML('Summary source', false, '', -1)).toBe('Revised translation')
        expect(globalFetch).toHaveBeenCalledTimes(3)
    })

    it('keeps the last good Google translation when retranslation has no segments', async () => {
        mockDb.translatorType = 'google'
        mockDb.translatorInputLanguage = 'en'
        const fetchTranslation = vi.fn()
            .mockResolvedValueOnce({ ok: true, json: async () => 'Original translation' })
            .mockResolvedValueOnce({ ok: true, json: async () => [] })
        vi.stubGlobal('fetch', fetchTranslation)

        try {
            const { translateHTML } = await load()
            expect(await translateHTML('Summary source', false, '', -1)).toBe('Original translation')
            expect(await translateHTML('Summary source', false, '', -1, true)).toBe('Summary source')
            expect(await translateHTML('Summary source', false, '', -1)).toBe('Original translation')
            expect(fetchTranslation).toHaveBeenCalledTimes(2)
        } finally {
            vi.unstubAllGlobals()
        }
    })

    it('passes cancellation to Google fetch and lets the same text be translated again', async () => {
        mockDb.translatorType = 'google'
        const controller = new AbortController()
        const fetchTranslation = vi.fn(async (_url: string, _init: RequestInit) => ({
            json: async () => 'New translation',
        }))
        fetchTranslation.mockImplementationOnce((_url, init) => new Promise((_resolve, reject) => {
            init.signal?.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')), { once: true })
        }))
        vi.stubGlobal('fetch', fetchTranslation)

        try {
            const { translate } = await load()
            const pending = translate('Cancelled text', false, { signal: controller.signal })
            expect(fetchTranslation.mock.calls[0][1].signal).toBe(controller.signal)
            controller.abort()
            expect(await pending).toBe('Cancelled text')
            expect(await translate('Cancelled text', false)).toBe('New translation')
            expect(fetchTranslation).toHaveBeenCalledTimes(2)
            expect(notifyError).not.toHaveBeenCalled()
        } finally {
            vi.unstubAllGlobals()
        }
    })

    it('skips the Google fallback when the experimental request has been cancelled', async () => {
        mockDb.translatorType = 'google'
        mockDb.useExperimentalGoogleTranslator = true
        const controller = new AbortController()
        globalFetch.mockImplementationOnce(async (_url: string, arg: { abortSignal?: AbortSignal }) => {
            expect(arg.abortSignal).toBe(controller.signal)
            controller.abort()
            return { ok: false, data: 'aborted' }
        })
        const fetchFallback = vi.fn()
        vi.stubGlobal('fetch', fetchFallback)

        try {
            const { translate } = await load()
            expect(await translate('Cancelled text', false, { signal: controller.signal })).toBe('Cancelled text')
            expect(fetchFallback).not.toHaveBeenCalled()
            expect(notifyError).not.toHaveBeenCalled()
        } finally {
            vi.unstubAllGlobals()
        }
    })

    it('serves a stored translation without a request', async () => {
        const t = await load()
        await t.setLLMCache('Good night', '잘 자요')
        expect(await t.runTranslator('Good night', false, 'ko', 'en')).toBe('잘 자요')
        expect(requestChatData).not.toHaveBeenCalled()
    })

    it('retains the last saved translation after a manual write fails and persists a retry', async () => {
        const t = await load()
        await t.setLLMCache('Good night', '잘 자요')
        writePersistentJson.mockRejectedValueOnce(new Error('Storage unavailable'))

        await expect(t.setLLMCache('Good night', '안녕히 주무세요')).rejects.toThrow('Storage unavailable')
        expect(await t.getLLMCache('Good night')).toBe('잘 자요')

        await t.setLLMCache('Good night', '안녕히 주무세요')
        const reloaded = await load()
        expect(await reloaded.getLLMCache('Good night')).toBe('안녕히 주무세요')
    })

    it.each([
        ['subModel', 'changed-translation-model'],
        ['translator', 'ja'],
        ['translatorPresets', [{ name: 'QA', prompt: 'Use different wording', maxResponse: 1000 }]],
    ] as const)('saves to the scope at editor open even when %s changes before the source loads', async (setting, changedValue) => {
        const t = await load()
        const source = 'Edit this translation'
        await t.setLLMCache(source, 'Original translation')
        const originalValue = mockDb[setting]
        let finishSource!: (text: string) => void
        const opening = t.getLLMCacheForEdit(new Promise<string>(resolve => { finishSource = resolve }))
        try {
            Object.assign(mockDb, { [setting]: changedValue })
            await t.setLLMCache(source, 'Translation for new settings')
            finishSource(source)
            const entry = await opening
            expect(entry.data).toBe('Original translation')

            await t.saveLLMCacheEdit(entry.key, 'Edited original translation')
            expect(await t.getLLMCache(source)).toBe('Translation for new settings')
        } finally {
            Object.assign(mockDb, { [setting]: originalValue })
        }
        const reloaded = await load()
        expect(await reloaded.getLLMCache(source)).toBe('Edited original translation')
    })

    it('returns the saved manual edit when an earlier retranslation finishes', async () => {
        const t = await load()
        const text = 'Retranslate this message'
        await t.setLLMCache(text, 'Original translation')
        let finishRequest!: (x: { type: string; result: string }) => void
        const started = new Promise<void>(ready => {
            requestChatData.mockImplementationOnce(() => new Promise(resolve => {
                finishRequest = resolve
                ready()
            }))
        })
        const translating = t.translateHTML(text, false, '', -1, true)
        await started
        const edit = await t.getLLMCacheForEdit(text)
        await t.saveLLMCacheEdit(edit.key, 'User translation')
        finishRequest({ type: 'success', result: 'Delayed generated translation' })

        expect(await translating).toBe('User translation')
        expect(await t.getLLMCache(text)).toBe('User translation')
        const reloaded = await load()
        expect(await reloaded.getLLMCache(text)).toBe('User translation')
    })

    it.each([false, true])('keeps an edit from another browser with a versioned %s pre-existing entry', async existing => {
        const text = 'Retranslate this message'
        const t = await load()
        if (existing) await t.setLLMCache(text, 'Original translation')
        const getVersion = (key: string) => (store.get(key) as { revision: string } | undefined)?.revision ?? 'missing'
        getPersistentItemVersion.mockImplementationOnce(async key => getVersion(key))
        writePersistentJsonIfVersion.mockImplementationOnce(async (key, value, version) => {
            if (getVersion(key) !== version) return false
            store.set(key, value)
            return true
        })
        let finishRequest!: (response: { type: string; result: string }) => void
        const started = new Promise<void>(ready => {
            requestChatData.mockImplementationOnce(() => new Promise(resolve => {
                finishRequest = resolve
                ready()
            }))
        })
        const translating = t.translateHTML(text, false, '', -1, true)
        await started
        try {
            const anotherBrowser = await load()
            await anotherBrowser.setLLMCache(text, existing ? 'Original translation' : 'New edit')
        } finally {
            finishRequest({ type: 'success', result: 'Delayed translation' })
        }
        const expected = existing ? 'Original translation' : 'New edit'
        expect(await translating).toBe(expected)
        expect(await t.getLLMCache(text)).toBe(expected)
        const reloaded = await load()
        expect(await reloaded.getLLMCache(text)).toBe(expected)
    })

    it('writes the edit after an already-started generated cache write', async () => {
        const t = await load()
        const text = 'Retranslate this message'
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'Generated translation' })
        let finishWrite!: () => void
        const started = new Promise<void>(ready => {
            writePersistentJson.mockImplementationOnce(async (key, value) => {
                await new Promise<void>(resolve => {
                    finishWrite = resolve
                    ready()
                })
                store.set(key, value)
            })
        })
        expect(await t.translateHTML(text, false, '', -1, true)).toBe('Generated translation')
        await started
        const edit = await t.getLLMCacheForEdit(text)
        const writesAtStart = writePersistentJson.mock.calls.length
        const save = t.saveLLMCacheEdit(edit.key, 'User translation')
        try {
            await new Promise(resolve => setTimeout(resolve, 0))
            expect(writePersistentJson).toHaveBeenCalledTimes(writesAtStart)
        } finally {
            finishWrite()
            await save
        }

        const reloaded = await load()
        expect(await reloaded.getLLMCache(text)).toBe('User translation')
    })

    it('retains a saved edit when an older storage read completes', async () => {
        const text = 'Read this translation'
        const t = await load()
        await t.setLLMCache(text, 'Original translation')
        const reloaded = await load()
        let finishRead!: () => void
        const started = new Promise<void>(ready => {
            readPersistentJson.mockImplementationOnce(async key => {
                const original = store.get(key)
                await new Promise<void>(resolve => {
                    finishRead = resolve
                    ready()
                })
                return original
            })
        })
        const reading = reloaded.getLLMCache(text)
        await started
        try {
            await reloaded.setLLMCache(text, 'User translation')
        } finally {
            finishRead()
        }
        expect(await reading).toBe('User translation')
        expect(await reloaded.getLLMCache(text)).toBe('User translation')
    })

    it('keeps displaying a successful translation if its cache write fails', async () => {
        const t = await load()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'Generated translation' })
        writePersistentJson.mockRejectedValueOnce(new Error('Storage unavailable'))
        const warning = vi.spyOn(console, 'warn').mockImplementation(() => {})
        try {
            expect(await t.translateHTML('Hello', false, '', -1, true)).toBe('Generated translation')
            await vi.waitFor(() => expect(warning).toHaveBeenCalledWith('Could not persist generated translation', expect.any(Error)))
            expect(await t.getLLMCache('Hello')).toBe('Generated translation')
            const reloaded = await load()
            expect(await reloaded.getLLMCache('Hello')).toBeNull()
        } finally {
            warning.mockRestore()
        }
    })

    it.each(['clear', 'import', 'legacy import'] as const)('honors a cache %s while an older translation is running', async action => {
        const t = await load()
        const text = 'Translate this message'
        if (action !== 'legacy import') await t.setLLMCache(text, 'Original translation')
        const entry = await t.getLLMCacheForEdit(text)
        const importKey = action === 'legacy import' ? text : entry.key
        let finishRequest!: (x: { type: string; result: string }) => void
        const started = new Promise<void>(ready => {
            requestChatData.mockImplementationOnce(() => new Promise(resolve => {
                finishRequest = resolve
                ready()
            }))
        })
        const translating = t.translateHTML(text, false, '', -1, true)
        await started
        try {
            if (action === 'clear') await t.clearLLMCache()
            else expect(await t.importLLMCacheFromJSON({ [importKey]: 'Imported translation' })).toEqual({ count: 1, failed: 0 })
        } finally {
            finishRequest({ type: 'success', result: 'Late translation' })
        }
        expect(await translating).toBe(action === 'clear' ? 'Late translation' : 'Imported translation')
        const expected = action === 'clear' ? null : 'Imported translation'
        expect(await t.getLLMCache(text)).toBe(expected)
        const reloaded = await load()
        expect(await reloaded.getLLMCache(text)).toBe(expected)
    })

    it('deletes writes already sent to storage and preserves edits saved after the clear starts', async () => {
        const t = await load()
        const text = 'Translate this message'
        let finishWrite!: () => void
        const started = new Promise<void>(ready => {
            writePersistentJson.mockImplementationOnce(async (key, value) => {
                ready()
                await new Promise<void>(resolve => { finishWrite = resolve })
                store.set(key, value)
            })
        })
        const oldWrite = t.setLLMCache(text, 'Before clear')
        await started
        const clearCount = clearPersistentPrefix.mock.calls.length
        const clear = t.clearLLMCache()
        const newWrite = t.setLLMCache(text, 'After clear started')
        try {
            expect(clearPersistentPrefix).toHaveBeenCalledTimes(clearCount)
        } finally {
            finishWrite()
            await Promise.all([oldWrite, clear, newWrite])
        }
        const reloaded = await load()
        expect(await reloaded.getLLMCache(text)).toBe('After clear started')
    })

    it('does not restore a cache entry from a storage read started before a clear', async () => {
        const text = 'Translate this message'
        const t = await load()
        await t.setLLMCache(text, 'Stored translation')
        const reloaded = await load()
        let finishRead!: () => void
        const started = new Promise<void>(ready => {
            readPersistentJson.mockImplementationOnce(async key => {
                const previous = store.get(key)
                ready()
                await new Promise<void>(resolve => { finishRead = resolve })
                return previous
            })
        })
        const reading = reloaded.getLLMCache(text)
        await started
        try {
            await reloaded.clearLLMCache()
        } finally {
            finishRead()
        }
        expect(await reading).toBeNull()
        expect(await reloaded.getLLMCache(text)).toBeNull()
    })

    it('does not resume a partially written import after a clear', async () => {
        const t = await load()
        let finishWrite!: () => void
        const started = new Promise<void>(ready => {
            writePersistentJson.mockImplementationOnce(async (key, value) => {
                ready()
                await new Promise<void>(resolve => { finishWrite = resolve })
                store.set(key, value)
            })
        })
        const importing = t.importLLMCacheFromJSON({ first: 'First translation', second: 'Second translation' })
        await started
        const clear = t.clearLLMCache()
        finishWrite()
        expect(await importing).toEqual({ count: 0, failed: 2 })
        await clear
        expect(await t.exportLLMCacheAsJSON()).toEqual({})
    })

    it('keeps the cached translation when a regenerate comes back empty', async () => {
        const t = await load()
        await t.setLLMCache('Morning', '좋은 아침')
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '' })
        expect(await t.translateHTML('Morning', false, '', -1, true)).toBe('')
        // The next view, the edit dialog and a reload all still see the old one.
        expect(await t.translateHTML('Morning', false, '', -1)).toBe('좋은 아침')
        expect(await t.getLLMCache('Morning')).toBe('좋은 아침')
        const reloaded = await load()
        expect(await reloaded.getLLMCache('Morning')).toBe('좋은 아침')
        expect(requestChatData).toHaveBeenCalledTimes(1)
    })

    it('separates translations by the editable wire model within the same preset', async () => {
        const preset: ModelPreset = {
            id: 'translation-preset',
            name: 'Translation preset',
            createdAt: 0,
            updatedAt: 1,
            userValues: { modelId: 'first-model' },
            profileSnapshot: {
                profileId: 'translation-profile',
                profileVersion: 1,
                providerBaseId: 'qa-provider',
                providerBaseVersion: 1,
                adapterKind: 'openai-compatible',
                auth: { kind: 'none' },
                endpoint: { kind: 'static', url: 'https://example.invalid/v1/chat/completions' },
                modelId: 'first-model',
                schema: [{ key: 'modelId', type: 'string', label: 'Model' }],
                uiSchema: { groups: [], fields: [] },
                defaults: {},
            },
        }
        mockDb.modelPresets = [preset]
        const chat = { id: 'chat-a', message: [], useModelPreset: true, modelBinding: { sub: preset.id } }
        const char = { chaId: 'char-a', type: 'character', chatPage: 0, chats: [chat] }
        const context = { char, chat } as any
        const text = 'Same line'
        const { runTranslator, getLLMCache } = await load()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'First translation' })
        expect(await runTranslator(text, false, 'ko', 'en', context)).toBe('First translation')

        preset.userValues.modelId = 'second-model'
        expect(await getLLMCache(text, false, context)).toBeNull()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'Second translation' })
        expect(await runTranslator(text, false, 'ko', 'en', context)).toBe('Second translation')
        expect(await getLLMCache(text, false, context)).toBe('Second translation')

        preset.userValues.modelId = 'first-model'
        expect(await runTranslator(text, false, 'ko', 'en', context)).toBe('First translation')
        expect(requestChatData).toHaveBeenCalledTimes(2)
    })

    it('keeps a late classic response out of the cache for the newly selected auxiliary model', async () => {
        mockDb.seperateModels = { translate: 'separate-translation' }
        const { runTranslator } = await load()
        let resolveOld!: (response: { type: 'success'; result: string }) => void
        requestChatData.mockImplementationOnce(() => new Promise(resolve => { resolveOld = resolve }))
        const pending = runTranslator('Same line', false, 'ko', 'en')
        await vi.waitFor(() => expect(requestChatData).toHaveBeenCalledOnce())

        mockDb.seperateModelsForAxModels = true
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'New auxiliary translation' })
        expect(await runTranslator('Same line', false, 'ko', 'en')).toBe('New auxiliary translation')
        resolveOld({ type: 'success', result: 'Late old translation' })
        expect(await pending).toBe('Late old translation')
        expect(await runTranslator('Same line', false, 'ko', 'en')).toBe('New auxiliary translation')
        expect(requestChatData).toHaveBeenCalledTimes(2)
    })

    it('serves a translation imported after an empty reply', async () => {
        const t = await load()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '' })
        expect(await t.translateHTML('Evening', false, '', -1)).toBe('')
        await t.importLLMCacheFromJSON({ Evening: '좋은 저녁' })
        expect(await t.translateHTML('Evening', false, '', -1)).toBe('좋은 저녁')
        expect(requestChatData).toHaveBeenCalledTimes(1)
    })

    it('skips an empty entry stored by an older version', async () => {
        store.set('cache/llm-translate/Old blank', { key: 'Old blank', value: '' })
        const t = await load()
        expect(await t.getLLMCache('Old blank')).toBeNull()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: '예전 빈칸' })
        expect(await t.runTranslator('Old blank', false, 'ko', 'en')).toBe('예전 빈칸')
        expect(requestChatData).toHaveBeenCalledTimes(1)
    })

    it('serves legacy raw-text entries after upgrade and lets scoped edits override only that character', async () => {
        const charA = { chaId: 'char-a', type: 'character', translatorNote: 'note A', chatPage: 0, chats: [{ id: 'chat-a', message: [] }] }
        const charB = { chaId: 'char-b', type: 'character', translatorNote: 'note B', chatPage: 0, chats: [{ id: 'chat-b', message: [] }] }
        mockDb.characters = [charA, charB]
        store.set('cache/llm-translate/Legacy greeting', { key: 'Legacy greeting', value: '예전 인사' })
        const t = await load()

        // Both characters read legacy raw entries transparently via getLLMCache and translateHTML.
        expect(await t.getLLMCache('Legacy greeting')).toBe('예전 인사')
        expect(await t.translateHTML('Legacy greeting', false, '', -1, false, { char: charA as any, chat: charA.chats[0] as any })).toBe('예전 인사')

        // Hand-editing for charA writes under charA's scoped key without changing charB's fallback.
        selectedChar = 0
        const edit = await t.getLLMCacheForEdit('Legacy greeting')
        expect(edit.data).toBe('예전 인사')
        await t.saveLLMCacheEdit(edit.key, '수정된 A 인사')
        expect(await t.getLLMCache('Legacy greeting')).toBe('수정된 A 인사')
        expect(await t.translateHTML('Legacy greeting', false, '', -1, false, { char: charA as any, chat: charA.chats[0] as any })).toBe('수정된 A 인사')

        selectedChar = 1
        expect(await t.getLLMCache('Legacy greeting')).toBe('예전 인사')
        expect(await t.translateHTML('Legacy greeting', false, '', -1, false, { char: charB as any, chat: charB.chats[0] as any })).toBe('예전 인사')
        expect(requestChatData).not.toHaveBeenCalled()
    })

    it('reads compound keys returned by searchLLMCache directly via resolved lookup', async () => {
        const charA = { chaId: 'char-a', type: 'character', chatPage: 0, chats: [{ id: 'chat-a', message: [] }] }
        mockDb.characters = [charA]
        const t = await load()
        await t.setLLMCache('Searchable line', '검색된 번역')

        const matches = await t.searchLLMCache('Searchable line')
        expect(matches).toHaveLength(1)
        expect(matches[0].key).not.toBe('Searchable line')
        expect(await t.getLLMCache(matches[0].key, true)).toBe('검색된 번역')
    })

    it('uses explicit char/chat context for translatorNote and busy checks even while selected char B generates', async () => {
        const charA = { chaId: 'char-a', type: 'character', translatorNote: 'Use formal A tone', chatPage: 0, chats: [{ id: 'chat-a', message: [] }] }
        const charB = { chaId: 'char-b', type: 'character', translatorNote: 'Use casual B tone', chatPage: 0, chats: [{ id: 'chat-b', message: [] }] }
        mockDb.characters = [charA, charB]
        selectedChar = 1
        generatingChars.add('char-b')

        const t = await load()
        requestChatData.mockResolvedValueOnce({ type: 'success', result: 'A 번역 결과' })
        const out = await t.translateHTML('Hello A', false, '', -1, false, { char: charA as any, chat: charA.chats[0] as any })
        expect(out).toBe('A 번역 결과')
        expect(requestChatData).toHaveBeenCalledTimes(1)
        const reqArg = requestChatData.mock.calls[0][0] as { currentChar?: { chaId?: string }, currentChat?: { id?: string } }
        expect(reqArg.currentChar?.chaId).toBe('char-a')
        expect(reqArg.currentChat?.id).toBe('chat-a')
    })

    it('passes captured char and chat to editdisplay processScriptFull during combined paragraph translation', async () => {
        const charA = { chaId: 'char-a', type: 'character', chatPage: 0, chats: [{ id: 'chat-a', message: [] }] }
        const charB = { chaId: 'char-b', type: 'character', chatPage: 0, chats: [{ id: 'chat-b', message: [] }] }
        mockDb.characters = [charA, charB]
        mockDb.translatorType = 'google'
        mockDb.combineTranslation = true
        selectedChar = 1

        vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify([[['안녕', 'Hello', null, null], ['세계', 'World', null, null]]]), { status: 200 })))
        try {
            const t = await load()
            await t.translateHTML('<p>Hello<br>World</p>', false, '', -1, false, { char: charA as any, chat: charA.chats[0] as any })
            expect(processScriptFull).toHaveBeenCalled()
            for (const call of processScriptFull.mock.calls) {
                expect((call[0] as { chaId?: string }).chaId).toBe('char-a')
                expect((call[5] as { chat?: { id?: string } })?.chat?.id).toBe('chat-a')
            }
        } finally {
            vi.unstubAllGlobals()
        }
    })

    it('forwards abort signal through translateVox -> translateLLM and skips error/cache on abort', async () => {
        const charA = { chaId: 'char-a', type: 'character', chatPage: 0, chats: [{ id: 'chat-a', message: [] }] }
        mockDb.characters = [charA]
        const controller = new AbortController()
        const t = await load()

        requestChatData.mockImplementationOnce(async (_arg, _mode, sig) => {
            expect(sig).toBe(controller.signal)
            controller.abort()
            return { type: 'fail', result: 'aborted' }
        })
        const out = await t.translateVox('Hello', { char: charA as any, chat: charA.chats[0] as any, signal: controller.signal })
        expect(out).toBe('Hello')
        expect(notifyError).not.toHaveBeenCalled()
        expect(await t.translateHTML('Hello', false, '', -1, false, { char: charA as any, chat: charA.chats[0] as any })).toBe('')
        expect(requestChatData).toHaveBeenCalledTimes(2)
    })

    it('sayTTS forwards abortSignal to globalFetch and aborts before decoding or playing audio', async () => {
        const decodeAudioData = vi.fn()
        const createBufferSource = vi.fn()
        const closeAudioContext = vi.fn(async () => {})
        vi.stubGlobal('AudioContext', class {
            destination = {}
            decodeAudioData = decodeAudioData
            createBufferSource = createBufferSource
            close = closeAudioContext
        })
        try {
            globalFetch.mockReset()
            const { sayTTS } = await import('../process/tts')
            const char = { chaId: 'char-tts', type: 'character', ttsMode: 'openai', oaiVoice: 'alloy', chatPage: 0, chats: [{ id: 'c1', message: [] }] }

            // Case 1: aborted during globalFetch (even if data came back aborted).
            const ctrl1 = new AbortController()
            globalFetch.mockImplementationOnce(async (_url: string, arg: { abortSignal?: AbortSignal }) => {
                expect(arg.abortSignal).toBe(ctrl1.signal)
                ctrl1.abort()
                return { ok: false, data: 'aborted', headers: {}, status: 400 }
            })
            await sayTTS(char as any, 'Hello TTS', char.chats[0] as any, undefined, ctrl1.signal)
            expect(decodeAudioData).not.toHaveBeenCalled()
            expect(notifyError).not.toHaveBeenCalled()

            // Case 2: aborted while decodeAudioData is resolving.
            const ctrl2 = new AbortController()
            globalFetch.mockImplementationOnce(async (_url: string, arg: { abortSignal?: AbortSignal }) => {
                expect(arg.abortSignal).toBe(ctrl2.signal)
                return { ok: true, data: new Uint8Array([1, 2, 3]), headers: {}, status: 200 }
            })
            decodeAudioData.mockImplementationOnce(async () => {
                ctrl2.abort()
                return {}
            })
            await sayTTS(char as any, 'Second TTS', char.chats[0] as any, undefined, ctrl2.signal)
            expect(decodeAudioData).toHaveBeenCalledTimes(1)
            expect(closeAudioContext).toHaveBeenCalledTimes(1)
            expect(createBufferSource).not.toHaveBeenCalled()
            expect(notifyError).not.toHaveBeenCalled()
        } finally {
            vi.unstubAllGlobals()
        }
    })
})
