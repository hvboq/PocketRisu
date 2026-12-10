import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
    events: [] as string[],
    alertConfirm: vi.fn<(msg: string) => Promise<boolean>>(),
    alertError: vi.fn(),
    alertWait: vi.fn(),
    alertStoreSet: vi.fn(),
    waitAlert: vi.fn(async () => {}),
    importBackup: vi.fn(),
    uploadSaveFolderZip: vi.fn(),
    reloadApp: vi.fn(),
}))

vi.mock('../alert', () => ({
    alertError: mocks.alertError,
    alertStore: { set: mocks.alertStoreSet },
    alertWait: mocks.alertWait,
    alertMd: vi.fn(),
    alertConfirm: (msg: string) => {
        mocks.events.push(`confirm:${msg}`)
        return mocks.alertConfirm(msg)
    },
    alertConfirmMulti: vi.fn(),
    alertClear: vi.fn(),
    waitAlert: mocks.waitAlert,
    notifySuccess: vi.fn(),
    notifyInfo: vi.fn(),
    notifyError: vi.fn(),
}))

vi.mock('../characterArchive', () => ({
    fetchArchivedCharactersInline: vi.fn(),
}))

vi.mock('../globalApi.svelte', () => ({
    LocalWriter: vi.fn(),
    forageStorage: {
        importBackup: mocks.importBackup,
        uploadSaveFolderZip: mocks.uploadSaveFolderZip,
    },
    loadAssetManifestItems: vi.fn(),
}))

vi.mock('../storage/risuSave', () => ({
    encodeRisuSaveLegacy: vi.fn(),
}))

vi.mock('../storage/database.svelte', () => ({
    getDatabase: () => ({}),
}))

vi.mock('../storage/chatStorage', () => ({
    fetchChatFromServer: vi.fn(),
}))

vi.mock('../plugins/pluginStorageStore', () => ({}))

vi.mock('src/lang', () => ({
    language: {
        backupLoadConfirm: 'confirm-load-1',
        backupLoadConfirm2: 'confirm-load-2',
        importSaveFolderConfirmZip: (name: string, size: string) => `confirm-zip:${name}:${size}`,
        importSaveFolderSuccess: 'Import complete',
        errors: {
            backupEncryptedAccount: 'encrypted-account',
        },
    },
}))

vi.mock('../platform', () => ({
    reloadApp: mocks.reloadApp,
}))

import { ImportFromSaveZip, LoadLocalBackup } from './backuplocal'

function stubFileInputFiles(input: HTMLInputElement, files: File[]) {
    Object.defineProperty(input, 'files', {
        configurable: true,
        value: files,
    })
}

async function flushAsync() {
    await Promise.resolve()
    await Promise.resolve()
    await new Promise((resolve) => setTimeout(resolve, 0))
}

