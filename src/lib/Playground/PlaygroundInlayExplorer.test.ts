import { expect, test, vi } from 'vitest'
import { mount, unmount } from 'svelte'
import { language } from 'src/lang'
import { listInlayExplorerItems } from 'src/ts/process/files/inlays'
import PlaygroundInlayExplorer from './PlaygroundInlayExplorer.svelte'

vi.mock('src/ts/alert', () => ({
    alertConfirm: vi.fn(),
    notifyError: vi.fn(),
    notifyInfo: vi.fn(),
}))

vi.mock('src/ts/process/files/inlays', () => ({
    getCharacterChatIndex: () => [],
    listInlayExplorerItems: vi.fn(),
    removeInlayAssets: vi.fn(),
    removeInlayAssetsWithDraftCheck: vi.fn(),
    scanInlayReferences: vi.fn(),
}))

test('retries a failed asset list without remounting the explorer', async () => {
    const list = vi.mocked(listInlayExplorerItems)
    list.mockRejectedValueOnce(new Error('Temporary storage failure')).mockResolvedValueOnce([])
    const target = document.body.appendChild(document.createElement('div'))
    const component = mount(PlaygroundInlayExplorer, { target })
    try {
        await vi.waitFor(() => {
            expect(target.querySelector('[role="alert"]')?.textContent).toBe(language.playground.inlayLoadFailed)
        })
        expect(target.querySelector('[role="status"]')).toBeNull()
        const retry = [...target.querySelectorAll('button')].find(button => button.textContent.trim() === language.playground.inlayRetryLoad)
        expect(retry).toBeDefined()
        retry?.click()
        await vi.waitFor(() => {
            expect(target.textContent).toContain(language.playground.inlayEmpty)
        })
        expect(list).toHaveBeenCalledTimes(2)
        expect(target.querySelector('[role="alert"]')).toBeNull()
    } finally {
        await unmount(component)
        target.remove()
    }
})
