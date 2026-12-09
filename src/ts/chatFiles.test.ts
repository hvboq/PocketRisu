import { beforeEach, describe, expect, it, vi } from 'vitest'
import './polyfill'

vi.mock('src/ts/stores.svelte', async () => {
    const { writable } = await import('svelte/store')
    return {
        DBState: { db: { characters: [], enabledModules: [], modules: [] } },
        selIdState: { selId: 0 },
        selectedCharID: writable(0),
    }
})

import { get } from 'svelte/store'
import * as alerts from './alert'
import { createBlankChar, exportAllChats, exportChat, importChat } from './characters'
import * as chatStorage from './storage/chatStorage'
import type { Chat } from './storage/database.svelte'
import * as globalApi from './globalApi.svelte'
import { DBState, selectedCharID } from './stores.svelte'
import * as util from './util'
import { language } from '../lang'

const chooseFile = vi.spyOn(util, 'selectSingleFile')
const changeChatTo = vi.spyOn(globalApi, 'changeChatTo')
const trackCharacterForSave = vi.spyOn(globalApi, 'trackCharacterForSave')
const flushSaves = vi.spyOn(globalApi, 'flushSaves')
const notifySuccess = vi.spyOn(alerts, 'notifySuccess')
const notifyWarning = vi.spyOn(alerts, 'notifyWarning')
const alertError = vi.spyOn(alerts, 'alertError')

const jsonFile = {
    name: 'direct-chat.json',
    data: Buffer.from(JSON.stringify({
        type: 'risuAllChats',
        ver: 2,
        data: [{ name: 'Imported chat', message: [{ role: 'user', data: 'Imported message' }] }],
    })),
}

