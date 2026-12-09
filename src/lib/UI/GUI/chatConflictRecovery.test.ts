import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import type { Chat } from 'src/ts/storage/database.svelte'

const mocks = vi.hoisted(() => ({
    getChatNavigationToken: vi.fn(() => 0),
    mutationBlocked: vi.fn(() => false),
    showConversation: vi.fn(async () => 'shown'),
    clearChatDeltaConflictTracking: vi.fn(),
    forceReloadChatFromServer: vi.fn(async (_chaId: string, _chatId: string, canReplace?: () => boolean) => canReplace?.() ?? true),
    flushSaves: vi.fn(async () => true),
    requestImmediateSave: vi.fn(async () => {}),
    trackChatForSave: vi.fn(),
    trackCharacterForSave: vi.fn(),
    downloadFile: vi.fn(async () => {}),
    notifySuccess: vi.fn(),
    resolveChatTarget: vi.fn(),
}))

vi.mock('src/ts/alert', () => ({
    notifySuccess: mocks.notifySuccess,
    notifyError: vi.fn(),
    notifyInfo: vi.fn(),
    notifyWarning: vi.fn(),
    alertConfirm: vi.fn(async () => true),
}))

vi.mock('src/ts/characters', () => ({
    getChatNavigationToken: mocks.getChatNavigationToken,
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    createChatCopyName: (base: string, suffix: string) => `${base} (${suffix})`,
    downloadFile: mocks.downloadFile,
    flushSaves: mocks.flushSaves,
    requestImmediateSave: mocks.requestImmediateSave,
    trackChatForSave: mocks.trackChatForSave,
    trackCharacterForSave: mocks.trackCharacterForSave,
    changeChatTo: vi.fn(),
}))

vi.mock('src/ts/storage/chatStorage', () => ({
    clearChatDeltaConflictTracking: mocks.clearChatDeltaConflictTracking,
    forceReloadChatFromServer: mocks.forceReloadChatFromServer,
}))

vi.mock('src/ts/process/sendTarget', () => ({
    resolveChatTarget: mocks.resolveChatTarget,
}))

vi.mock('./conversationActivity', async () => {
    const { languageEnglish } = await import('src/lang/en')
    return {
        activityLabels: () => languageEnglish.requestStatus,
        mutationBlocked: mocks.mutationBlocked,
        showConversation: mocks.showConversation,
    }
})

import {
    chatSyncConflicts,
    clearChatSyncConflict,
    recordChatSyncConflict,
    resetChatSyncConflicts,
} from 'src/ts/status/chatSyncConflict'
import {
    exportConflictedChatBackup,
    pruneMissingMessageRefs,
    reissueConflictingMessageIds,
    repairChatSyncConflictInPlace,
    retryChatSyncConflict,
    saveConflictCopyAndResync,
} from './chatConflictRecovery'

function makeChat(overrides: Partial<Chat> = {}): Chat {
    return {
        id: 'chat-1',
        name: 'Main Chat',
        note: '',
        localLore: [],
        fmIndex: -1,
        message: [
            { role: 'user', data: 'hello', chatId: 'm1' },
            { role: 'char', data: 'world', chatId: 'm2' },
        ],
        bookmarks: ['m1', 'm-missing'],
        bookmarkNames: { m1: 'Keep Me', 'm-missing': 'Dangling' },
        hypaV3Data: {
            summaries: [
                {
                    text: 'sum1',
                    chatMemos: [null as any, 'm1', 'm-missing', 'm2'],
                    isImportant: false,
                },
            ],
        },
        ...overrides,
    }
}

beforeEach(() => {
    resetChatSyncConflicts()
    vi.clearAllMocks()
    mocks.getChatNavigationToken.mockReturnValue(0)
    mocks.mutationBlocked.mockReturnValue(false)
    mocks.forceReloadChatFromServer.mockImplementation(async (_chaId, _chatId, canReplace) => canReplace?.() ?? true)
    mocks.flushSaves.mockResolvedValue(true)
})

afterEach(() => {
    resetChatSyncConflicts()
})

