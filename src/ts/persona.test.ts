import { beforeEach, describe, expect, it, vi } from 'vitest'

const mock = vi.hoisted(() => ({
    db: {
        personas: [] as { name: string, icon: string, personaPrompt: string, note?: string, largePortrait?: boolean }[],
        selectedPersona: 0,
        username: 'Active Persona',
        userIcon: 'assets/portrait.png',
        personaPrompt: 'Active description',
        userNote: 'Active note',
    },
    image: new Uint8Array([1, 2, 3]),
    chunk: '',
    downloadFile: vi.fn(),
    alertError: vi.fn(),
}))

vi.mock('./storage/database.svelte', () => ({
    getDatabase: () => mock.db,
    saveImage: async () => 'assets/imported.png',
}))
vi.mock('./util', () => ({
    selectSingleFile: async () => ({ name: 'persona.png', data: mock.image }),
    sleep: async () => {},
}))
vi.mock('./alert', () => ({
    alertError: mock.alertError,
    alertStore: { set: () => {} },
    notifySuccess: () => {},
    notifyError: mock.alertError,
}))
vi.mock('./globalApi.svelte', () => ({
    AppendableBuffer: class {},
    downloadFile: mock.downloadFile,
    readImage: async () => mock.image,
}))
vi.mock('src/lang', () => ({
    language: { successImport: 'Imported', successExport: 'Exported', errors: { noData: 'No persona data' } },
}))
vi.mock('./process/files/inlays', () => ({ reencodeImage: async (image: Uint8Array) => image }))
vi.mock('./pngChunk', () => ({
    PngChunk: {
        async write(image: Uint8Array, metadata: { persona: string }) {
            mock.chunk = metadata.persona
            return image
        },
        async *readGenerator() {
            yield { key: 'persona', value: mock.chunk }
        },
    },
}))

const { exportUserPersona, importUserPersona } = await import('./persona')

describe('standalone persona PNG', () => {
    beforeEach(() => {
        vi.clearAllMocks()
        mock.chunk = ''
        mock.db.personas = [{
            name: 'Selected Persona',
            icon: 'assets/portrait.png',
            personaPrompt: 'Selected description',
            note: 'Selected note',
            largePortrait: true,
        }]
    })

    it.each([[0, 'Selected description'], [undefined, 'Active description'], [0, '']] as const)(
        'preserves portrait mode and the description when exporting index %s with description %j', async (index, description) => {
            if (index === 0) mock.db.personas[0].personaPrompt = description
            await exportUserPersona(index)
            expect(mock.downloadFile).toHaveBeenCalledOnce()

            await importUserPersona()

            expect(mock.db.personas).toHaveLength(2)
            expect(mock.db.personas[1]).toMatchObject({ largePortrait: true, personaPrompt: description })
            expect(mock.alertError).not.toHaveBeenCalled()
        }
    )

    it('imports older PNGs without a portrait flag using the default avatar style', async () => {
        mock.chunk = Buffer.from(JSON.stringify({ name: 'Legacy', personaPrompt: 'Legacy description' })).toString('base64')
        await importUserPersona()
        expect(mock.db.personas[1]).toMatchObject({ name: 'Legacy', largePortrait: false })
    })
})

