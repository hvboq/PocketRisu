import { describe, it, expect, vi, beforeEach } from 'vitest'
import * as fflate from 'fflate'

let db = { characters: [] as any[], personas: [] as any[] }
const alertError = vi.fn()
const notifySuccess = vi.fn()
const importCharacterProcess = vi.fn()
const selectSingleFile = vi.fn()
const listInlayKeys = vi.fn()
const setInlayAsset = vi.fn()
const trackCharacterForSave = vi.fn()
const flushSaves = vi.fn()
const notifyWarning = vi.fn()
const saveImage = vi.fn()
const getInlayAsset = vi.fn()
const abortWrite = vi.fn()
const fetchChatFromServer = vi.fn()
const writeZip = vi.fn()
const endZip = vi.fn()
let packageZip: Uint8Array

vi.mock('fflate', async (orig) => {
    const actual = await orig<typeof import('fflate')>()
    return {
        ...actual,
        unzip: (data: Uint8Array, cb: (err: unknown, out?: fflate.Unzipped) => void) => {
            try { cb(null, actual.unzipSync(data)) } catch (err) { cb(err) }
        },
    }
})
vi.mock('./util', () => ({ selectSingleFile: () => selectSingleFile() }))
vi.mock('./alert', () => ({
    alertConfirm: async () => true,
    alertError: (e: unknown) => alertError(e),
    alertStore: { set: () => {} },
    alertWait: () => {},
    notifySuccess: (m: string) => notifySuccess(m),
    notifyWarning: (m: string) => notifyWarning(m),
}))
vi.mock('./characterCards', () => ({
    exportCharacterCard: vi.fn(),
    importCharacterProcess: (arg: unknown) => importCharacterProcess(arg),
}))
vi.mock('./globalApi.svelte', () => ({
    LocalWriter: class {
        async init() {}
        async abort() { abortWrite() }
    },
    AppendableBuffer: class {},
    VirtualWriter: class { buf = { buffer: new Uint8Array([1, 2, 3]) } },
    readImage: vi.fn(),
    checkCharOrder: () => {},
    trackCharacterForSave: (id: string) => trackCharacterForSave(id),
    flushSaves: (options: unknown) => flushSaves(options),
}))
vi.mock('src/lang', () => ({
    language: new Proxy({}, {
        get: (_t, key) => key === 'characterPackageInlayReadFailed' ? 'Could not read attachment {id}.' : String(key),
    }),
}))
vi.mock('./storage/database.svelte', () => ({
    getDatabase: () => db,
    setDatabase: (next: typeof db) => { db = next },
    saveImage: (data: Uint8Array) => saveImage(data),
    normalizeChat: (chat: unknown) => chat,
}))
vi.mock('./storage/chatStorage', () => ({ fetchChatFromServer: (...args: unknown[]) => fetchChatFromServer(...args) }))
vi.mock('./characters', () => ({ createBlankChar: () => ({ name: '', chaId: 'blank', chats: [] }) }))
vi.mock('./process/processzip', () => ({
    CharXWriter: class {
        async write(...args: unknown[]) { writeZip(...args) }
        async end() { endZip() }
    },
}))
vi.mock('./process/files/inlays', () => ({
    getInlayAsset: (id: string) => getInlayAsset(id), setInlayAsset: (...args: unknown[]) => setInlayAsset(...args),
    getInlayInfosBatch: async () => ({}), listInlayKeys: () => listInlayKeys(), reencodeImage: async (data: Uint8Array) => data,
}))
vi.mock('./process/files/inlayMeta', () => ({ getInlayMeta: vi.fn() }))
vi.mock('./pngChunk', () => ({
    PngChunk: {
        async *readGenerator(pngBytes: Uint8Array) {
            if (pngBytes.length) yield { key: 'persona', value: Buffer.from(pngBytes).toString('base64') }
        },
    },
}))

const { exportCharacterPackage, importCharacterPackage, importPackageToCharacter } = await import('./characterPackage')

const json = (value: unknown) => new TextEncoder().encode(JSON.stringify(value))

