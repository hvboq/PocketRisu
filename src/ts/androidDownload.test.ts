import { afterEach, expect, it, vi } from 'vitest'
import { downloadFile } from './downloadFile'

vi.mock('./platform', () => ({ isTauriAndroid: true }))

afterEach(() => {
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
})

it('reports rejected Android exports without handing a blob URL to the native downloader', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(Response.json({ error: 'Download payload exceeds size limit' }, { status: 413 })))
    const click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => {})
    await expect(downloadFile('backup.json', '{}')).rejects.toThrow('Download payload exceeds size limit')
    expect(click).not.toHaveBeenCalled()
})

it('hands the staged URL and filename to the native downloader', async () => {
    const url = '/__client/download/abc'
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(Response.json({ url, filename: 'backup.json' })))
    const click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(function (this: HTMLAnchorElement) {
        expect(this.pathname).toBe(url)
        expect(this.download).toBe('backup.json')
    })
    await downloadFile('backup.json', '{}')
    expect(click).toHaveBeenCalledOnce()
})
