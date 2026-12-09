// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import { mount, tick, unmount } from 'svelte'
import { languageEnglish } from 'src/lang/en'

const testState = vi.hoisted(() => ({
    db: {
        language: 'en',
        characters: [] as any[],
    } as any,
}))

const alertConfirmMock = vi.hoisted(() => vi.fn(async (_msg?: string) => true))
const openChatTargetMock = vi.hoisted(() => vi.fn(async () => 'shown'))
const flushSavesMock = vi.hoisted(() => vi.fn(async () => true))
const trackCharacterForSaveMock = vi.hoisted(() => vi.fn())
const removeChatDraftMock = vi.hoisted(() => vi.fn())

vi.mock('@lucide/svelte', () => {
    const NoopIcon = () => {}
    return {
        Activity: NoopIcon,
        AlertTriangle: NoopIcon,
        Mail: NoopIcon,
        XIcon: NoopIcon,
    }
})

vi.mock('src/ts/storage/database.svelte', () => ({
    getDatabase: () => testState.db,
    setDatabase: (db: any) => { testState.db = db },
    getCurrentCharacter: () => testState.db.characters?.[0],
    getCurrentChat: () => testState.db.characters?.[0]?.chats?.[0],
}))

vi.mock('src/ts/stores.svelte', async () => {
    const { writable } = await import('svelte/store')
    return {
        DBState: {
            get db() { return testState.db },
            set db(v: any) { testState.db = v },
        },
        activityPanelOpen: writable(false),
        selectedCharID: writable(0),
        chatDeselected: writable(false),
        DynamicGUI: writable(false),
        sideBarStore: writable(false),
        MobileSideBar: writable(0),
        MobileGUIStack: writable(0),
        settingsOpen: writable(false),
        openCharacterManager: writable(false),
        openModuleListStore: writable(false),
        openPresetList: writable(false),
        openModelPresetList: writable(false),
        openModelProfileBrowser: writable(false),
        openPersonaList: writable(false),
        personaSelectCallback: writable(null),
        openMemoryPresetList: writable(false),
        memoryPresetSelectCallback: writable(null),
        openThemePresetList: writable(false),
        bookmarkListOpen: writable(false),
        hypaV3ModalOpen: writable(false),
        folderSettingsTarget: writable(null),
        presetSelectCallback: writable(null),
        modelPresetSelectCallback: writable(null),
        alertStore: writable({ type: 'none', msg: '' }),
        OpenRealmStore: writable(false),
        PlaygroundStore: writable(0),
        QuickSettings: { open: false, index: 0 },
        SafeModeStore: writable(false),
    }
})

vi.mock('src/ts/process/memory/memoryPresets', () => ({
    setChatMemoryPreset: vi.fn(),
    getMemoryPreset: vi.fn(() => null),
}))

vi.mock('src/ts/alert', () => ({
    alertConfirm: alertConfirmMock,
    alertClear: vi.fn(),
    alertMd: vi.fn(),
    alertSelect: vi.fn(),
    alertWait: vi.fn(),
    doingAlert: vi.fn(() => false),
    notifyError: vi.fn(),
    notifyInfo: vi.fn(),
    notifySuccess: vi.fn(),
    notifyWarning: vi.fn(),
}))

vi.mock('src/ts/characters', () => ({
    openChatTarget: openChatTargetMock,
    changeChar: vi.fn(),
    deselectCharacter: vi.fn(),
}))

vi.mock('src/ts/globalApi.svelte', () => ({
    changeChatTo: vi.fn(),
    createChatCopyName: (base: string, suffix: string) => `${base} (${suffix})`,
    downloadFile: vi.fn(async () => {}),
    flushSaves: flushSavesMock,
    requestImmediateSave: vi.fn(async () => {}),
    trackCharacterForSave: trackCharacterForSaveMock,
    trackChatForSave: vi.fn(),
    saveAsset: vi.fn(),
    forageStorage: { isAccount: false },
}))

