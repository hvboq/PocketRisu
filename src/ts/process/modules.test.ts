import { beforeEach, describe, expect, it, vi } from 'vitest'
import { get, writable } from 'svelte/store'

const mockState = vi.hoisted(() => ({
    db: {} as any,
    char: undefined as any,
    chat: undefined as any,
    persona: null as any,
}))

vi.mock('src/lang', () => ({
    language: {
        errors: { noData: 'noData' },
        successApplyModule: 'ok',
        successImport: 'imported',
    },
}))

vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => mockState.db,
    getCurrentCharacter: () => mockState.char,
    getCurrentChat: () => mockState.chat,
    setCurrentCharacter: vi.fn(),
    setDatabase: vi.fn(),
}))

vi.mock('../stores.svelte', () => ({
    DBState: mockState,
    selIdState: { selId: -1 },
    selectedCharID: writable(-1),
    CharEmotion: writable({}),
    ReloadGUIPointer: writable(0),
    ReloadChatPointer: writable({}),
    CurrentTriggerIdStore: writable(null),
    HideIconStore: writable(false),
    moduleBackgroundEmbedding: writable(''),
}))

vi.mock('../globalApi.svelte', () => ({
    AppendableBuffer: class {},
    downloadFile: vi.fn(),
    forageStorage: {},
    loadAssetManifestItems: vi.fn(),
    LocalWriter: class {},
    readImage: vi.fn(),
    saveAsset: vi.fn(),
    VirtualWriter: class {},
}))

vi.mock('../alert', () => ({
    alertClear: vi.fn(),
    alertConfirm: vi.fn(),
    alertError: vi.fn(),
    alertModuleSelect: vi.fn(),
    alertNormal: vi.fn(),
    alertStore: writable({}),
    alertWait: vi.fn(),
    notifySuccess: vi.fn(),
}))

vi.mock('../util', () => ({
    checkPersonaBinded: () => mockState.persona,
    selectSingleFile: vi.fn(),
    sleep: vi.fn(),
}))

vi.mock('../parser/chatVar.svelte', () => ({
    getActiveParserContext: () => null,
}))

vi.mock('../media', () => ({
    compressImage: vi.fn(),
}))

vi.mock('./lorebook.svelte', () => ({
    convertExternalLorebook: vi.fn(),
}))

import { alertError, notifySuccess } from '../alert'
import { HideIconStore } from '../stores.svelte'
import { selectSingleFile } from '../util'
import { getModules, importModule, moduleUpdate, refreshModules, type RisuModule } from './modules'

it('rejects an invalid legacy module without changing the database or reporting success', async () => {
    const existing: RisuModule = { id: 'm1', name: 'M1', description: '' }
    mockState.db = { modules: [existing], enabledModules: ['m1'] }
    vi.mocked(selectSingleFile).mockResolvedValueOnce({ name: 'broken.risum', data: new Uint8Array([0, 0]) })

    await importModule()

    expect(alertError).toHaveBeenCalledWith('noData')
    expect(notifySuccess).not.toHaveBeenCalled()
    expect(mockState.db.modules).toEqual([existing])
    expect(getModules()).toEqual([existing])
})

describe('modules pre-boot guards and cache invalidation', () => {
    beforeEach(() => {
        mockState.db = {}
        mockState.char = undefined
        mockState.chat = undefined
        mockState.persona = null
        HideIconStore.set(true)
        refreshModules()
    })

    it('does not throw in getModules() or moduleUpdate() when db is uninitialized ({})', () => {
        expect(() => getModules()).not.toThrow()
        expect(getModules()).toEqual([])

        expect(() => moduleUpdate()).not.toThrow()
        expect(get(HideIconStore)).toBe(false)
    })

    it('invalidates cached modules when db.modules transitions from undefined to an array', () => {
        mockState.db = {
            enabledModules: ['m1'],
            modules: undefined,
        }
        expect(getModules()).toEqual([])

        const mod1: RisuModule = { id: 'm1', name: 'M1', description: '' }
        mockState.db.modules = [mod1]
        expect(getModules()).toEqual([mod1])
    })

    it('recomputes after refreshModules() even when db.modules is mutated in place', () => {
        const mod1: RisuModule = { id: 'm1', name: 'M1', description: '' }
        const mod2: RisuModule = { id: 'm2', name: 'M2', description: '' }
        const sharedModules: RisuModule[] = [mod1]

        mockState.db = {
            enabledModules: ['m1', 'm2'],
            modules: sharedModules,
        }
        expect(getModules()).toEqual([mod1])

        sharedModules.push(mod2)
        expect(getModules()).toEqual([mod1])

        refreshModules()
        expect(getModules()).toEqual([mod1, mod2])
    })
})