function addPackageInlays() {
    const contents = fflate.unzipSync(packageZip)
    const manifest = JSON.parse(new TextDecoder().decode(contents['manifest.json']))
    const files = ['inlay/shared.png', 'inlay/new.png', 'inlay/new.webp']
    contents['manifest.json'] = json({ ...manifest, inlays: { count: files.length, files, metaFile: 'inlay/meta.json' } })
    contents['inlay/meta.json'] = json({ new: { createdAt: 1, updatedAt: 2, name: 'New', ext: 'png', type: 'image', chatId: 'source-chat' } })
    for (const file of files) contents[file] = new Uint8Array([1, 2, 3])
    packageZip = fflate.zipSync(contents)
}

function addPackagePersonas(...portraitSettings: (boolean | undefined)[]) {
    const contents = fflate.unzipSync(packageZip)
    const manifest = JSON.parse(new TextDecoder().decode(contents['manifest.json']))
    const personas = portraitSettings.map((largePortrait, index) => {
        const file = 'persona/portrait-' + index + '.png'
        const name = 'Portrait persona ' + index
        contents[file] = json({ name, personaPrompt: 'Persona prompt' })
        return { file, name, originalId: 'source-persona-' + index, largePortrait }
    })
    contents['manifest.json'] = json({ ...manifest, personas })
    contents['chats.json'] = json({
        type: 'risuAllChats', ver: 2, data: [{ id: 'source-chat', name: 'Package chat', bindedPersona: 'source-persona-0', message: [] }],
    })
    packageZip = fflate.zipSync(contents)
}

describe('exportCharacterPackage', () => {
    beforeEach(() => {
        vi.clearAllMocks()
        fetchChatFromServer.mockReset()
    })

    it.each([undefined, 'includeChats', 'includeInlays', 'includePersona'] as const)(
        'only loads chat bodies for the selected sections (%s)', async (chatSection) => {
            db.characters = [{
                name: 'Exported', chaId: 'exported', image: 'assets/icon.png',
                chats: [{ id: 'unavailable', name: 'Unavailable', message: [], _placeholder: true }],
            }]
            const unavailable = new Error('Chat body unavailable')
            fetchChatFromServer.mockRejectedValue(unavailable)

            await exportCharacterPackage(0, {
                includeCharacter: true,
                includeChats: chatSection === 'includeChats',
                includeInlays: chatSection === 'includeInlays',
                includePersona: chatSection === 'includePersona',
            })

            if (chatSection) {
                expect(fetchChatFromServer).toHaveBeenCalledWith('exported', 0, 'unavailable')
                expect(alertError).toHaveBeenCalledWith(unavailable)
                expect(endZip).not.toHaveBeenCalled()
                return
            }
            expect(fetchChatFromServer).not.toHaveBeenCalled()
            expect(writeZip.mock.calls.map(([path]) => path)).toEqual(['character/Exported.charx', 'manifest.json'])
            expect(endZip).toHaveBeenCalledOnce()
            expect(notifySuccess).toHaveBeenCalledOnce()
        }
    )
    it.each([null, { ext: 'png', data: '' }])('aborts a partially written package when an included attachment is unavailable (%s)', async (asset) => {
        getInlayAsset.mockResolvedValueOnce({ ext: 'png', data: 'data:image/png;base64,YQ==' }).mockResolvedValueOnce(asset)
        db.characters = [{
            name: 'Exported',
            chaId: 'exported',
            chats: [{ message: [{ role: 'user', data: '{{inlay::saved-image}} {{inlay::missing-image}}' }] }],
        }]

        await exportCharacterPackage(0, { includeCharacter: false, includeChats: true, includePersona: false, includeInlays: true })

        expect(writeZip.mock.calls.map(([path]) => path)).toEqual(['chats/chats.json', 'inlays/saved-image.png'])
        expect(abortWrite).toHaveBeenCalledOnce()
        expect(endZip).not.toHaveBeenCalled()
        expect(notifySuccess).not.toHaveBeenCalled()
        expect(alertError).toHaveBeenCalledWith(new Error('Could not read attachment missing-image.'))
    })
})

