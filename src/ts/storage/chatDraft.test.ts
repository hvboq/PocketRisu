import { describe, test, expect, vi, beforeEach } from 'vitest'

// In-memory forage stub. `setItemDelay` lets a save be made slower than a
// following remove (so the ordering test fails loudly if writes ever run
// concurrently again); `setItemThrowsAfterStore` simulates a write the server
// commits but whose response is lost.
const { mockStore, mockState } = vi.hoisted(() => ({
    mockStore: new Map<string, Uint8Array>(),
    mockState: {
        setItemDelay: 0,
        setItemThrowsAfterStore: false,
        offline: false,
        keysUnavailable: false,
        afterKeySnapshot: undefined as (() => Promise<void>) | undefined,
    },
}))

vi.mock('../globalApi.svelte', () => ({
    forageStorage: {
        async keys(prefix = '') {
            if (mockState.keysUnavailable) throw new Error('list request dropped')
            const keys = [...mockStore.keys()].filter((k) => k.startsWith(prefix))
            const afterKeySnapshot = mockState.afterKeySnapshot
            mockState.afterKeySnapshot = undefined
            await afterKeySnapshot?.()
            return keys
        },
        async setItem(key: string, value: Uint8Array) {
            if (mockState.setItemDelay) await new Promise((r) => setTimeout(r, mockState.setItemDelay))
            if (mockState.offline) throw new Error('request dropped')
            mockStore.set(key, value) // server commits
            if (mockState.setItemThrowsAfterStore) throw new Error('response lost') // ...but the response is dropped
        },
        async getItem(key: string) {
            if (mockState.offline) throw new Error('request dropped')
            return mockStore.get(key) ?? null
        },
        async removeItem(key: string) {
            if (mockState.offline) throw new Error('request dropped')
            mockStore.delete(key)
        },
    },
}))

const {
    loadChatDraft,
    flushChatDraft,
    removeChatDraft,
    sweepOrphanDrafts,
    chatDraftKey,
    saveSubmittedDraft,
    getDraftAttachmentIds,
    loadSubmittedDrafts,
    removeCopiedSubmittedDrafts,
} = await import('./chatDraft')

beforeEach(() => {
    mockStore.clear()
    sessionStorage.clear()
    mockState.setItemDelay = 0
    mockState.setItemThrowsAfterStore = false
    mockState.offline = false
    mockState.keysUnavailable = false
    mockState.afterKeySnapshot = undefined
})

// Each test uses a distinct character id so the module-level index cannot leak
// between cases.

describe('chatDraft write ordering', () => {
    test('reports whether the editor write was acknowledged and still accepts a retry', async () => {
        mockState.offline = true
        expect(await flushChatDraft('ack', 'c1', { m: 'draft', t: '', files: [] })).toBe(false)
        mockState.offline = false
        expect(await flushChatDraft('ack', 'c1', { m: 'draft recovered' })).toBe(true)
        expect(await loadChatDraft('ack', 'c1')).toEqual({ m: 'draft recovered', t: '' })
    })

    test('a delayed save cannot resurrect a draft a later remove deleted', async () => {
        mockState.setItemDelay = 50 // make the save land well after the remove would
        flushChatDraft('ser', 'c1', { m: 'hello', t: '' })
        removeChatDraft('ser', 'c1') // sent: must still win the race
        const loaded = await loadChatDraft('ser', 'c1') // drains the queue, then reads
        expect(loaded).toBeNull()
        expect(mockStore.has(chatDraftKey('ser', 'c1'))).toBe(false)
    })

    test('a sent chat can still hold a new draft afterwards', async () => {
        flushChatDraft('ser2', 'c1', { m: 'first', t: '' })
        removeChatDraft('ser2', 'c1') // message sent
        flushChatDraft('ser2', 'c1', { m: 'second', t: '' }) // user types again
        const loaded = await loadChatDraft('ser2', 'c1')
        expect(loaded).toEqual({ m: 'second', t: '' })
    })

    test('send removes a draft whose save response was lost (server has it, index does not)', async () => {
        mockState.setItemThrowsAfterStore = true
        flushChatDraft('lost', 'c1', { m: 'sent text', t: '' }) // server stores it, response dropped
        await new Promise((r) => setTimeout(r, 0)) // let the failed save settle (not indexed)
        mockState.setItemThrowsAfterStore = false
        expect(mockStore.has(chatDraftKey('lost', 'c1'))).toBe(true) // stale draft sits on the server
        removeChatDraft('lost', 'c1') // sent: must remove despite the missing index entry
        await loadChatDraft('lost', 'c1') // drain
        expect(mockStore.has(chatDraftKey('lost', 'c1'))).toBe(false)
    })
})