describe('backuplocal file pickers', () => {
    let clickedInputs: HTMLInputElement[] = []

    beforeEach(() => {
        clickedInputs = []
        mocks.events.length = 0
        mocks.importBackup.mockResolvedValue({ ok: true, assetsRestored: 0 })
        mocks.uploadSaveFolderZip.mockResolvedValue({ imported: 3 })

        vi.spyOn(HTMLInputElement.prototype, 'click').mockImplementation(function (this: HTMLInputElement) {
            expect(document.body.contains(this)).toBe(true)
            expect(this.style.display).not.toBe('none')
            expect(this.style.position).toBe('fixed')
            expect(this.style.left).toBe('-9999px')
            expect(this.tabIndex).toBe(-1)
            expect(this.getAttribute('aria-hidden')).toBe('true')
            mocks.events.push(`click:${this.accept}`)
            clickedInputs.push(this)
        })
    })

    afterEach(() => {
        vi.restoreAllMocks()
        vi.clearAllMocks()
        document.body.innerHTML = ''
    })

    describe('LoadLocalBackup', () => {
        it('appends hidden .bin input and calls click synchronously before alertConfirm', () => {
            LoadLocalBackup()

            expect(clickedInputs).toHaveLength(1)
            expect(clickedInputs[0].type).toBe('file')
            expect(clickedInputs[0].accept).toBe('.bin')
            expect(document.body.contains(clickedInputs[0])).toBe(true)
            expect(mocks.events).toEqual(['click:.bin'])
            expect(mocks.alertConfirm).not.toHaveBeenCalled()
        })

        it('removes input without prompting or importing when cancelled', async () => {
            LoadLocalBackup()
            const input = clickedInputs[0]

            input.dispatchEvent(new Event('cancel'))
            await flushAsync()

            expect(document.body.contains(input)).toBe(false)
            expect(mocks.alertConfirm).not.toHaveBeenCalled()
            expect(mocks.importBackup).not.toHaveBeenCalled()
        })

        it('removes input without prompting when change fires with no selected files', async () => {
            LoadLocalBackup()
            const input = clickedInputs[0]
            stubFileInputFiles(input, [])

            input.dispatchEvent(new Event('change'))
            await flushAsync()

            expect(document.body.contains(input)).toBe(false)
            expect(mocks.alertConfirm).not.toHaveBeenCalled()
            expect(mocks.importBackup).not.toHaveBeenCalled()
        })

        it('prompts after selection and aborts import if first or second confirmation is declined', async () => {
            mocks.alertConfirm.mockResolvedValueOnce(false)
            LoadLocalBackup()
            let input = clickedInputs[0]
            stubFileInputFiles(input, [new File(['abc'], 'backup.bin')])
            input.dispatchEvent(new Event('change'))
            await flushAsync()

            expect(document.body.contains(input)).toBe(false)
            expect(mocks.alertConfirm).toHaveBeenCalledTimes(1)
            expect(mocks.importBackup).not.toHaveBeenCalled()
            expect(mocks.reloadApp).not.toHaveBeenCalled()

            vi.clearAllMocks()
            mocks.events.length = 0
            mocks.alertConfirm.mockResolvedValueOnce(true).mockResolvedValueOnce(false)
            LoadLocalBackup()
            input = clickedInputs[1]
            stubFileInputFiles(input, [new File(['abc'], 'backup.bin')])
            input.dispatchEvent(new Event('change'))
            await flushAsync()

            expect(mocks.alertConfirm).toHaveBeenCalledTimes(2)
            expect(mocks.importBackup).not.toHaveBeenCalled()
            expect(mocks.reloadApp).not.toHaveBeenCalled()
        })

        it('runs importBackup and reloads only after click and both confirmations succeed', async () => {
            mocks.alertConfirm.mockResolvedValueOnce(true).mockResolvedValueOnce(true)
            LoadLocalBackup()
            const input = clickedInputs[0]
            const file = new File(['payload'], 'restore.bin')
            stubFileInputFiles(input, [file])

            input.dispatchEvent(new Event('change'))
            await flushAsync()

            expect(document.body.contains(input)).toBe(false)
            expect(mocks.events).toEqual([
                'click:.bin',
                'confirm:confirm-load-1',
                'confirm:confirm-load-2',
            ])
            expect(mocks.importBackup).toHaveBeenCalledTimes(1)
            expect(mocks.importBackup.mock.calls[0][0]).toBe(file)
            expect(mocks.reloadApp).toHaveBeenCalledWith({ clearSearch: true })
        })
    })

    describe('ImportFromSaveZip', () => {
        it('appends hidden .zip input synchronously, cleans up on cancel, and gates upload on confirms', async () => {
            void ImportFromSaveZip()
            expect(clickedInputs).toHaveLength(1)
            const firstInput = clickedInputs[0]
            expect(firstInput.accept).toBe('.zip')
            expect(mocks.events).toEqual(['click:.zip'])

            firstInput.dispatchEvent(new Event('cancel'))
            await flushAsync()
            expect(document.body.contains(firstInput)).toBe(false)
            expect(mocks.uploadSaveFolderZip).not.toHaveBeenCalled()

            mocks.events.length = 0
            mocks.alertConfirm.mockResolvedValueOnce(true).mockResolvedValueOnce(false)
            void ImportFromSaveZip()
            const secondInput = clickedInputs[1]
            stubFileInputFiles(secondInput, [new File(['zip'], 'save.zip')])
            secondInput.dispatchEvent(new Event('change'))
            await flushAsync()
            expect(document.body.contains(secondInput)).toBe(false)
            expect(mocks.uploadSaveFolderZip).not.toHaveBeenCalled()

            mocks.events.length = 0
            mocks.alertConfirm.mockResolvedValueOnce(true).mockResolvedValueOnce(true)
            void ImportFromSaveZip()
            const thirdInput = clickedInputs[2]
            const zipFile = new File(['zip-data'], 'save.zip')
            stubFileInputFiles(thirdInput, [zipFile])
            thirdInput.dispatchEvent(new Event('change'))
            await flushAsync()

            expect(document.body.contains(thirdInput)).toBe(false)
            expect(mocks.uploadSaveFolderZip).toHaveBeenCalledTimes(1)
            expect(mocks.uploadSaveFolderZip.mock.calls[0][0]).toBe(zipFile)
            expect(mocks.reloadApp).toHaveBeenCalledWith({ clearSearch: true })
        })
    })
})
