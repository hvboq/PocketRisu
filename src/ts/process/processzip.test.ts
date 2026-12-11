import { describe, expect, it, vi } from 'vitest'
import { zipSync } from 'fflate'

vi.mock('../globalApi.svelte', () => ({
    AppendableBuffer: class {
        private parts: Uint8Array[] = []
        private size = 0
        append(data: Uint8Array) { this.parts.push(data); this.size += data.length }
        length() { return this.size }
        get buffer() {
            const out = new Uint8Array(this.size)
            let offset = 0
            for (const part of this.parts) { out.set(part, offset); offset += part.length }
            return out
        }
    },
    saveAsset: vi.fn(async () => 'saved'),
}))
vi.mock('../util', () => ({ asBuffer: (data: Uint8Array) => data, Semaphore: class { async acquire() {} release() {} }, sleep: vi.fn() }))
vi.mock('../alert', () => ({ alertStore: { set: vi.fn() } }))
vi.mock('../parser/parser.svelte', () => ({ hasher: vi.fn() }))
vi.mock('../characterCards', () => ({ hubURL: '' }))

const { unzipImportArchive, CharXImporter } = await import('./processzip')

describe('bounded archive import', () => {
    it('reads a normal character package with a nested card', () => {
        const zip = zipSync({
            'manifest.json': new TextEncoder().encode('{"type":"risuCharacterPackage"}'),
            'character/card.charx': new Uint8Array([1, 2, 3]),
        })
        const entries = unzipImportArchive(zip)
        expect(new TextDecoder().decode(entries['manifest.json'])).toContain('risuCharacterPackage')
        expect([...entries['character/card.charx']]).toEqual([1, 2, 3])
    })

    it('imports a normal CharX card and its asset', async () => {
        const zip = zipSync({
            'card.json': new TextEncoder().encode('{"name":"Example"}'),
            'assets/icon.png': new Uint8Array([1, 2, 3]),
        })
        const importer = new CharXImporter()
        await importer.parse(zip)
        await importer.done()
        expect(JSON.parse(importer.cardData!)).toEqual({ name: 'Example' })
        expect(importer.assets['assets/icon.png']).toBe('saved')
    })
})