describe('sweepOrphanDrafts', () => {
    test('removes drafts whose chat is gone, keeps existing ones', async () => {
        flushChatDraft('keep', 'c1', { m: 'still here', t: '' })
        flushChatDraft('gone', 'c1', { m: 'orphan', t: '' })
        await loadChatDraft('keep', 'c1') // drain the saves
        await sweepOrphanDrafts(new Set([chatDraftKey('keep', 'c1')]))
        await loadChatDraft('keep', 'c1') // drain the sweep removes
        expect(mockStore.has(chatDraftKey('keep', 'c1'))).toBe(true)
        expect(mockStore.has(chatDraftKey('gone', 'c1'))).toBe(false)
    })

    test('drops orphaned editor and submission records from this tab even if listing fails', async () => {
        const prefix = 'pocketrisu:pending-draft:'
        const gone = chatDraftKey('gone-pending', 'c1')
        const keep = chatDraftKey('keep-pending', 'c1')
        sessionStorage.setItem(prefix + gone, JSON.stringify({ fileChanges: { 'orphan-editor': true } }))
        sessionStorage.setItem(prefix + gone + '/submitted/old', JSON.stringify({ files: ['orphan-submission'] }))
        sessionStorage.setItem(prefix + keep, JSON.stringify({ files: ['live-editor'] }))
        sessionStorage.setItem(prefix + keep + '/submitted/new', JSON.stringify({ files: ['live-submission'] }))
        mockState.keysUnavailable = true

        await sweepOrphanDrafts(new Set([keep]))

        expect(sessionStorage.getItem(prefix + gone)).toBeNull()
        expect(sessionStorage.getItem(prefix + gone + '/submitted/old')).toBeNull()
        mockState.keysUnavailable = false
        expect(await getDraftAttachmentIds()).toEqual(new Set(['live-editor', 'live-submission']))
    })

    test('includes an orphan whose draft write is already queued', async () => {
        mockState.setItemDelay = 30
        const saving = flushChatDraft('gone-during-write', 'c1', { m: 'orphan draft' })

        await sweepOrphanDrafts(new Set())

        expect(await saving).toBe(true)
        expect(mockStore.has(chatDraftKey('gone-during-write', 'c1'))).toBe(false)
    })
})