vi.mock('src/ts/storage/chatDraft', () => ({
    loadChatDraft: vi.fn(async () => null),
    loadSubmittedDrafts: vi.fn(async () => []),
    removeCopiedSubmittedDrafts: vi.fn(async () => []),
    flushChatDraft: vi.fn(),
    removeChatDraft: removeChatDraftMock,
}))

vi.mock('src/ts/process/request/jobRecovery', () => ({
    releaseJobsForDeletedChat: vi.fn(async () => {}),
}))

vi.mock('src/ts/process/index.svelte', () => ({
    sendChat: vi.fn(async () => false),
}))

vi.mock('src/ts/gui/colorscheme', () => ({
    updateTextThemeAndCSS: vi.fn(),
}))

vi.mock('src/ts/routing', () => ({
    openSettings: vi.fn(),
    SettingsRoute: { System: 0 },
    SystemTab: { RequestLogs: 0 },
}))

vi.mock('src/ts/storage/chatStorage', async () => {
    const { writable } = await import('svelte/store')
    return {
        chatLoadFailures: writable(new Map()),
        clearChatDeltaConflictTracking: vi.fn(),
        forceReloadChatFromServer: vi.fn(async () => true),
    }
})

import { DBState, activityPanelOpen, selectedCharID } from 'src/ts/stores.svelte'
import {
    endAllGenerations,
    endGeneration,
    generationStates,
    markStopFailed,
    registerAbort,
    requestStop,
    startGeneration,
} from 'src/ts/process/generationState'
import {
    markAllRepliesViewed,
    recordReplyReady,
    resetReplyActivity,
    totalUnreadChats,
    unreadReplies,
} from 'src/ts/status/replyActivity'
import {
    chatSyncConflicts,
    recordChatSyncConflict,
    resetChatSyncConflicts,
} from 'src/ts/status/chatSyncConflict'
import {
    clearStatus,
    endStatus,
    markPhase,
    requestStatuses,
    startStatus,
    type RequestStatusEntry,
} from 'src/ts/status/requestStatus'
import { hotkeyMatches } from 'src/ts/hotkey'
import { loadChatDraft } from 'src/ts/storage/chatDraft'
import { getComposerDraft, resetComposerDrafts } from 'src/lib/ChatScreens/composerDraft.svelte'
import { createActivitySnapshot, diffActivityAnnouncements } from './activityAnnouncer'
import {
    deleteConversation,
    selectNextAttentionTarget,
} from './conversationActivity'
import ConversationActivityPanel from './ConversationActivityPanel.svelte'

const mounted: unknown[] = []

function setupDb() {
    testState.db = {
        language: 'en',
        characters: [
            {
                chaId: 'char-a',
                name: 'Alice',
                chatPage: 0,
                chats: [
                    { id: 'chat-a1', name: 'Room A1', message: [], note: '', localLore: [], fmIndex: -1 },
                    { id: 'chat-a2', name: 'Room A2', message: [], note: '', localLore: [], fmIndex: -1 },
                ],
            },
            {
                chaId: 'char-b',
                name: 'Bob',
                chatPage: 0,
                chats: [
                    { id: 'chat-b1', name: 'Room B1', message: [], note: '', localLore: [], fmIndex: -1 },
                ],
            },
        ],
    } as any
    DBState.db = testState.db
    selectedCharID.set(0)
}

function makeStatusEntry(overrides: Partial<RequestStatusEntry> & Pick<RequestStatusEntry, 'id' | 'phase'>): RequestStatusEntry {
    return {
        kind: 'main',
        label: 'gpt',
        startedAt: 10,
        lastChunkAt: 10,
        responseTokens: 0,
        thinkingTokens: 0,
        tokPerSec: 0,
        badges: [],
        thinkingText: '',
        responseText: '',
        textDirty: false,
        tokenSamples: [],
        ...overrides,
    }
}

function clearAllStatuses() {
    for (const id of [...get(requestStatuses).keys()]) {
        clearStatus(id)
    }
}

