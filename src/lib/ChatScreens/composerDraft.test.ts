import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { get } from 'svelte/store'
import type { ChatDraft, SubmittedDraft } from 'src/ts/storage/chatDraft'

const draftStorageMocks = vi.hoisted(() => ({
    loadChatDraft: vi.fn(async (): Promise<ChatDraft | null> => null),
    loadSubmittedDrafts: vi.fn(async (): Promise<SubmittedDraft[]> => []),
    flushChatDraft: vi.fn(async () => true),
    removeChatDraft: vi.fn(),
    removeCopiedSubmittedDrafts: vi.fn(async (): Promise<string[]> => []),
    saveSubmittedDraft: vi.fn(),
    removeSubmittedDraft: vi.fn(),
}))

vi.mock('src/ts/storage/chatDraft', () => draftStorageMocks)

import { replyKey } from 'src/ts/status/replyActivity'
import {
    _getComposerDraftCount,
    draftIndicators,
    forgetCharacterDrafts,
    forgetComposerDraft,
    getComposerDraft,
    resetComposerDrafts,
} from './composerDraft.svelte'

beforeEach(() => {
    vi.useFakeTimers()
    resetComposerDrafts()
    vi.clearAllMocks()
    draftStorageMocks.loadChatDraft.mockResolvedValue(null)
    draftStorageMocks.loadSubmittedDrafts.mockResolvedValue([])
})

afterEach(() => {
    resetComposerDrafts()
    vi.useRealTimers()
})