describe('chatConflictRecovery pure helpers', () => {
    it('pruneMissingMessageRefs removes ONLY specified missing IDs and preserves valid refs and null markers', () => {
        const chat = makeChat({
            bookmarks: ['m1', 'm-missing', 'm-other-missing'],
            bookmarkNames: { m1: 'Keep', 'm-missing': 'Drop', 'm-other-missing': 'KeepOther' },
        })
        const removed = pruneMissingMessageRefs(chat, ['m-missing'])
        expect(removed).toBe(3)
        expect(chat.bookmarks).toEqual(['m1', 'm-other-missing'])
        expect(chat.bookmarkNames).toEqual({ m1: 'Keep', 'm-other-missing': 'KeepOther' })
        expect(chat.hypaV3Data?.summaries[0].chatMemos).toEqual([null, 'm1', 'm2'])
    })

    it('reissueConflictingMessageIds keeps the first duplicate intact and reissues subsequent colliding copies', () => {
        const chat = makeChat({
            message: [
                { role: 'user', data: 'm0', chatId: 'm0' },
                { role: 'char', data: 'server-copy', chatId: 'dup-1' },
                { role: 'char', data: 'local-copy', chatId: 'dup-1' },
            ],
        })
        let seq = 0
        const reissued = reissueConflictingMessageIds(chat, ['dup-1'], () => `fresh-${++seq}`)
        expect(reissued).toEqual(['fresh-1'])
        expect(chat.message.map((m) => m.chatId)).toEqual(['m0', 'dup-1', 'fresh-1'])
        expect(chat.message[1].data).toBe('server-copy')
        expect(chat.message[2].data).toBe('local-copy')
    })

    it('reissueConflictingMessageIds reissues a unique colliding message and remaps its metadata refs', () => {
        const chat = makeChat({
            message: [
                { role: 'user', data: 'm0', chatId: 'm0' },
                { role: 'char', data: 'local-diverged', chatId: 'dup-single' },
            ],
            bookmarks: ['m0', 'dup-single'],
            bookmarkNames: { 'dup-single': 'Pinned Reply' },
            hypaV3Data: {
                summaries: [{ text: 's', chatMemos: [null as any, 'dup-single'], isImportant: false }],
            },
        })
        const reissued = reissueConflictingMessageIds(chat, ['dup-single'], () => 'fresh-single')
        expect(reissued).toEqual(['fresh-single'])
        expect(chat.message[1].chatId).toBe('fresh-single')
        expect(chat.bookmarks).toEqual(['m0', 'fresh-single'])
        expect(chat.bookmarkNames).toEqual({ 'fresh-single': 'Pinned Reply' })
        expect(chat.hypaV3Data?.summaries[0].chatMemos).toEqual([null, 'fresh-single'])
    })
})