describe('importCharacterPackage', () => {
    beforeEach(() => {
        alertError.mockClear()
        importCharacterProcess.mockReset()
        selectSingleFile.mockReset().mockImplementation(async () => ({ name: 'package.zip', data: packageZip }))
        trackCharacterForSave.mockReset()
        flushSaves.mockReset().mockResolvedValue(true)
        notifyWarning.mockClear()
        listInlayKeys.mockReset()
        saveImage.mockReset().mockResolvedValue('assets/imported-persona.png')
        setInlayAsset.mockReset()
        setInlayAsset.mockResolvedValue(true)
        notifySuccess.mockClear()
        db.personas = []
        db.characters = [{
            name: 'Existing',
            chaId: 'existing',
            chatPage: 0,
            chats: [{ name: 'My chat', message: [{ role: 'user', data: 'mine' }] }],
        }]
        packageZip = fflate.zipSync({
            'manifest.json': json({
                type: 'risuCharacterPackage',
                version: 1,
                createdAt: '',
                character: { name: 'Packaged', file: 'character/packaged.charx' },
                chats: { count: 1, file: 'chats.json' },
            }),
            'character/packaged.charx': new Uint8Array([1, 2, 3]),
            'chats.json': json({ type: 'risuAllChats', ver: 2, data: [{ id: 'source-chat', name: 'Package chat', message: [] }] }),
        })
    })

    it.each([
        ['new character', importCharacterPackage, 'packaged'],
        ['existing character', () => importPackageToCharacter(0), 'existing'],
    ] as const)('waits for save confirmation before reporting a package import (%s)', async (_, loadPackage, targetId) => {
        importCharacterProcess.mockResolvedValueOnce({ name: 'Packaged', chaId: 'packaged', chats: [] })
        let confirmSave!: (saved: boolean) => void
        flushSaves.mockReturnValueOnce(new Promise<boolean>(resolve => { confirmSave = resolve }))
        const importing = loadPackage()

        try {
            await vi.waitFor(() => expect(flushSaves).toHaveBeenCalledOnce(), { timeout: 300 })
            expect(trackCharacterForSave).toHaveBeenCalledExactlyOnceWith(targetId)
            expect(notifySuccess).not.toHaveBeenCalled()
        } finally {
            confirmSave(true)
            await importing
        }
        expect(notifySuccess).toHaveBeenCalledExactlyOnceWith('characterPackageImportSuccess')
    })

    it('confirms a persona-only import without marking any chat body dirty', async () => {
        addPackagePersonas(true)
        const contents = fflate.unzipSync(packageZip)
        const manifest = JSON.parse(new TextDecoder().decode(contents['manifest.json']))
        delete manifest.chats
        contents['manifest.json'] = json(manifest)
        delete contents['chats.json']
        packageZip = fflate.zipSync(contents)

        await importPackageToCharacter(0)

        expect(db.personas).toHaveLength(1)
        expect(db.characters[0].chats).toHaveLength(1)
        expect(trackCharacterForSave).not.toHaveBeenCalled()
        expect(flushSaves).toHaveBeenCalledOnce()
        expect(notifySuccess).toHaveBeenCalledOnce()
    })

    it('keeps added package chats available when the save is unconfirmed', async () => {
        flushSaves.mockResolvedValueOnce(false)

        await importPackageToCharacter(0)

        expect(db.characters[0].chats.map((chat: { name: string }) => chat.name)).toEqual(['Package chat', 'My chat'])
        expect(notifyWarning).toHaveBeenCalledExactlyOnceWith('characterPackageImportSaveUnconfirmed')
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it.each([
        ['missing', undefined],
        ['wrong version', json({ type: 'risuAllChats', ver: 1, data: [{ message: [] }] })],
        ['incomplete', json({ type: 'risuAllChats', ver: 2, data: [] })],
        ['malformed chat', json({ type: 'risuAllChats', ver: 2, data: [{}] })],
        ['malformed message', json({ type: 'risuAllChats', ver: 2, data: [{ message: [null] }] })],
        ['invalid JSON', new TextEncoder().encode('{')],
    ])('rejects %s declared chats before importing any package contents', async (_, chatsFile) => {
        addPackageInlays()
        const contents = fflate.unzipSync(packageZip)
        if (chatsFile) contents['chats.json'] = chatsFile
        else delete contents['chats.json']
        packageZip = fflate.zipSync(contents)
        listInlayKeys.mockResolvedValue([])
        importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })

        await importCharacterPackage()
        await importPackageToCharacter(0)

        expect(alertError).toHaveBeenCalledTimes(2)
        expect(alertError).toHaveBeenCalledWith(new Error('characterPackageInvalidChats'))
        expect(listInlayKeys).not.toHaveBeenCalled()
        expect(importCharacterProcess).not.toHaveBeenCalled()
        expect(setInlayAsset).not.toHaveBeenCalled()
        expect(db.characters).toHaveLength(1)
        expect(db.characters[0].chats.map((chat: { name: string }) => chat.name)).toEqual(['My chat'])
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it.each(['missing file', 'empty file', 'wrong count', 'malformed metadata'] as const)(
        'rejects declared attachments with %s before importing other contents', async (problem) => {
            addPackageInlays()
            const contents = fflate.unzipSync(packageZip)
            if (problem === 'missing file') delete contents['inlay/shared.png']
            if (problem === 'empty file') contents['inlay/new.png'] = new Uint8Array()
            if (problem === 'wrong count') {
                const manifest = JSON.parse(new TextDecoder().decode(contents['manifest.json']))
                manifest.inlays.count++
                contents['manifest.json'] = json(manifest)
            }
            if (problem === 'malformed metadata') contents['inlay/meta.json'] = new TextEncoder().encode('{')
            packageZip = fflate.zipSync(contents)
            listInlayKeys.mockResolvedValue(['shared'])
            importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })

            await importCharacterPackage()
            await importPackageToCharacter(0)

            expect(alertError).toHaveBeenCalledTimes(2)
            expect(alertError).toHaveBeenCalledWith(new Error('characterPackageInvalidInlays'))
            expect(listInlayKeys).not.toHaveBeenCalled()
            expect(importCharacterProcess).not.toHaveBeenCalled()
            expect(setInlayAsset).not.toHaveBeenCalled()
            expect(db.characters).toHaveLength(1)
            expect(db.characters[0].chats.map((chat: { name: string }) => chat.name)).toEqual(['My chat'])
            expect(notifySuccess).not.toHaveBeenCalled()
        }
    )

    it.each([false, true])('keeps the original import target across file selection (removed: %s)', async (removeTarget) => {
        const target = db.characters[0]
        const beforeTarget = { chaId: 'before', name: 'Before', chats: [] }
        const neighbor = { chaId: 'neighbor', name: 'Neighbor', chats: [] }
        db.characters = [beforeTarget, target, neighbor]
        trackCharacterForSave.mockImplementation((id: string) => {
            expect(target.chats[0].name).toBe('Package chat')
            expect(id).toBe(target.chaId)
        })
        selectSingleFile.mockImplementationOnce(async () => {
            db.characters.splice(removeTarget ? 1 : 0, 1)
            return { name: 'package.zip', data: packageZip }
        })

        await importPackageToCharacter(1)

        expect(neighbor.chats).toEqual([])
        if (removeTarget) {
            expect(alertError).toHaveBeenCalledWith('Character not found')
            expect(trackCharacterForSave).not.toHaveBeenCalled()
            expect(flushSaves).not.toHaveBeenCalled()
            expect(notifySuccess).not.toHaveBeenCalled()
        } else {
            expect(target.chats.map((chat: { name: string }) => chat.name)).toEqual(['Package chat', 'My chat'])
            expect(trackCharacterForSave).toHaveBeenCalledExactlyOnceWith(target.chaId)
            expect(flushSaves).toHaveBeenCalledOnce()
            expect(notifySuccess).toHaveBeenCalledOnce()
        }
    })

    it.each([0, 1])('keeps the active conversation at index %s when adding package chats', async (selected) => {
        const target = db.characters[0]
        const first = target.chats[0]
        const second = { id: 'second', name: 'Second chat', message: [] }
        target.chats.push(second)
        target.chatPage = selected
        const current = target.chats[selected]

        await importPackageToCharacter(0)

        expect(target.chats.map((chat: { name: string }) => chat.name)).toEqual(['Package chat', first.name, second.name])
        expect(target.chats[target.chatPage]).toBe(current)
    })

    it('opens the first imported chat if there was no active conversation', async () => {
        const target = db.characters[0]
        target.chats = []
        target.chatPage = -1

        await importPackageToCharacter(0)

        expect(target.chats[target.chatPage]?.name).toBe('Package chat')
    })

    it('adds nothing when the card is declined, even if another device added a character', async () => {
        // A declined low-level access prompt: with returnCharacter the importer
        // gives false. Meanwhile a rebase brought in a character from another
        // device, so the count alone would look like a success.
        importCharacterProcess.mockImplementation(async () => {
            db.characters.push({ name: 'Remote', chaId: 'remote', chats: [] })
            return false
        })
        await importCharacterPackage()
        expect(importCharacterProcess).toHaveBeenCalledWith(expect.objectContaining({ returnCharacter: true }))
        expect(db.characters.map((c: { chaId: string }) => c.chaId)).toEqual(['existing', 'remote'])
        expect(db.characters[0].chats.map((c: { name: string }) => c.name)).toEqual(['My chat'])
        expect(db.characters[1].chats).toEqual([])
        expect(alertError).toHaveBeenCalled()
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it('gives the package chats to the card it imported', async () => {
        // returnCharacter hands the card back without adding it.
        importCharacterProcess.mockImplementation(async () => ({ name: 'Packaged', chaId: 'packaged', chats: [] }))
        await importCharacterPackage()
        expect(db.characters.map((c: { chaId: string }) => c.chaId)).toEqual(['existing', 'packaged'])
        expect(db.characters[0].chats.map((c: { name: string }) => c.name)).toEqual(['My chat'])
        expect(db.characters[1].chats.map((c: { name: string }) => c.name)).toEqual(['Package chat'])
        expect(notifySuccess).toHaveBeenCalled()
    })

    it.each([
        ['new character', importCharacterPackage],
        ['existing character', () => importPackageToCharacter(0)],
    ] as const)('preserves existing inlays and writes new IDs once when importing into a %s', async (_, importPackage) => {
        addPackageInlays()
        listInlayKeys.mockResolvedValue(['shared'])
        importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })
        await importPackage()
        expect(setInlayAsset.mock.calls.map(([id]) => id)).toEqual(['new'])
        const target = db.characters.find(c => c.chats.some((chat: { name: string }) => chat.name === 'Package chat'))
        const importedChat = target?.chats.find((chat: { name: string }) => chat.name === 'Package chat')
        expect(importedChat?.id).toBeTruthy()
        expect(importedChat.id).not.toBe('source-chat')
        expect(setInlayAsset.mock.calls[0][3]).toEqual({
            createOnly: true,
            metadata: { createdAt: 1, updatedAt: 2, charId: target.chaId, chatId: importedChat.id },
        })
        expect(notifySuccess).toHaveBeenCalled()
    })

    it.each([
        ['missing file', undefined],
        ['missing metadata', new Uint8Array()],
        ['malformed JSON', new TextEncoder().encode('{')],
        ['malformed record', json({ name: 'Missing persona prompt' })],
    ])('rejects a declared persona with %s before importing other contents', async (_, personaFile) => {
        addPackageInlays()
        const contents = fflate.unzipSync(packageZip)
        const manifest = JSON.parse(new TextDecoder().decode(contents['manifest.json']))
        contents['manifest.json'] = json({
            ...manifest, personas: [{ file: 'persona/declared.png', name: 'Declared persona', originalId: 'source-persona' }],
        })
        if (personaFile) contents['persona/declared.png'] = personaFile
        packageZip = fflate.zipSync(contents)
        listInlayKeys.mockResolvedValue([])
        importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })

        await importCharacterPackage()
        await importPackageToCharacter(0)

        expect(alertError).toHaveBeenCalledTimes(2)
        expect(alertError).toHaveBeenCalledWith(new Error('characterPackageInvalidPersona'))
        expect(listInlayKeys).not.toHaveBeenCalled()
        expect(importCharacterProcess).not.toHaveBeenCalled()
        expect(setInlayAsset).not.toHaveBeenCalled()
        expect(db.personas).toHaveLength(0)
        expect(db.characters).toHaveLength(1)
        expect(db.characters[0].chats.map((chat: { name: string }) => chat.name)).toEqual(['My chat'])
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it.each([true, false, undefined])('preserves the bound persona portrait setting (%s)', async (largePortrait) => {
        addPackagePersonas(largePortrait)
        importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })

        await importCharacterPackage()

        expect(db.personas).toHaveLength(1)
        expect(db.personas[0].largePortrait).toBe(largePortrait ?? false)
        expect(db.characters[1].chats[0].bindedPersona).toBe(db.personas[0].id)
        expect(notifySuccess).toHaveBeenCalledOnce()
    })

    it.each([
        ['existing', () => importPackageToCharacter(0)],
        ['packaged', importCharacterPackage],
    ] as const)('commits personas and chats to the latest database for %s', async (targetId, importPackage) => {
        addPackagePersonas(true)
        importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })
        saveImage.mockImplementationOnce(async () => {
            db = { characters: [{ ...db.characters[0], name: 'Remote update' }], personas: [] }
            return 'assets/imported-persona.png'
        })

        await importPackage()

        expect(db.characters[0].name).toBe('Remote update')
        expect(db.personas).toHaveLength(1)
        expect(db.characters.find(c => c.chaId === targetId).chats[0].bindedPersona).toBe(db.personas[0].id)
        expect(notifySuccess).toHaveBeenCalledOnce()
    })

    it('does not restore a character removed while a persona image is saving', async () => {
        addPackagePersonas(true)
        saveImage.mockImplementationOnce(async () => {
            db = { characters: [], personas: [] }
            return 'assets/imported-persona.png'
        })

        await importPackageToCharacter(0)

        expect(db.characters).toEqual([])
        expect(db.personas).toEqual([])
        expect(alertError).toHaveBeenCalledWith('Character not found')
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it('does not publish partial personas when a later image save fails', async () => {
        addPackagePersonas(true, false)
        saveImage.mockResolvedValueOnce('assets/first.png').mockRejectedValueOnce(new Error('Image save failed'))

        await importPackageToCharacter(0)

        expect(db.personas).toEqual([])
        expect(db.characters[0].chats[0].name).toBe('My chat')
        expect(alertError).toHaveBeenCalledWith(new Error('Image save failed'))
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it('reuses an exact existing persona without saving another image', async () => {
        addPackagePersonas(true)
        db.personas = [{ id: 'source-persona-0', name: 'Portrait persona 0', personaPrompt: 'Persona prompt', largePortrait: true, icon: '' }]

        await importPackageToCharacter(0)

        expect(saveImage).not.toHaveBeenCalled()
        expect(db.personas).toHaveLength(1)
        expect(db.characters[0].chats[0].bindedPersona).toBe('source-persona-0')
    })

    it('prepares an image if a matching persona disappears during another save', async () => {
        addPackagePersonas(true, false)
        db.personas = [{ id: 'source-persona-0', name: 'Portrait persona 0', personaPrompt: 'Persona prompt', largePortrait: true, icon: '' }]
        saveImage.mockImplementationOnce(async () => {
            db = { characters: structuredClone(db.characters), personas: [] }
            return 'assets/second.png'
        }).mockResolvedValueOnce('assets/first.png')

        await importPackageToCharacter(0)

        expect(saveImage).toHaveBeenCalledTimes(2)
        expect(db.personas.map(persona => persona.icon)).toEqual(['assets/first.png', 'assets/second.png'])
        expect(db.characters[0].chats[0].bindedPersona).toBe(db.personas[0].id)
        expect(notifySuccess).toHaveBeenCalledOnce()
    })

    it('continues when another operation has already created the inlay', async () => {
        addPackageInlays()
        listInlayKeys.mockResolvedValue(['shared'])
        setInlayAsset.mockResolvedValue(false)
        importCharacterProcess.mockResolvedValue({ name: 'Packaged', chaId: 'packaged', chats: [] })
        await importCharacterPackage()
        expect(setInlayAsset).toHaveBeenCalledExactlyOnceWith('new', expect.any(Object), undefined, expect.objectContaining({ createOnly: true }))
        expect(notifySuccess).toHaveBeenCalled()
    })

    it.each([undefined, 'source-chat'])('resolves media ownership against saved chats when a package has no chats (%s)', async (existingId) => {
        addPackageInlays()
        const contents = fflate.unzipSync(packageZip)
        const { chats, ...manifest } = JSON.parse(new TextDecoder().decode(contents['manifest.json']))
        contents['manifest.json'] = json(manifest)
        packageZip = fflate.zipSync(contents)
        db.characters[0].chats[0].id = existingId
        listInlayKeys.mockResolvedValue(['shared'])
        await importPackageToCharacter(0)
        expect(setInlayAsset.mock.calls[0][3].metadata).toEqual({
            createdAt: 1, updatedAt: 2, charId: 'existing', chatId: existingId,
        })
    })

    it.each([
        ['new character', importCharacterPackage],
        ['existing character', () => importPackageToCharacter(0)],
    ] as const)('leaves character and chat data untouched when inlays cannot be checked for a %s', async (_, importPackage) => {
        addPackageInlays()
        listInlayKeys.mockRejectedValue(new Error('Temporary storage failure'))
        await importPackage()
        expect(db.characters.map(c => c.chaId)).toEqual(['existing'])
        expect(db.characters[0].chats.map((chat: { name: string }) => chat.name)).toEqual(['My chat'])
        expect(importCharacterProcess).not.toHaveBeenCalled()
        expect(setInlayAsset).not.toHaveBeenCalled()
        expect(alertError).toHaveBeenCalledWith(expect.objectContaining({ message: 'Temporary storage failure' }))
        expect(notifySuccess).not.toHaveBeenCalled()
    })

    it.each([
        ['new character', importCharacterPackage],
        ['existing character', () => importPackageToCharacter(0)],
    ] as const)('retries a partial attachment write without duplicating chats for a %s', async (_, importPackage) => {
        addPackageInlays()
        const stored = new Set<string>()
        let available = false
        const chatsDuringFailure: string[] = []
        listInlayKeys.mockImplementation(async () => [...stored])
        setInlayAsset.mockImplementation(async (id: string) => {
            if (id === 'new' && !available) {
                chatsDuringFailure.push(...db.characters.flatMap(c => c.chats.map((chat: { name: string }) => chat.name)))
                throw new Error('Second attachment write failed')
            }
            stored.add(id)
            return true
        })
        importCharacterProcess.mockImplementation(async () => ({ name: 'Packaged', chaId: 'packaged', chats: [] }))

        await importPackage()
        expect(chatsDuringFailure).toEqual(['My chat'])
        expect(db.characters.map(c => c.chaId)).toEqual(['existing'])
        expect(db.characters[0].chats.map((chat: { name: string }) => chat.name)).toEqual(['My chat'])
        expect(alertError).toHaveBeenCalledWith(expect.objectContaining({ message: 'Second attachment write failed' }))
        expect(notifySuccess).not.toHaveBeenCalled()

        available = true
        await importPackage()
        const allChats = db.characters.flatMap(c => c.chats.map((chat: { name: string }) => chat.name))
        expect(allChats.filter(name => name === 'Package chat')).toHaveLength(1)
        expect(setInlayAsset.mock.calls.map(([id]) => id)).toEqual(['shared', 'new', 'new'])
        expect(notifySuccess).toHaveBeenCalledTimes(1)
    })
})