beforeEach(() => {
    setupDb()
    resetReplyActivity()
    resetChatSyncConflicts()
    resetComposerDrafts()
    clearAllStatuses()
    endAllGenerations()
    for (const [k] of [...get(generationStates)]) endGeneration(k)
    activityPanelOpen.set(false)
    vi.clearAllMocks()
    alertConfirmMock.mockResolvedValue(true)
    openChatTargetMock.mockResolvedValue('shown')
    flushSavesMock.mockResolvedValue(true)
})

afterEach(async () => {
    activityPanelOpen.set(false)
    await tick()
    for (const comp of mounted.splice(0)) {
        await unmount(comp as never)
    }
    document.body.replaceChildren()
    resetReplyActivity()
    resetChatSyncConflicts()
    resetComposerDrafts()
    clearAllStatuses()
    for (const [k] of [...get(generationStates)]) endGeneration(k)
})

describe('selectNextAttentionTarget & hotkeyMatches', () => {
    it('prioritizes oldest unread -> oldest conflict -> stalled/failed -> round-robin running', () => {
        const unread = new Map([
            ['char-b\0chat-b1', { chaId: 'char-b', chatId: 'chat-b1', runId: 'r2', messageId: 'm2', completedAt: 200 }],
            ['char-a\0chat-a2', { chaId: 'char-a', chatId: 'chat-a2', runId: 'r1', messageId: 'm1', completedAt: 100 }],
        ])
        const conflicts = new Map([
            ['char-b\0chat-b1', {
                chaId: 'char-b',
                chatId: 'chat-b1',
                kind: 'conflicting-append' as const,
                conflictIds: ['x'],
                missingRefIds: [],
                message: 'conflict',
                detectedAt: 50,
            }],
        ])
        const statuses = new Map<string, RequestStatusEntry>([
            ['g-stalled', makeStatusEntry({
                id: 'g-stalled',
                phase: 'stalled',
                chaId: 'char-a',
                chatId: 'chat-a1',
            })],
        ])
        const generations = new Map([
            ['chat-a1', { generationId: 'g1', charId: 'char-a', kind: 'live' as const, startedAt: 10 }],
            ['chat-b1', { generationId: 'g2', charId: 'char-b', kind: 'live' as const, startedAt: 20 }],
        ])

        // 1. Oldest unread wins
        expect(selectNextAttentionTarget({ unread, conflicts, statuses, generations })).toEqual({
            chaId: 'char-a',
            chatId: 'chat-a2',
        })

        // 2. Without unread, oldest conflict wins
        expect(selectNextAttentionTarget({ unread: new Map(), conflicts, statuses, generations })).toEqual({
            chaId: 'char-b',
            chatId: 'chat-b1',
        })

        // 3. Without unread/conflict, stalled/failed status wins
        expect(selectNextAttentionTarget({ unread: new Map(), conflicts: new Map(), statuses, generations })).toEqual({
            chaId: 'char-a',
            chatId: 'chat-a1',
        })

        // 4. Round-robin past current running chat
        expect(
            selectNextAttentionTarget({
                unread: new Map(),
                conflicts: new Map(),
                statuses: new Map(),
                generations,
                current: { chaId: 'char-a', chatId: 'chat-a1' },
            }),
        ).toEqual({ chaId: 'char-b', chatId: 'chat-b1' })
    })

    it('hotkeyMatches never mutates hotkey objects and rejects empty key', () => {
        const hotkey = Object.freeze({ action: 'activityPanel', key: 'a', ctrl: true, alt: true }) as any
        const ev = new KeyboardEvent('keydown', { key: 'A', ctrlKey: true, altKey: true, shiftKey: false })
        expect(hotkeyMatches(hotkey, ev)).toBe(true)

        const unbound = Object.freeze({ action: 'nextUnreadChat', key: '' }) as any
        expect(hotkeyMatches(unbound, new KeyboardEvent('keydown', { key: '' }))).toBe(false)
    })
})