describe('chatConflictRecovery orchestrated actions', () => {
    it('repairChatSyncConflictInPlace uses scoped clearChatDeltaConflictTracking for unresolved-ref', async () => {
        const chat = makeChat()
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0 }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })
        recordChatSyncConflict({
            chaId: 'char-1',
            chatId: 'chat-1',
            kind: 'unresolved-ref',
            conflictIds: [],
            missingRefIds: ['m-missing'],
            message: 'unresolved',
            detectedAt: 100,
        })
        mocks.flushSaves.mockImplementationOnce(async () => {
            clearChatSyncConflict({ chaId: 'char-1', chatId: 'chat-1' })
            return true
        })

        const ok = await repairChatSyncConflictInPlace({ chaId: 'char-1', chatId: 'chat-1' })
        expect(ok).toBe(true)
        expect(chat.bookmarks).toEqual(['m1'])
        expect(mocks.clearChatDeltaConflictTracking).toHaveBeenCalledWith('char-1', 'chat-1', {
            missingRefIds: ['m-missing'],
        })
        expect(get(chatSyncConflicts).size).toBe(0)
        expect(mocks.trackChatForSave).toHaveBeenCalledWith('char-1', 'chat-1')
        expect(mocks.flushSaves).toHaveBeenCalledWith({ persistOnDisk: true })
        expect(mocks.notifySuccess).toHaveBeenCalledTimes(1)
    })

    it('keeps the conflict visible and does not report success when repair fails to save', async () => {
        const chat = makeChat()
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0 }
        const target = { chaId: 'char-1', chatId: 'chat-1' }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })
        recordChatSyncConflict({
            ...target, kind: 'unresolved-ref', conflictIds: [], missingRefIds: ['m-missing'],
            message: 'unresolved', detectedAt: 100,
        })
        mocks.flushSaves.mockImplementationOnce(async () => {
            expect(get(chatSyncConflicts).size).toBe(1)
            return false
        })

        expect(await repairChatSyncConflictInPlace(target)).toBe(false)
        expect(get(chatSyncConflicts).size).toBe(1)
        expect(chat.bookmarks).toEqual(['m1'])
        expect(mocks.notifySuccess).not.toHaveBeenCalled()
    })

    it('saveConflictCopyAndResync remaps bookmarks and hypaV3 summaries in copy, reloads original, and respects mutationBlocked', async () => {
        const chat = makeChat({
            bookmarks: ['m1', 'm2'],
            bookmarkNames: { m1: 'B1', m2: 'B2' },
            hypaV3Data: {
                summaries: [{ text: 'sum', chatMemos: [null as any, 'm1', 'm2'], isImportant: false }],
            },
        })
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0 }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })

        // Guarded when mutationBlocked is true
        mocks.mutationBlocked.mockReturnValueOnce(true)
        expect(await saveConflictCopyAndResync({ chaId: 'char-1', chatId: 'chat-1' })).toBe(false)
        expect(char.chats).toHaveLength(1)
        expect(mocks.forceReloadChatFromServer).not.toHaveBeenCalled()

        // Succeeds when unlocked
        const ok = await saveConflictCopyAndResync({ chaId: 'char-1', chatId: 'chat-1' })
        expect(ok).toBe(true)
        expect(char.chats).toHaveLength(2)

        const copy = char.chats[0]
        expect(copy.id).not.toBe('chat-1')
        expect(copy.name).toBe('Main Chat (Conflict Copy)')
        const newIds = copy.message.map((m) => m.chatId!)
        expect(newIds[0]).not.toBe('m1')
        expect(newIds[1]).not.toBe('m2')
        // W5 Guardrail 1D#2: bookmarks, bookmarkNames, and hypaV3Data chatMemos remapped to new IDs
        expect(copy.bookmarks).toEqual([newIds[0], newIds[1]])
        expect(copy.bookmarkNames).toEqual({ [newIds[0]]: 'B1', [newIds[1]]: 'B2' })
        expect(copy.hypaV3Data?.summaries[0].chatMemos).toEqual([null, newIds[0], newIds[1]])

        expect(mocks.forceReloadChatFromServer).toHaveBeenCalledWith('char-1', 'chat-1', expect.any(Function))
        expect(mocks.flushSaves).toHaveBeenCalledWith({
            persistOnDisk: true, deferredChat: { chaId: 'char-1', chatId: 'chat-1' },
        })
        expect(mocks.flushSaves.mock.invocationCallOrder[0]).toBeLessThan(mocks.forceReloadChatFromServer.mock.invocationCallOrder[0])
        expect(mocks.trackChatForSave).toHaveBeenCalledWith('char-1', copy.id)
        expect(mocks.trackCharacterForSave).toHaveBeenCalledWith('char-1')
        expect(mocks.showConversation).toHaveBeenCalledWith({ chaId: 'char-1', chatId: copy.id })
    })

    it('keeps the original when the copy fails and reuses that copy on retry', async () => {
        const chat = makeChat()
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0 }
        const target = { chaId: 'char-1', chatId: 'chat-1' }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })
        mocks.flushSaves.mockResolvedValueOnce(false)

        expect(await saveConflictCopyAndResync(target)).toBe(false)
        expect(mocks.forceReloadChatFromServer).not.toHaveBeenCalled()
        expect(mocks.showConversation).not.toHaveBeenCalled()
        expect(mocks.notifySuccess).not.toHaveBeenCalled()
        expect(char.chats[1]).toBe(chat)
        expect(char.chats[char.chatPage]).toBe(chat)
        const copy = char.chats[0]

        expect(await saveConflictCopyAndResync(target)).toBe(true)
        expect(char.chats).toHaveLength(2)
        expect(char.chats[0]).toBe(copy)
    })

    it('keeps an edit made during the server read', async () => {
        const chat = makeChat()
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0 }
        const target = { chaId: 'char-1', chatId: 'chat-1' }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })
        mocks.forceReloadChatFromServer.mockImplementationOnce(async (_chaId, _chatId, canReplace) => {
            chat.message[0].data = 'newer edit'
            return canReplace?.() ?? true
        })

        expect(await saveConflictCopyAndResync(target)).toBe(false)
        expect(char.chats[0].message[0].data).toBe('hello')
        expect(chat.message[0].data).toBe('newer edit')
        expect(mocks.notifySuccess).not.toHaveBeenCalled()
    })

    it('finishes recovery without opening the copy after navigation', async () => {
        const chat = makeChat()
        const otherChat = makeChat({ id: 'chat-2' })
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat, otherChat], chatPage: 0 }
        const target = { chaId: 'char-1', chatId: 'chat-1' }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })
        mocks.forceReloadChatFromServer.mockImplementationOnce(async (_chaId, _chatId, canReplace) => {
            char.chatPage = char.chats.indexOf(otherChat)
            mocks.getChatNavigationToken.mockReturnValue(1)
            return canReplace?.() ?? true
        })

        expect(await saveConflictCopyAndResync(target)).toBe(true)
        expect(char.chats[char.chatPage]).toBe(otherChat)
        expect(mocks.showConversation).not.toHaveBeenCalled()
        expect(mocks.notifySuccess).toHaveBeenCalled()
    })

    it('exportConflictedChatBackup downloads risuChat v2 JSON and respects mutationBlocked', async () => {
        const chat = makeChat()
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0, chatFolders: [] }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })

        mocks.mutationBlocked.mockReturnValueOnce(true)
        expect(await exportConflictedChatBackup({ chaId: 'char-1', chatId: 'chat-1' })).toBe(false)
        expect(mocks.downloadFile).not.toHaveBeenCalled()

        expect(await exportConflictedChatBackup({ chaId: 'char-1', chatId: 'chat-1' })).toBe(true)
        expect(mocks.downloadFile).toHaveBeenCalledTimes(1)
        const [filename, bytes] = mocks.downloadFile.mock.calls[0] as unknown as [string, Uint8Array]
        expect(filename).toMatch(/\.json$/)
        const decoded = JSON.parse(new TextDecoder().decode(bytes))
        expect(decoded.type).toBe('risuChat')
        expect(decoded.ver).toBe(2)
        expect(decoded.data.id).toBe('chat-1')
    })

    it('retryChatSyncConflict waits for a confirmed save and preserves newer conflicts', async () => {
        const chat = makeChat()
        const char = { chaId: 'char-1', name: 'Alice', chats: [chat], chatPage: 0 }
        mocks.resolveChatTarget.mockReturnValue({ char, chat, charIdx: 0, chatIdx: 0 })
        recordChatSyncConflict({
            chaId: 'char-1',
            chatId: 'chat-1',
            kind: 'retry-exhausted',
            conflictIds: [],
            missingRefIds: [],
            message: 'exhausted',
            detectedAt: 100,
        })

        const target = { chaId: 'char-1', chatId: 'chat-1' }
        mocks.flushSaves.mockImplementationOnce(async () => {
            expect(get(chatSyncConflicts).size).toBe(1)
            recordChatSyncConflict({
                ...target, kind: 'unresolved-ref', conflictIds: [], missingRefIds: ['new-missing'],
                message: 'newer conflict', detectedAt: 200,
            })
            return true
        })
        expect(await retryChatSyncConflict(target)).toBe(false)
        expect([...get(chatSyncConflicts).values()][0].message).toBe('newer conflict')
        mocks.flushSaves.mockImplementationOnce(async () => {
            clearChatSyncConflict(target)
            return true
        })
        expect(await retryChatSyncConflict(target)).toBe(true)
        expect(get(chatSyncConflicts).size).toBe(0)
        expect(mocks.trackChatForSave).toHaveBeenCalledWith('char-1', 'chat-1')
        expect(mocks.flushSaves).toHaveBeenCalledWith({ persistOnDisk: true })
    })
})