describe('standalone chat import target', () => {
    beforeEach(() => {
        vi.clearAllMocks()
        changeChatTo.mockImplementation(() => {})
        trackCharacterForSave.mockImplementation(() => {})
        flushSaves.mockResolvedValue(true)
        notifyWarning.mockImplementation(() => {})
        alertError.mockImplementation(() => {})
        notifySuccess.mockImplementation(() => {})
        DBState.db.characters = [createBlankChar(), createBlankChar()]
        DBState.db.username = 'User'
        DBState.db.personas = []
        selectedCharID.set(0)
    })

    it('adds JSON chats to the character selected before file selection', async () => {
        const [target, neighbor] = DBState.db.characters
        chooseFile.mockImplementationOnce(async () => {
            DBState.db.characters = [neighbor, target]
            return jsonFile
        })

        await importChat()

        expect(target.chats[0].name).toBe('Imported chat')
        expect(neighbor.chats).toHaveLength(1)
        expect(get(selectedCharID)).toBe(0)
        expect(trackCharacterForSave).toHaveBeenCalledExactlyOnceWith(target.chaId)
        expect(flushSaves).toHaveBeenCalledOnce()
    })

    it('waits for the active destination to save before announcing an import', async () => {
        const [target] = DBState.db.characters
        let confirmSave!: (saved: boolean) => void
        flushSaves.mockReturnValueOnce(new Promise<boolean>(resolve => { confirmSave = resolve }))
        chooseFile.mockResolvedValueOnce(jsonFile)

        const importing = importChat()
        try {
            await Promise.resolve()
            expect(trackCharacterForSave).toHaveBeenCalledExactlyOnceWith(target.chaId)
            expect(flushSaves).toHaveBeenCalledOnce()
            expect(notifySuccess).not.toHaveBeenCalled()
        } finally {
            confirmSave(true)
            await importing
        }

        expect(notifySuccess).toHaveBeenCalledExactlyOnceWith(language.successImport)
    })

    it('keeps an imported chat available and warns if saving is unconfirmed', async () => {
        const [target] = DBState.db.characters
        flushSaves.mockResolvedValueOnce(false)
        chooseFile.mockResolvedValueOnce(jsonFile)

        await importChat()

        expect(target.chats[0].name).toBe('Imported chat')
        expect(notifySuccess).not.toHaveBeenCalled()
        expect(notifyWarning).toHaveBeenCalledExactlyOnceWith(language.chatImportSaveUnconfirmed)
    })

    it('imports a supported file with an uppercase extension', async () => {
        chooseFile.mockResolvedValueOnce({ ...jsonFile, name: 'conversation.JSON' })

        await importChat()

        expect(DBState.db.characters[0].chats[0].message[0]?.data).toBe('Imported message')
    })

    it('reports a TXT transcript returned by an unrestricted picker', async () => {
        const notifyError = vi.spyOn(alerts, 'notifyError').mockImplementation(() => {})
        chooseFile.mockResolvedValueOnce({ name: 'conversation.txt', data: Buffer.from('--User\nA transcript') })

        try {
            await importChat()

            expect(chooseFile).toHaveBeenCalledWith(['json', 'jsonl', 'html'])
            expect(DBState.db.characters[0].chats).toHaveLength(1)
            expect(notifyError).toHaveBeenCalledWith(expect.stringContaining(language.unsupportedFileType))
        } finally {
            notifyError.mockRestore()
        }
    })

    it('leaves other characters alone if the destination vanished during file selection', async () => {
        const neighbor = DBState.db.characters[1]
        chooseFile.mockImplementationOnce(async () => {
            DBState.db.characters = [neighbor]
            return jsonFile
        })

        await importChat()

        expect(neighbor.chats).toHaveLength(1)
        expect(alertError).toHaveBeenCalledWith('Character not found')
    })

    it.each(['starts with a message', 'has a header and trailing CRLF'] as const)(
        'imports every message from JSONL that %s', async (variant) => {
            const messages = [
                { is_user: true, mes: 'First JSONL message' },
                { is_user: false, mes: 'First reply' },
            ]
            const rows = variant === 'starts with a message'
                ? messages.map(message => JSON.stringify(message)).join('\n')
                : [JSON.stringify({ user_name: 'User', chat_metadata: {} }),
                    ...messages.map(message => JSON.stringify(message))].join('\r\n') + '\r\n\r\n'
            chooseFile.mockResolvedValueOnce({ name: 'conversation.jsonl', data: Buffer.from(rows) })

            await importChat()

            expect(DBState.db.characters[0].chats[0].message).toEqual([
                { role: 'user', data: 'First JSONL message' },
                { role: 'char', data: 'First reply' },
            ])
            expect(alertError).not.toHaveBeenCalled()
        }
    )

    it('rejects a malformed JSONL message without adding a partial conversation', async () => {
        const rows = ['{}', '{"is_user":true,"mes":"Valid prefix"}', '{"is_user":false,"mes":42}'].join('\n')
        chooseFile.mockResolvedValueOnce({ name: 'conversation.jsonl', data: Buffer.from(rows) })

        await importChat()

        expect(DBState.db.characters[0].chats).toHaveLength(1)
        expect(alertError).toHaveBeenCalledOnce()
    })


    it('inserts literal names into each Tavern placeholder once', async () => {
        const [target] = DBState.db.characters
        DBState.db.username = 'User $& <Char>'
        target.name = 'Character $$ {{user}}'
        const row = { is_user: true, mes: '<User> met {{char=Greeting}} and <Char>.' }
        chooseFile.mockResolvedValueOnce({ name: 'conversation.jsonl', data: Buffer.from(JSON.stringify(row)) })

        await importChat()

        expect(target.chats[0].message[0]?.data).toBe(
            'User $& <Char> met Character $$ {{user}} and Character $$ {{user}}.',
        )
    })

    it('does not navigate the current character when importing JSONL into a background character', async () => {
        const [target, neighbor] = DBState.db.characters
        DBState.db.username = 'QA Global $&'
        DBState.db.personas = [{ id: 'other', name: 'Other persona', icon: '', personaPrompt: '' }]
        neighbor.chats[0].bindedPersona = 'other'
        chooseFile.mockImplementationOnce(async () => {
            selectedCharID.set(1)
            const rows = ['{}', JSON.stringify({ is_user: true, mes: 'From {{user}}' })]
            return { name: 'direct-chat.jsonl', data: Buffer.from(rows.join('\n')) }
        })

        await importChat()

        expect(target.chats[0].message[0]?.data).toBe('From QA Global $&')
        expect(neighbor.chats).toHaveLength(1)
        expect(changeChatTo).not.toHaveBeenCalled()
    })
})


describe('export all chat files', () => {
    const downloadFile = vi.spyOn(globalApi, 'downloadFile')
    const fetchChatFromServer = vi.spyOn(chatStorage, 'fetchChatFromServer')

    beforeEach(() => {
        vi.clearAllMocks()
        downloadFile.mockResolvedValue(undefined)
        alertError.mockImplementation(() => {})
        vi.spyOn(alerts, 'alertWait').mockImplementation(() => {})
        notifySuccess.mockImplementation(() => {})
        selectedCharID.set(0)
    })

    it('exports the original chat order with complete bodies even if hydration coincides with a reorder', async () => {
        const character = createBlankChar()
        const first: Chat = { ...character.chats[0], id: 'first', name: 'First' }
        const middle: Chat = { ...first, id: 'middle', name: 'Local middle', folderId: 'local-folder', _placeholder: true }
        const last: Chat = { ...first, id: 'last', name: 'Last', _placeholder: true }
        character.chats = [first, middle, last]
        DBState.db.characters = [character]
        const loadedMiddle: Chat = { ...middle, name: 'Server middle', folderId: 'server-folder', _placeholder: undefined,
            message: [{ role: 'user', data: 'Middle body' }] }
        const loadedLast: Chat = { ...last, _placeholder: undefined, message: [{ role: 'user', data: 'Last body' }] }
        fetchChatFromServer.mockImplementationOnce(async () => {
            character.chats.splice(0, 3, last, middle, first)
            return loadedMiddle
        }).mockResolvedValueOnce(loadedLast)

        await exportAllChats()

        const exported = JSON.parse(Buffer.from(downloadFile.mock.calls[0][1] as Uint8Array).toString('utf-8'))
        expect(exported.data.map((chat: Chat) => chat.id)).toEqual(['first', 'middle', 'last'])
        expect(exported.data[1]).toMatchObject({ name: 'Local middle', folderId: 'local-folder', message: [{ data: 'Middle body' }] })
        expect(exported.data[2]).toMatchObject({ message: [{ data: 'Last body' }] })
        expect(character.chats[0]._placeholder).toBe(true)
        expect(fetchChatFromServer.mock.calls.map(([, , id]) => id)).toEqual(['middle', 'last'])
    })

    it('withholds the download if a chat body cannot be loaded', async () => {
        const character = createBlankChar()
        character.chats[0] = { ...character.chats[0], id: 'missing', _placeholder: true }
        DBState.db.characters = [character]
        fetchChatFromServer.mockResolvedValueOnce(null)

        await exportAllChats()

        expect(alertError).toHaveBeenCalledWith(expect.stringContaining('Failed to load chat data'))
        expect(downloadFile).not.toHaveBeenCalled()
    })
})