describe('chatDraft round trip', () => {
    test('removes the source only when the editor copy is in persistent storage', async () => {
        const recovered = { messageId: 'interrupted', m: 'old text', t: 'old translation', files: ['image'] }
        saveSubmittedDraft('restored-copy', 'c1', recovered)
        expect(await loadSubmittedDrafts('restored-copy', 'c1')).toEqual([recovered])
        const editor = { m: 'new text\n\nold text', t: 'old translation', files: ['image'], restoredSubmissionIds: ['interrupted'] }
        mockState.offline = true
        expect(await flushChatDraft('restored-copy', 'c1', editor)).toBe(false)
        mockState.offline = false
        expect(await removeCopiedSubmittedDrafts('restored-copy', 'c1', ['interrupted'])).toEqual([])
        expect(await loadSubmittedDrafts('restored-copy', 'c1')).toEqual([recovered])
        expect(await flushChatDraft('restored-copy', 'c1', editor)).toBe(true)
        expect(await removeCopiedSubmittedDrafts('restored-copy', 'c1', ['interrupted'])).toEqual(['interrupted'])
        expect(await loadSubmittedDrafts('restored-copy', 'c1')).toEqual([])
        expect(await loadChatDraft('restored-copy', 'c1')).toEqual(editor)
    })

    test('merges file edits, retains attachments on text changes and counts recoverable files', async () => {
        flushChatDraft('attached-draft', 'c1', { m: '', t: '', fileChanges: { image: true } })
        expect(await loadChatDraft('attached-draft', 'c1')).toEqual({ m: '', t: '', files: ['image'] })
        flushChatDraft('attached-draft', 'c1', { m: 'next text', t: '' })
        expect(await loadChatDraft('attached-draft', 'c1')).toEqual({ m: 'next text', t: '', files: ['image'] })
        flushChatDraft('attached-draft', 'c1', { fileChanges: { image: false, audio: true } })
        saveSubmittedDraft('attached-draft', 'c1', { messageId: 'sent-id', m: '', t: '', files: ['video'] })
        expect(await getDraftAttachmentIds()).toEqual(new Set(['audio', 'video']))
        removeChatDraft('attached-draft', 'c1')
        expect(await loadChatDraft('attached-draft', 'c1')).toBeNull()
    })

    test('protects an attachment saved after the reference scan listed draft keys', async () => {
        let resumeList!: () => void
        const listHeld = new Promise<void>(resolve => { resumeList = resolve })
        let snapshotTaken!: () => void
        const snapshotReady = new Promise<void>(resolve => { snapshotTaken = resolve })
        mockState.afterKeySnapshot = async () => {
            snapshotTaken()
            await listHeld
        }

        const scanning = getDraftAttachmentIds()
        await snapshotReady
        try {
            expect(await flushChatDraft('attached-mid-scan', 'c1', { fileChanges: { image: true } })).toBe(true)
            expect(sessionStorage.getItem('pocketrisu:pending-draft:' + chatDraftKey('attached-mid-scan', 'c1'))).toBeNull()
        } finally {
            resumeList()
        }
        expect(await scanning).toEqual(new Set(['image']))
    })

    test('reloads a submitted draft separately from the editable draft', async () => {
        const older = { messageId: 'send-id', m: 'sent text', t: 'sent translation' }
        const newer = { m: 'new draft', t: '' }
        mockState.offline = true
        saveSubmittedDraft('drafts-at-once', 'c1', older)
        await new Promise((r) => setTimeout(r, 0))

        mockState.offline = false
        flushChatDraft('drafts-at-once', 'c1', newer)
        await loadChatDraft('drafts-at-once', 'c1')
        vi.resetModules()
        const reloaded = await import('./chatDraft')
        expect(await reloaded.loadSubmittedDrafts('drafts-at-once', 'c1')).toEqual([older])
        expect(await reloaded.loadChatDraft('drafts-at-once', 'c1')).toEqual(newer)
        await sweepOrphanDrafts(new Set([chatDraftKey('drafts-at-once', 'c1')]))
        expect(await reloaded.loadSubmittedDrafts('drafts-at-once', 'c1')).toEqual([older])
    })

    test('replays a pending submission marker and drops it on a new edit', async () => {
        const draft = { m: 'sent message', t: 'sent translation', submittedMessageId: 'message-1' }
        mockState.offline = true
        flushChatDraft('reload-submitted', 'c1', draft)
        await new Promise((r) => setTimeout(r, 0))

        mockState.offline = false
        vi.resetModules()
        const reloaded = await import('./chatDraft')
        expect(await reloaded.loadChatDraft('reload-submitted', 'c1')).toEqual(draft)
        expect(await reloaded.loadChatDraft('reload-submitted', 'c1')).toEqual(draft)

        reloaded.flushChatDraft('reload-submitted', 'c1', { m: 'next draft', t: '' })
        expect(await reloaded.loadChatDraft('reload-submitted', 'c1')).toEqual({ m: 'next draft', t: '' })
    })

    test('replays an unfinished translation and an explicit clear alongside partial edits', async () => {
        const saved = { m: 'old main input', t: 'old source' }
        const key = chatDraftKey('reload-translation', 'c1')
        mockStore.set(key, new TextEncoder().encode(JSON.stringify(saved)))
        mockState.offline = true
        expect(await flushChatDraft('reload-translation', 'c1', { t: 'new source', needsInputTranslation: true })).toBe(false)
        expect(await flushChatDraft('reload-translation', 'c1', {
            m: 'old main input{{img::sticker}}', inputTranslationAppendFrom: 'old main input'.length,
        })).toBe(false)
        expect(await flushChatDraft('reload-translation', 'c1', { fileChanges: { image: true } })).toBe(false)

        mockState.offline = false
        vi.resetModules()
        const reloaded = await import('./chatDraft')
        expect(await reloaded.loadChatDraft('reload-translation', 'c1')).toEqual({
            m: 'old main input{{img::sticker}}', t: 'new source', needsInputTranslation: true,
            inputTranslationAppendFrom: 'old main input'.length, files: ['image'],
        })
        mockState.offline = true
        expect(await reloaded.flushChatDraft('reload-translation', 'c1', { m: 'reviewed', needsInputTranslation: false })).toBe(false)
        expect(await reloaded.flushChatDraft('reload-translation', 'c1', { fileChanges: { another: true } })).toBe(false)

        mockState.offline = false
        expect(await reloaded.loadChatDraft('reload-translation', 'c1')).toEqual({
            m: 'reviewed', t: 'new source', files: ['image', 'another'],
        })
    })

    test('replays a partial edit after a failed read without overwriting the untouched field', async () => {
        const key = chatDraftKey('reload-partial', 'c1')
        const initial = { m: 'old message', t: 'saved translation' }
        const encode = (draft: typeof initial) => new TextEncoder().encode(JSON.stringify(draft))
        mockStore.set(key, encode(initial))
        mockState.offline = true
        flushChatDraft('reload-partial', 'c1', { m: 'new message' })
        await new Promise((r) => setTimeout(r, 0))
        expect(mockStore.get(key)).toEqual(encode(initial))

        mockState.offline = false
        vi.resetModules()
        const reloaded = await import('./chatDraft')
        const merged = { m: 'new message', t: 'saved translation' }
        expect(await reloaded.loadChatDraft('reload-partial', 'c1')).toEqual(merged)
        expect(mockStore.get(key)).toEqual(encode(merged))
        expect(sessionStorage.length).toBe(0)
    })

    test('recovers a dropped save on reload and retries it', async () => {
        const draft = { m: 'unsent text', t: 'unsent translation' }
        const key = chatDraftKey('reload-save', 'c1')
        mockState.offline = true
        flushChatDraft('reload-save', 'c1', draft)
        await new Promise((r) => setTimeout(r, 0))
        expect(mockStore.has(key)).toBe(false)

        mockState.offline = false
        vi.resetModules()
        const reloaded = await import('./chatDraft')
        expect(await reloaded.loadChatDraft('reload-save', 'c1')).toEqual(draft)
        expect(await reloaded.loadChatDraft('reload-save', 'c1')).toEqual(draft)
        expect(mockStore.has(key)).toBe(true)
        expect(sessionStorage.length).toBe(0)
    })

    test('recovers a dropped removal on reload without showing the sent draft again', async () => {
        const key = chatDraftKey('reload-remove', 'c1')
        flushChatDraft('reload-remove', 'c1', { m: 'sent text', t: '' })
        await loadChatDraft('reload-remove', 'c1')
        mockState.offline = true
        removeChatDraft('reload-remove', 'c1')
        await new Promise((r) => setTimeout(r, 0))
        expect(mockStore.has(key)).toBe(true)

        mockState.offline = false
        vi.resetModules()
        const reloaded = await import('./chatDraft')
        expect(await reloaded.loadChatDraft('reload-remove', 'c1')).toBeNull()
        expect(await reloaded.loadChatDraft('reload-remove', 'c1')).toBeNull()
        expect(mockStore.has(key)).toBe(false)
        expect(sessionStorage.length).toBe(0)
    })

    test('load returns a saved draft including the translate buffer', async () => {
        flushChatDraft('load', 'c1', { m: 'remember me', t: 'tr' })
        const loaded = await loadChatDraft('load', 'c1')
        expect(loaded).toEqual({ m: 'remember me', t: 'tr' })
    })

    test('load returns null for a chat with no draft', async () => {
        const loaded = await loadChatDraft('empty', 'c1')
        expect(loaded).toBeNull()
    })
})