describe('background stop retry flow & live announcer diffing', () => {
    it('markStopFailed re-enables requestStop for a background generation', () => {
        const ac = new AbortController()
        registerAbort('chat-b1', ac)
        startGeneration('chat-b1', 'gen-bg', 'background', 'char-b', 'run-bg')

        expect(requestStop({ chatKey: 'chat-b1', generationId: 'gen-bg' })).toBe('requested')
        expect(requestStop({ chatKey: 'chat-b1', generationId: 'gen-bg' })).toBe('alreadyStopping')

        markStopFailed('chat-b1', 'gen-bg')
        expect(get(generationStates).get('chat-b1')?.stopFailedAt).toBeTypeOf('number')

        // Retry stop succeeds and clears stopFailedAt
        expect(requestStop({ chatKey: 'chat-b1', generationId: 'gen-bg' })).toBe('requested')
        expect(get(generationStates).get('chat-b1')?.stopFailedAt).toBeUndefined()
    })

    it('diffActivityAnnouncements emits only on discrete transitions and suppresses active chat reply', () => {
        const labels = {
            announceReplyReady: languageEnglish.requestStatus.announceReplyReady,
            announceStalled: languageEnglish.requestStatus.announceStalled,
            announceFailed: languageEnglish.requestStatus.announceFailed,
            announceConflict: languageEnglish.requestStatus.announceConflict,
            fallbackCharacter: 'Character',
            fallbackChat: 'Chat',
        }
        const empty = createActivitySnapshot(new Map(), new Map(), new Map())

        const unread = new Map([
            ['char-a\0chat-a1', { chaId: 'char-a', chatId: 'chat-a1', runId: 'r1', messageId: 'm1', completedAt: 10 }],
            ['char-b\0chat-b1', { chaId: 'char-b', chatId: 'chat-b1', runId: 'r2', messageId: 'm2', completedAt: 20 }],
        ])
        const conflicts = new Map([
            ['char-b\0chat-b1', {
                chaId: 'char-b',
                chatId: 'chat-b1',
                kind: 'unresolved-ref' as const,
                conflictIds: [],
                missingRefIds: ['m9'],
                message: 'conflict',
                detectedAt: 30,
            }],
        ])
        const statuses = new Map<string, RequestStatusEntry>([
            ['s1', makeStatusEntry({
                id: 's1',
                phase: 'stalled',
                startedAt: 1,
                lastChunkAt: 1,
                chaId: 'char-a',
                chatId: 'chat-a2',
            })],
        ])

        const first = diffActivityAnnouncements(
            empty,
            {
                unread,
                conflicts,
                statuses,
                activeTarget: { chaId: 'char-a', chatId: 'chat-a1' },
                resolveNames: (t) => ({ character: t.chaId === 'char-a' ? 'Alice' : 'Bob', chat: t.chatId }),
            },
            labels,
        )
        // Active chat reply (char-a/chat-a1) is suppressed; background reply (char-b/chat-b1) announced politely
        expect(first.polite).toEqual(['New reply ready in Bob · chat-b1'])
        expect(first.assertive).toContain('Response stalled in Alice · chat-a2')
        expect(first.assertive).toContain('Sync conflict requires attention in Bob · chat-b1')

        // Re-running with identical state produces zero duplicate announcements
        const second = diffActivityAnnouncements(
            first.snapshot,
            {
                unread,
                conflicts,
                statuses,
                activeTarget: { chaId: 'char-a', chatId: 'chat-a1' },
                resolveNames: (t) => ({ character: t.chaId === 'char-a' ? 'Alice' : 'Bob', chat: t.chatId }),
            },
            labels,
        )
        expect(second.polite).toEqual([])
        expect(second.assertive).toEqual([])
    })

    it('markAllRepliesViewed clears all unread receipts and prevents replay resurrection', () => {
        const r1 = { chaId: 'char-a', chatId: 'chat-a1', runId: 'run-1', messageId: 'm1', completedAt: 10 }
        const r2 = { chaId: 'char-b', chatId: 'chat-b1', runId: 'run-2', messageId: 'm2', completedAt: 20 }
        recordReplyReady(r1)
        recordReplyReady(r2)
        expect(get(totalUnreadChats)).toBe(2)

        markAllRepliesViewed()
        expect(get(totalUnreadChats)).toBe(0)

        recordReplyReady(r1)
        recordReplyReady(r2)
        expect(get(totalUnreadChats)).toBe(0)
    })
})