describe('composerDraft lifecycle & reactive draftIndicators', () => {
    it.each(['saved', 'failed', 'edited and saved', 'edited and failed'])('keeps the stored draft until chat persistence succeeds (%s)', async (outcome) => {
        const draft = getComposerDraft('char-a', 'chat-1')
        await vi.advanceTimersByTimeAsync(0)
        draft.setText('submitted message')
        draft.setText('submitted translation', true)
        let confirmSave!: (saved: boolean) => void
        const cleared = draft.clearAfterSubmission('message-1', new Promise(resolve => { confirmSave = resolve }))

        expect(draft.text).toBe('')
        expect(draft.translation).toBe('')
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            m: 'submitted message', t: 'submitted translation', submittedMessageId: 'message-1',
        })
        expect(draftStorageMocks.removeChatDraft).not.toHaveBeenCalled()

        const edited = outcome.startsWith('edited')
        if (edited) draft.setText('next message')
        confirmSave(outcome.endsWith('saved'))
        await cleared

        if (outcome === 'saved') {
            expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', { m: '', t: '' })
        } else {
            expect(draftStorageMocks.removeChatDraft).not.toHaveBeenCalled()
        }
        if (edited) {
            expect(draftStorageMocks.saveSubmittedDraft).toHaveBeenCalledWith('char-a', 'chat-1', {
                messageId: 'message-1', m: 'submitted message', t: 'submitted translation',
            })
            if (outcome.endsWith('saved')) {
                expect(draftStorageMocks.removeSubmittedDraft).toHaveBeenCalledWith('char-a', 'chat-1', 'message-1')
            } else {
                expect(draftStorageMocks.removeSubmittedDraft).not.toHaveBeenCalled()
            }
            expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
                m: 'next message', t: '',
            })
        }
    })

    it('restores the translation requirement with a saved draft and clears it on a main input edit', async () => {
        const saved = { m: 'earlier main draft', t: 'new source', needsInputTranslation: true }
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce(saved)
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.needsInputTranslation).toBe(true)
        expect(draft.text).toBe(saved.m)
        expect(draft.translation).toBe(saved.t)

        draft.setMainInput('reviewed message')
        expect(draft.needsInputTranslation).toBe(false)
        await draft.flush()
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            m: 'reviewed message', t: 'new source', needsInputTranslation: false,
        })

        draft.setTranslationInput('next source')
        expect(draft.needsInputTranslation).toBe(true)
        await draft.flush()
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            m: 'reviewed message', t: 'next source', needsInputTranslation: true,
        })
        release()
    })

    it('keeps an early main input edit authoritative over a restored translation requirement', async () => {
        let resolveLoad!: (saved: ChatDraft) => void
        draftStorageMocks.loadChatDraft.mockReturnValueOnce(new Promise(resolve => { resolveLoad = resolve }))
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        draft.setMainInput('new main input')
        resolveLoad({ m: 'old main input', t: 'untranslated source', needsInputTranslation: true })
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.needsInputTranslation).toBe(false)
        expect(draft.text).toBe('new main input')
        expect(draft.translation).toBe('untranslated source')
        release()
    })

    it('replaces only the old input after translating a draft with restored and newly appended text', async () => {
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({
            m: 'Old input{{img::saved-sticker}}',
            t: 'new source',
            needsInputTranslation: true,
            inputTranslationAppendFrom: 'Old input'.length,
        })
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        const replacementRevision = draft.textReplacementRevision
        const editRevision = draft.editRevision

        draft.appendMainInput('{{file::note.txt::hello}}')
        await draft.flush()
        expect(draft.editRevision).toBeGreaterThan(editRevision)
        expect(draft.textReplacementRevision).toBe(replacementRevision)
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            m: 'Old input{{img::saved-sticker}}{{file::note.txt::hello}}',
            t: 'new source',
            needsInputTranslation: true,
            inputTranslationAppendFrom: 'Old input'.length,
        })

        draft.applyInputTranslation('Translated input')
        expect(draft.needsInputTranslation).toBe(false)
        expect(draft.text).toBe('Translated input{{img::saved-sticker}}{{file::note.txt::hello}}')
        expect(draft.textReplacementRevision).toBeGreaterThan(replacementRevision)
        draft.setTranslationInput('updated source')
        draft.applyInputTranslation('Updated translation')
        expect(draft.text).toBe('Updated translation{{img::saved-sticker}}{{file::note.txt::hello}}')
        draft.setMainInput('Manually edited without attachments')
        draft.setTranslationInput('another source')
        draft.applyInputTranslation('Final translation')
        expect(draft.text).toBe('Final translation')
        release()
    })

    it('restores existing file IDs alongside early attachments and persists removals', async () => {
        let resolveLoad!: (saved: { m: string; t: string; files: string[] }) => void
        draftStorageMocks.loadChatDraft.mockReturnValueOnce(new Promise(resolve => { resolveLoad = resolve }))
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        draft.addFile('new-image')
        draft.flush()
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            fileChanges: { 'new-image': true },
        })
        resolveLoad({ m: '', t: '', files: ['saved-image'] })
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.files.map(file => file.id)).toEqual(['saved-image', 'new-image'])
        draft.removeFileAt(0)
        draft.flush()
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            m: '', t: '', fileChanges: { 'saved-image': false },
        })
        release()
    })

    it('keeps sent attachment IDs with the recovery copy without consuming newer attachments', async () => {
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        draft.addFile('sent-image')
        const sent = [...draft.files]
        draft.addFile('next-image')
        await draft.clearAfterSubmission('message-1', Promise.resolve(false), undefined, sent)
        expect(draft.files.map(file => file.id)).toEqual(['next-image'])
        expect(draftStorageMocks.saveSubmittedDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            messageId: 'message-1', m: '', t: '', files: ['sent-image'],
        })
        expect(draftStorageMocks.removeSubmittedDraft).not.toHaveBeenCalled()
        release()
    })

    it('keeps the editor draft while saving a recovery copy of an independently sent suggestion', async () => {
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({
            m: 'draft text', t: 'draft translation', files: ['draft-image'],
        })
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)

        await draft.clearAfterSubmission('suggestion-id', Promise.resolve(false), { m: 'suggestion text', t: '' })

        expect(draft.text).toBe('draft text')
        expect(draft.translation).toBe('draft translation')
        expect(draft.files.map(file => file.id)).toEqual(['draft-image'])
        expect(draftStorageMocks.saveSubmittedDraft).toHaveBeenCalledWith('char-a', 'chat-1', {
            messageId: 'suggestion-id', m: 'suggestion text', t: '',
        })
        expect(draftStorageMocks.removeSubmittedDraft).not.toHaveBeenCalled()
        release()
    })

    it.each(['found', 'missing', 'offline'])('checks the submitted message before restoring a draft (%s)', async (result) => {
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({
            m: 'submitted message', t: 'submitted translation', submittedMessageId: 'message-1',
        })
        const getSavedMessageIds = vi.fn(async () => {
            if (result === 'offline') throw new Error('connection lost')
            return new Set(result === 'found' ? ['message-1'] : [])
        })
        const draft = getComposerDraft('char-a', 'chat-1', getSavedMessageIds)
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        expect(getSavedMessageIds).toHaveBeenCalledOnce()
        expect(draft.text).toBe(result === 'found' ? '' : 'submitted message')
        expect(draft.translation).toBe(result === 'found' ? '' : 'submitted translation')
        expect(draftStorageMocks.removeChatDraft).not.toHaveBeenCalled()
        release()
    })

    it('shows an uncommitted earlier message separately from the current draft', async () => {
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({ m: 'new draft', t: 'new translation' })
        const recovered = { messageId: 'not-saved', m: 'older text', t: 'older translation' }
        draftStorageMocks.loadSubmittedDrafts.mockResolvedValueOnce([
            recovered, { messageId: 'saved', m: 'stored message', t: '' },
        ])
        const draft = getComposerDraft('char-a', 'chat-1', async () => new Set(['saved']))
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.text).toBe('new draft')
        expect(draft.translation).toBe('new translation')
        expect(draft.recovered).toEqual([recovered])
        draft.dismissRecovered(recovered.messageId)
        expect(draft.recovered).toEqual([])
        expect(draftStorageMocks.removeSubmittedDraft).toHaveBeenCalledWith('char-a', 'chat-1', 'not-saved')
        expect(draft.text).toBe('new draft')
        release()
    })

    it('combines a recovered draft with current input and waits for the editor save before removing it', async () => {
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({ m: 'next draft', t: 'next translation' })
        draftStorageMocks.loadSubmittedDrafts.mockResolvedValueOnce([
            { messageId: 'interrupted', m: 'older text', t: 'older translation', files: ['image-1'] },
        ])
        const draft = getComposerDraft('char-a', 'chat-1', async () => new Set())
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        draftStorageMocks.flushChatDraft.mockResolvedValueOnce(false)

        expect(await draft.restoreRecovered('interrupted')).toBe(false)
        expect(draft.recovered).toHaveLength(1)
        expect(draftStorageMocks.removeSubmittedDraft).not.toHaveBeenCalled()
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('char-a', 'chat-1', {
            m: 'next draft\n\nolder text', t: 'next translation\n\nolder translation',
            fileChanges: { 'image-1': true }, restoredSubmissionIds: ['interrupted'],
        })
        let confirm!: (saved: boolean) => void
        draftStorageMocks.flushChatDraft.mockReturnValueOnce(new Promise(resolve => { confirm = resolve }))
        const retry = draft.restoreRecovered('interrupted')
        expect(draft.text).toBe('next draft\n\nolder text')
        expect(draft.translation).toBe('next translation\n\nolder translation')
        expect(draft.files.map(file => file.id)).toEqual(['image-1'])
        expect(draftStorageMocks.removeSubmittedDraft).not.toHaveBeenCalled()
        confirm(true)
        expect(await retry).toBe(true)
        expect(draft.recovered).toEqual([])
        expect(draftStorageMocks.removeSubmittedDraft).toHaveBeenCalledWith('char-a', 'chat-1', 'interrupted')
        release()
    })

    it('does not offer to copy a draft already restored before a reload', async () => {
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({
            m: 'next draft\n\nolder text', t: 'older translation', files: ['image-1'],
            restoredSubmissionIds: ['interrupted'],
        })
        draftStorageMocks.loadSubmittedDrafts.mockResolvedValueOnce([
            { messageId: 'interrupted', m: 'older text', t: 'older translation', files: ['image-1'] },
        ])
        const getSavedMessageIds = vi.fn(async () => new Set<string>())
        const draft = getComposerDraft('char-a', 'chat-1', getSavedMessageIds)
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.recovered).toEqual([])
        expect(draft.text).toBe('next draft\n\nolder text')
        expect(draft.files.map(file => file.id)).toEqual(['image-1'])
        expect(getSavedMessageIds).not.toHaveBeenCalled()
        expect(draftStorageMocks.removeCopiedSubmittedDrafts).toHaveBeenCalledWith('char-a', 'chat-1', ['interrupted'])
        release()
    })

    it('restores current input while the older recovery records and their message lookup are pending', async () => {
        const recovered: SubmittedDraft = { messageId: 'interrupted', m: 'previous message', t: '' }
        draftStorageMocks.loadChatDraft.mockResolvedValueOnce({
            m: 'current draft', t: 'current translation', files: ['image-1'],
        })
        let releaseList!: (drafts: SubmittedDraft[]) => void
        draftStorageMocks.loadSubmittedDrafts.mockReturnValueOnce(new Promise(resolve => { releaseList = resolve }))
        let releaseLookup!: (ids: Set<string>) => void
        const getSavedMessageIds = vi.fn(() => new Promise<Set<string>>(resolve => { releaseLookup = resolve }))
        const draft = getComposerDraft('char-a', 'chat-1', getSavedMessageIds)
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.text).toBe('current draft')
        expect(draft.translation).toBe('current translation')
        expect(draft.files.map(file => file.id)).toEqual(['image-1'])
        expect(getSavedMessageIds).not.toHaveBeenCalled()

        releaseList([recovered])
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.text).toBe('current draft')
        expect(draft.recovered).toEqual([])
        draft.setText('new edit')
        releaseLookup(new Set())
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.recovered).toEqual([recovered])
        expect(draft.text).toBe('new edit')
        expect(draft.translation).toBe('current translation')
        release()
    })

    it.each([false, true])('preserves the untouched field after an early edit (translated=%s)', async (translated) => {
        let resolveLoad!: (saved: { m: string; t: string }) => void
        draftStorageMocks.loadChatDraft.mockReturnValueOnce(new Promise(resolve => { resolveLoad = resolve }))
        const draft = getComposerDraft('slow', 'chat-1')
        const release = draft.retain()

        draft.setText('new input', translated)
        const editRevision = draft.editRevision
        draft.flush()
        expect(draftStorageMocks.flushChatDraft).toHaveBeenLastCalledWith('slow', 'chat-1', translated ? { t: 'new input' } : { m: 'new input' })

        resolveLoad({ m: 'saved message', t: 'saved translation' })
        await vi.advanceTimersByTimeAsync(0)
        expect(draft.text).toBe(translated ? 'saved message' : 'new input')
        expect(draft.translation).toBe(translated ? 'new input' : 'saved translation')
        expect(draft.editRevision).toBe(editRevision)
        draft.setText('newer input', translated)
        expect(draft.editRevision).toBe(editRevision + 1)
        release()
    })

    it('evicts empty-key drafts immediately on release without leaking Map entries', () => {
        const empty = getComposerDraft('', '')
        expect(_getComposerDraftCount()).toBe(1)
        const release = empty.retain()
        release()
        expect(_getComposerDraftCount()).toBe(0)
        expect(draftStorageMocks.loadChatDraft).not.toHaveBeenCalled()
    })

    it('updates draftIndicators symmetrically across text and file attachment changes', async () => {
        const draft = getComposerDraft('char-a', 'chat-1')
        const release = draft.retain()
        await vi.advanceTimersByTimeAsync(0)

        const key = replyKey({ chaId: 'char-a', chatId: 'chat-1' })
        expect(get(draftIndicators).has(key)).toBe(false)

        draft.setText('Hello world')
        expect(get(draftIndicators).get(key)).toEqual({ hasText: true, fileCount: 0 })

        draft.addFile('img-1')
        draft.addFile('img-2')
        expect(get(draftIndicators).get(key)).toEqual({ hasText: true, fileCount: 2 })

        draft.setText('   ')
        expect(get(draftIndicators).get(key)).toEqual({ hasText: false, fileCount: 2 })

        draft.removeFileAt(0)
        expect(get(draftIndicators).get(key)).toEqual({ hasText: false, fileCount: 1 })

        draft.clearFiles()
        expect(get(draftIndicators).has(key)).toBe(false)

        draft.flush()
        release()
        expect(_getComposerDraftCount()).toBe(0)
    })

    it('forgetComposerDraft cancels pending debounce timers, clears files/indicators, and calls removeChatDraft', async () => {
        const draft = getComposerDraft('char-a', 'chat-1')
        draft.setText('Unsent message')
        draft.addFile('att-1')
        const key = replyKey({ chaId: 'char-a', chatId: 'chat-1' })
        expect(get(draftIndicators).has(key)).toBe(true)

        forgetComposerDraft('char-a', 'chat-1')

        expect(get(draftIndicators).has(key)).toBe(false)
        expect(_getComposerDraftCount()).toBe(0)
        expect(draft.text).toBe('')
        expect(draft.files).toEqual([])
        expect(draftStorageMocks.removeChatDraft).toHaveBeenCalledWith('char-a', 'chat-1')

        // Advancing timers must NOT trigger a stale debounced flush
        await vi.advanceTimersByTimeAsync(2000)
        expect(draftStorageMocks.flushChatDraft).not.toHaveBeenCalled()
    })

    it('forgetCharacterDrafts clears only drafts belonging to that character', () => {
        const dA1 = getComposerDraft('char-a', 'chat-1')
        const dA2 = getComposerDraft('char-a', 'chat-2')
        const dB1 = getComposerDraft('char-b', 'chat-1')
        dA1.setText('A1')
        dA2.addFile('f1')
        dB1.setText('B1')

        forgetCharacterDrafts('char-a')

        expect(get(draftIndicators).has(replyKey({ chaId: 'char-a', chatId: 'chat-1' }))).toBe(false)
        expect(get(draftIndicators).has(replyKey({ chaId: 'char-a', chatId: 'chat-2' }))).toBe(false)
        expect(get(draftIndicators).get(replyKey({ chaId: 'char-b', chatId: 'chat-1' }))).toEqual({
            hasText: true,
            fileCount: 0,
        })
        expect(draftStorageMocks.removeChatDraft).toHaveBeenCalledWith('char-a', 'chat-1')
        expect(draftStorageMocks.removeChatDraft).toHaveBeenCalledWith('char-a', 'chat-2')
        expect(draftStorageMocks.removeChatDraft).not.toHaveBeenCalledWith('char-b', 'chat-1')
    })
})