describe('standalone chat file formats', () => {
    const downloadFile = vi.spyOn(globalApi, 'downloadFile')
    const alertSelect = vi.spyOn(alerts, 'alertSelect')

    beforeEach(() => {
        vi.clearAllMocks()
        flushSaves.mockResolvedValue(true)
        downloadFile.mockResolvedValue(undefined)
        alertError.mockImplementation(() => {})
        vi.spyOn(alerts, 'alertWait').mockImplementation(() => {})
        notifySuccess.mockImplementation(() => {})
        DBState.db.characters = [createBlankChar()]
        selectedCharID.set(0)
    })

    it('uses the selected alternate greeting in a TXT transcript and preserves message lines', async () => {
        const character = DBState.db.characters[0]
        character.name = 'Example'
        character.firstMessage = 'Default greeting'
        character.alternateGreetings = ['Alternate greeting\nSecond line']
        const chat = character.chats[0]
        chat.fmIndex = 0
        chat.message = [{ role: 'char', data: 'First response\n\nSecond paragraph' }]
        alertSelect.mockResolvedValueOnce('1')

        await exportChat(0)

        expect(downloadFile).toHaveBeenCalledOnce()
        expect(downloadFile.mock.calls[0][0]).toMatch(/\.txt$/)
        expect(Buffer.from(downloadFile.mock.calls[0][1] as Uint8Array).toString('utf-8')).toBe(
            '--Example\nAlternate greeting\nSecond line\n\n--Example\nFirst response\n\nSecond paragraph',
        )
    })

    it('keeps literal HTML entities in exported conversation metadata', async () => {
        const character = DBState.db.characters[0]
        character.name = 'Example <Chat> &amp;'
        const chat = character.chats[0]
        chat.id = 'original'
        character.alternateGreetings = ['Selected HTML opening']
        chat.fmIndex = 0
        const message = 'Keep literal &amp; and &quot; with < and >.'
        chat.message = [{ role: 'user', data: message }]
        alertSelect.mockResolvedValueOnce('2').mockResolvedValueOnce('1').mockResolvedValueOnce('0')

        await exportChat(0)

        expect(downloadFile).toHaveBeenCalledOnce()
        const html = Buffer.from(downloadFile.mock.calls[0][1] as Uint8Array).toString('utf-8')
        const doc = new DOMParser().parseFromString(html, 'text/html')
        const body = JSON.parse(doc.querySelector('.idat')!.textContent!)
        expect(body.message[0].data).toBe(message)
        expect(doc.querySelector('h2')?.textContent).toBe(character.name)
        expect(doc.querySelector('.chat > div')?.textContent).toContain('Selected HTML opening')
    })

    it('restores an HTML conversation with an empty note and gives it a fresh id', async () => {
        const chat = { id: 'original', name: 'From HTML', note: '', localLore: [], message: [{ role: 'user', data: 'Saved message' }] }
        const html = '<html><body><div class="idat">' + JSON.stringify(chat) + '</div></body></html>'
        chooseFile.mockResolvedValueOnce({ name: 'chat.html', data: Buffer.from(html) })

        await importChat()

        const imported = DBState.db.characters[0].chats[0]
        expect(imported).toMatchObject({ name: chat.name, note: '', message: chat.message })
        expect(imported.id).not.toBe(chat.id)
        expect(alertError).not.toHaveBeenCalled()
    })

    it('rejects HTML with no embedded chat', async () => {
        chooseFile.mockResolvedValueOnce({ name: 'chat.html', data: Buffer.from('<html><body>Missing metadata</body></html>') })

        await importChat()

        expect(DBState.db.characters[0].chats).toHaveLength(1)
        expect(alertError).toHaveBeenCalledWith(language.errors.noData)
    })
})