describe('deleteConversation draft warning & cleanup', () => {
    it('warns about a persisted draft even when the chat has not been opened this session', async () => {
        const target = { chaId: 'char-a', chatId: 'chat-a2' }
        vi.mocked(loadChatDraft).mockResolvedValueOnce({ m: 'Unopened draft', t: '' })
        alertConfirmMock.mockResolvedValueOnce(false)

        await deleteConversation(target)

        expect(alertConfirmMock).toHaveBeenCalledWith(expect.stringContaining(languageEnglish.requestStatus.deleteWithDraftWarning))
        expect(loadChatDraft).toHaveBeenCalledWith(target.chaId, target.chatId)
        expect(DBState.db.characters[0].chats[1].id).toBe(target.chatId)
        expect(removeChatDraftMock).not.toHaveBeenCalled()
    })

    it('checks whether the chat became busy while the persisted draft was loading', async () => {
        const target = { chaId: 'char-a', chatId: 'chat-a2' }
        vi.mocked(loadChatDraft).mockImplementationOnce(async () => {
            startGeneration(target.chatId, 'gen-new', 'live', target.chaId, 'run-new')
            return { m: 'Unopened draft', t: '' }
        })

        await deleteConversation(target)

        expect(alertConfirmMock).not.toHaveBeenCalled()
        expect(DBState.db.characters[0].chats[1].id).toBe(target.chatId)
        expect(removeChatDraftMock).not.toHaveBeenCalled()
    })

    it('warns about an attachment-only draft in an unopened chat', async () => {
        vi.mocked(loadChatDraft).mockResolvedValueOnce({ m: '', t: '', files: ['saved-image'] })
        alertConfirmMock.mockResolvedValueOnce(false)

        await deleteConversation({ chaId: 'char-a', chatId: 'chat-a2' })

        expect(alertConfirmMock).toHaveBeenCalledWith(expect.stringContaining(languageEnglish.requestStatus.deleteWithDraftWarning))
        expect(flushSavesMock).not.toHaveBeenCalled()
    })

    it('keeps the draft when a chat deletion is not confirmed', async () => {
        const target = { chaId: 'char-a', chatId: 'chat-a2' }
        const draft = getComposerDraft(target.chaId, target.chatId)
        draft.setText('Unfinished message')
        flushSavesMock.mockResolvedValueOnce(false)

        await deleteConversation(target)

        expect(trackCharacterForSaveMock).toHaveBeenCalledWith(target.chaId)
        expect(flushSavesMock).toHaveBeenCalledTimes(1)
        expect(removeChatDraftMock).not.toHaveBeenCalled()
        expect(draft.text).toBe('Unfinished message')
    })

    it('keeps the draft if the chat is still present in an archive after saving', async () => {
        const target = { chaId: 'char-a', chatId: 'chat-a2' }
        flushSavesMock.mockImplementationOnce(async () => {
            DBState.db.nodeOnlyArchivedCharacters = [{ chaId: target.chaId, chatIds: [target.chatId] }] as typeof DBState.db.nodeOnlyArchivedCharacters
            return true
        })

        await deleteConversation(target)

        expect(removeChatDraftMock).not.toHaveBeenCalled()
    })

    it('warns when deleting a chat with an unsent draft and cleans up unread, conflict, and draft state', async () => {
        const draft = getComposerDraft('char-a', 'chat-a2')
        draft.setText('Unfinished message')
        recordReplyReady({ chaId: 'char-a', chatId: 'chat-a2', runId: 'r-del', messageId: 'm-del', completedAt: 10 })
        recordChatSyncConflict({
            chaId: 'char-a',
            chatId: 'chat-a2',
            kind: 'conflicting-append',
            conflictIds: ['c1'],
            missingRefIds: [],
            message: 'conflict',
            detectedAt: 10,
        })

        await deleteConversation({ chaId: 'char-a', chatId: 'chat-a2' })

        expect(alertConfirmMock).toHaveBeenCalledTimes(1)
        expect(alertConfirmMock.mock.calls[0][0]).toContain(languageEnglish.requestStatus.deleteWithDraftWarning)
        expect(get(unreadReplies).size).toBe(0)
        expect(get(chatSyncConflicts).size).toBe(0)
        expect(removeChatDraftMock).toHaveBeenCalledWith('char-a', 'chat-a2')
        expect(flushSavesMock.mock.invocationCallOrder[0]).toBeLessThan(removeChatDraftMock.mock.invocationCallOrder[0])
    })
})

describe('ConversationActivityPanel UI telemetry, bulk mark-all-read & keyboard nav', () => {
    it('renders telemetry, retry-stop, bulk mark-all-read, and handles Arrow/digit navigation', async () => {
        // 1. Background generation with stalled telemetry + stopFailedAt
        const ac = new AbortController()
        registerAbort('chat-a1', ac)
        startGeneration('chat-a1', 'gen-stalled', 'background', 'char-a', 'run-stalled')
        const now = Date.now()
        startStatus('gen-stalled', {
            kind: 'main',
            label: 'claude-sonnet',
            chaId: 'char-a',
            chatId: 'chat-a1',
            now,
        })
        requestStatuses.update((m) => {
            const next = new Map(m)
            const cur = next.get('gen-stalled')!
            next.set('gen-stalled', { ...cur, responseTokens: 420, tokPerSec: 38 })
            return next
        })
        markPhase('gen-stalled', 'stalled', now + 5000)
        markStopFailed('chat-a1', 'gen-stalled')

        // 2. Two unread replies
        recordReplyReady({ chaId: 'char-a', chatId: 'chat-a2', runId: 'r-a2', messageId: 'm1', completedAt: 100 })
        recordReplyReady({ chaId: 'char-b', chatId: 'chat-b1', runId: 'r-b1', messageId: 'm2', completedAt: 200 })

        // 3. Failed status without active generation
        startStatus('gen-fail', {
            kind: 'main',
            label: 'gpt',
            chaId: 'char-b',
            chatId: 'chat-b1',
            now,
        })
        endStatus('gen-fail', 'failed', { now: now + 1000, error: 'Rate limit' })

        activityPanelOpen.set(true)
        const target = document.createElement('div')
        document.body.appendChild(target)
        const comp = mount(ConversationActivityPanel, { target })
        mounted.push(comp)

        await tick()
        await new Promise((r) => setTimeout(r, 20))
        await tick()

        const dialog = document.querySelector<HTMLElement>('#conversation-activity-dialog')
        expect(dialog).not.toBeNull()
        expect(dialog?.textContent).toContain(languageEnglish.requestStatus.needsAttention)
        expect(dialog?.textContent).toContain(languageEnglish.requestStatus.retryStop)
        expect(dialog?.textContent).toContain('out 420')
        expect(dialog?.textContent).toContain(languageEnglish.requestStatus.markAllRead)

        // Keyboard ArrowDown / ArrowUp / Home / End focus movement
        const region = dialog!.querySelector<HTMLElement>('[role="region"]')!
        const openButtons = Array.from(region.querySelectorAll<HTMLButtonElement>('[data-activity-open]'))
        expect(openButtons.length).toBeGreaterThanOrEqual(2)

        openButtons[0].focus()
        region.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }))
        expect(document.activeElement).toBe(openButtons[1])

        region.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }))
        expect(document.activeElement).toBe(openButtons[0])

        region.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }))
        expect(document.activeElement).toBe(openButtons[openButtons.length - 1])

        // Digit '1' quick-jumps to first row
        region.dispatchEvent(new KeyboardEvent('keydown', { key: '1', bubbles: true }))
        await tick()
        expect(openChatTargetMock).toHaveBeenCalled()

        // Mark all read clears both unread replies
        const markAllBtn = Array.from(dialog!.querySelectorAll<HTMLButtonElement>('button')).find(
            (b) => b.textContent?.trim() === languageEnglish.requestStatus.markAllRead,
        )
        expect(markAllBtn).toBeDefined()
        markAllBtn!.click()
        await tick()
        expect(get(totalUnreadChats)).toBe(0)
    })
})
