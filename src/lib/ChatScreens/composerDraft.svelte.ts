import { writable, type Readable } from 'svelte/store'
import { flushChatDraft, loadChatDraft, loadSubmittedDrafts, removeChatDraft, removeCopiedSubmittedDrafts, removeSubmittedDraft, saveSubmittedDraft, type ChatDraft, type SubmittedDraft } from 'src/ts/storage/chatDraft'
import { replyKey } from 'src/ts/status/replyActivity'

export interface DraftIndicator {
    hasText: boolean
    fileCount: number
}

const indicators = writable<ReadonlyMap<string, DraftIndicator>>(new Map())
export const draftIndicators: Readable<ReadonlyMap<string, DraftIndicator>> = {
    subscribe: indicators.subscribe,
}

function syncIndicator(chaId: string, chatId: string, text: string, translation: string, fileCount: number, hasRecovered = false): void {
    if (!chaId || !chatId) return
    const key = replyKey({ chaId, chatId })
    const hasText = hasRecovered || Boolean(text.trim() || translation.trim())
    indicators.update((m) => {
        const cur = m.get(key)
        if (!hasText && fileCount === 0) {
            if (!cur) return m
            const next = new Map(m)
            next.delete(key)
            return next
        }
        if (cur && cur.hasText === hasText && cur.fileCount === fileCount) return m
        return new Map(m).set(key, { hasText, fileCount })
    })
}

export class ComposerDraft {
    text = $state('')
    translation = $state('')
    needsInputTranslation = $state<boolean>()
    files = $state<{ id: string }[]>([])
    recovered = $state<SubmittedDraft[]>([])
    restoring = $state(false)
    editRevision = 0
    textReplacementRevision = 0
    private inputTranslationAppendFrom?: number
    private loaded = false
    private textKnown = false
    private translationKnown = false
    private dirty = false
    private disposed = false
    private timer?: ReturnType<typeof setTimeout>
    private users = 0
    private pendingSubmission?: { draft: SubmittedDraft; stored: boolean }
    private fileChanges = new Map<string, boolean>()
    private earlyFileChanges = new Map<string, boolean>()
    private mergedRecoveries = new Set<string>()
    private restoreIdsChanged = false

    constructor(readonly chaId: string, readonly chatId: string, getSavedMessageIds?: () => Promise<Set<string>>) {
        if (!chaId || !chatId) {
            this.loaded = true
            return
        }
        void loadChatDraft(chaId, chatId).then(async saved => {
            if (this.disposed) return
            const editorSubmissionId = saved?.submittedMessageId
            this.mergedRecoveries = new Set(saved?.restoredSubmissionIds)
            let savedIds: Set<string> | undefined
            if (editorSubmissionId) {
                savedIds = await getSavedMessageIds?.().catch(() => undefined)
                if (savedIds?.has(editorSubmissionId)) {
                    // Keep the tagged draft on disk in case the server only has the message in memory.
                    saved = { m: '', t: '', files: saved?.files }
                }
            }
            if (this.disposed) return
            const text = saved === null ? '' : saved?.m
            const translation = saved === null ? '' : saved?.t
            const restoreText = !this.textKnown && text !== undefined
            const restoreTranslation = !this.translationKnown && translation !== undefined
            if (restoreText) {
                this.text = text
                this.textKnown = true
                this.inputTranslationAppendFrom = saved?.inputTranslationAppendFrom
            }
            if (restoreTranslation) {
                this.translation = translation
                this.translationKnown = true
            }
            if (this.needsInputTranslation === undefined && saved?.needsInputTranslation === true && this.translation) {
                this.needsInputTranslation = true
            }
            const currentIds = new Set(this.files.map(file => file.id))
            const restoredFiles = (saved?.files ?? [])
                .filter(id => !this.earlyFileChanges.has(id) && !currentIds.has(id))
                .map(id => ({ id }))
            if (restoredFiles.length) this.files = [...restoredFiles, ...this.files]
            this.sync()

            // A slow recovery lookup should not hide an unrelated editor draft.
            const submitted = await loadSubmittedDrafts(chaId, chatId)
            if (this.disposed) return
            const copied = submitted.filter(draft => this.mergedRecoveries.has(draft.messageId))
            const remaining = submitted.filter(draft => !this.mergedRecoveries.has(draft.messageId))
            if (!editorSubmissionId && remaining.length) {
                savedIds = await getSavedMessageIds?.().catch(() => undefined)
            }
            if (this.disposed) return
            this.recovered = remaining.filter(draft => draft.messageId !== editorSubmissionId &&
                !savedIds?.has(draft.messageId))
            if (copied.length) {
                void removeCopiedSubmittedDrafts(chaId, chatId, copied.map(draft => draft.messageId)).then(removed => {
                    for (const id of removed) {
                        if (this.mergedRecoveries.delete(id)) this.restoreIdsChanged = true
                    }
                })
            }
            this.earlyFileChanges.clear()
            this.loaded = true
            this.sync()
            this.evict()
        })
    }

    private sync(): void {
        syncIndicator(this.chaId, this.chatId, this.text, this.translation, this.files.length, this.recovered.length > 0)
    }

    private scheduleSave(): void {
        if (this.pendingSubmission) {
            const submission = this.pendingSubmission
            this.pendingSubmission = undefined
            saveSubmittedDraft(this.chaId, this.chatId, submission.draft)
            submission.stored = true
        }
        this.dirty = true
        this.sync()
        clearTimeout(this.timer)
        this.timer = setTimeout(() => this.flush(), 800)
    }

    setText(value: string, translated = false): void {
        if (translated) {
            this.translation = value
            this.translationKnown = true
        } else {
            this.text = value
            this.textKnown = true
            this.inputTranslationAppendFrom = undefined
        }
        this.textReplacementRevision = ++this.editRevision
        this.scheduleSave()
    }

    setMainInput(value: string): void {
        this.needsInputTranslation = false
        this.setText(value)
    }

    setTranslationInput(value: string): void {
        this.needsInputTranslation = !!value.trim()
        this.setText(value, true)
    }

    appendMainInput(value: string, separator = ''): void {
        if (!value) return
        if (this.needsInputTranslation) this.inputTranslationAppendFrom ??= this.text.length
        this.text += (this.text || this.needsInputTranslation ? separator : '') + value
        this.textKnown = true
        this.editRevision++
        this.scheduleSave()
    }

    applyInputTranslation(value: string): void {
        const tail = this.inputTranslationAppendFrom === undefined ? '' : this.text.slice(this.inputTranslationAppendFrom)
        this.setMainInput(value + tail)
        if (tail) this.inputTranslationAppendFrom = value.length
    }

    async clearAfterSubmission(messageId: string, saved: Promise<boolean>, superseded?: Pick<ChatDraft, 'm' | 't'>, sentFiles: { id: string }[] = []): Promise<void> {
        const release = this.retain()
        const splitDraft = Boolean(superseded || sentFiles.length)
        const submitted = {
            draft: {
                messageId,
                ...(superseded ?? { m: this.text, t: this.translation }),
                ...(sentFiles.length ? { files: sentFiles.map(file => file.id) } : {}),
            },
            stored: splitDraft,
        }
        if (splitDraft) {
            saveSubmittedDraft(this.chaId, this.chatId, submitted.draft)
            this.clearFiles(file => sentFiles.includes(file))
            if (!superseded) {
                this.setText('')
                this.setText('', true)
            }
            this.flush()
        } else {
            // A new edit can move this copy aside before it overwrites the editor draft.
            this.pendingSubmission = submitted
            this.flush(messageId)
            this.text = ''
            this.translation = ''
            this.inputTranslationAppendFrom = undefined
            this.textKnown = true
            this.translationKnown = true
            this.textReplacementRevision = ++this.editRevision
            this.sync()
        }
        const revision = this.editRevision
        try {
            if (!await saved.catch(() => false) || this.disposed) return
            if (submitted.stored) removeSubmittedDraft(this.chaId, this.chatId, messageId)
            if (this.pendingSubmission === submitted) {
                this.pendingSubmission = undefined
                if (this.editRevision === revision) flushChatDraft(this.chaId, this.chatId, { m: '', t: '' })
            }
        } finally {
            release()
        }
    }

    dismissRecovered(messageId: string): void {
        this.recovered = this.recovered.filter(draft => draft.messageId !== messageId)
        if (this.mergedRecoveries.delete(messageId)) this.restoreIdsChanged = true
        removeSubmittedDraft(this.chaId, this.chatId, messageId)
        this.sync()
    }

    async restoreRecovered(messageId: string): Promise<boolean> {
        const recovered = this.recovered.find(draft => draft.messageId === messageId)
        if (!recovered || this.restoring) return false
        const release = this.retain()
        this.restoring = true
        try {
            if (!this.mergedRecoveries.has(messageId)) {
                if (recovered.m) this.appendMainInput(recovered.m, '\n\n')
                if (recovered.t) this.setText([this.translation, recovered.t].filter(Boolean).join('\n\n'), true)
                this.mergedRecoveries.add(messageId)
            }
            for (const id of recovered.files ?? []) {
                this.addFile(id)
                this.markFile(id, true)
            }
            this.dirty = true
            if (!await this.flush() || this.disposed) return false
            this.dismissRecovered(messageId)
            return true
        } finally {
            this.restoring = false
            release()
        }
    }

    addFile(id: string): void {
        if (!id || this.files.some(file => file.id === id)) return
        this.files.push({ id })
        this.markFile(id, true)
        this.scheduleSave()
    }

    removeFileAt(index: number): void {
        if (index < 0 || index >= this.files.length) return
        const [file] = this.files.splice(index, 1)
        this.markFile(file.id, false)
        this.scheduleSave()
    }

    clearFiles(predicate?: (file: { id: string }) => boolean): void {
        const removed = predicate ? this.files.filter(predicate) : this.files
        if (!removed.length) return
        this.files = this.files.filter(file => !removed.includes(file))
        for (const file of removed) this.markFile(file.id, false)
        this.scheduleSave()
    }

    private markFile(id: string, added: boolean): void {
        this.fileChanges.set(id, added)
        if (!this.loaded) this.earlyFileChanges.set(id, added)
    }

    flush(submittedMessageId?: string): Promise<boolean> | undefined {
        clearTimeout(this.timer)
        this.timer = undefined
        this.sync()
        if ((!this.dirty && !(submittedMessageId && (this.text || this.translation))) || !this.chaId || !this.chatId) {
            this.evict()
            return
        }
        const edit: Parameters<typeof flushChatDraft>[2] = {}
        if (this.textKnown) edit.m = this.text
        if (this.translationKnown) edit.t = this.translation
        if (this.needsInputTranslation !== undefined) edit.needsInputTranslation = this.needsInputTranslation
        if (this.inputTranslationAppendFrom !== undefined) edit.inputTranslationAppendFrom = this.inputTranslationAppendFrom
        if (submittedMessageId) edit.submittedMessageId = submittedMessageId
        if (this.fileChanges.size) edit.fileChanges = Object.fromEntries(this.fileChanges)
        if (this.mergedRecoveries.size || this.restoreIdsChanged) edit.restoredSubmissionIds = [...this.mergedRecoveries]
        const saved = flushChatDraft(this.chaId, this.chatId, edit)
        this.fileChanges.clear()
        this.restoreIdsChanged = false
        this.dirty = false
        this.evict()
        return saved
    }

    retain(): () => void {
        this.users++
        return () => {
            this.users = Math.max(0, this.users - 1)
            this.flush()
            this.evict()
        }
    }

    dispose(): void {
        this.disposed = true
        clearTimeout(this.timer)
        this.timer = undefined
        this.dirty = false
        this.text = ''
        this.translation = ''
        this.needsInputTranslation = false
        this.inputTranslationAppendFrom = undefined
        this.files = []
        syncIndicator(this.chaId, this.chatId, '', '', 0)
    }

    private evict(): void {
        const key = JSON.stringify([this.chaId, this.chatId])
        if (!this.users && this.loaded && !this.files.length && !this.dirty && drafts.get(key) === this) {
            drafts.delete(key)
        }
    }
}

const drafts = new Map<string, ComposerDraft>()

export function getComposerDraft(chaId: string, chatId: string, getSavedMessageIds?: () => Promise<Set<string>>): ComposerDraft {
    const key = JSON.stringify([chaId, chatId])
    if (!drafts.has(key)) drafts.set(key, new ComposerDraft(chaId, chatId, getSavedMessageIds))
    return drafts.get(key)!
}

export function forgetComposerDraft(chaId: string, chatId: string): void {
    if (!chaId || !chatId) return
    const key = JSON.stringify([chaId, chatId])
    const existing = drafts.get(key)
    if (existing) {
        existing.dispose()
        drafts.delete(key)
    } else {
        syncIndicator(chaId, chatId, '', '', 0)
    }
    removeChatDraft(chaId, chatId)
}

export function forgetCharacterDrafts(chaId: string): void {
    if (!chaId) return
    const removedChatIds = new Set<string>()
    for (const [key, draft] of [...drafts.entries()]) {
        if (draft.chaId === chaId) {
            draft.dispose()
            drafts.delete(key)
            if (draft.chatId) removedChatIds.add(draft.chatId)
        }
    }
    const prefix = `${chaId}\0`
    indicators.update((m) => {
        let changed = false
        const next = new Map<string, DraftIndicator>()
        for (const [k, v] of m) {
            if (k.startsWith(prefix)) {
                changed = true
                const chatId = k.slice(prefix.length)
                if (chatId) removedChatIds.add(chatId)
            } else {
                next.set(k, v)
            }
        }
        return changed ? next : m
    })
    for (const chatId of removedChatIds) {
        removeChatDraft(chaId, chatId)
    }
}

/** Test-only helper to inspect active draft cache size and reset state. */
export function _getComposerDraftCount(): number {
    return drafts.size
}

export function resetComposerDrafts(): void {
    for (const draft of drafts.values()) {
        draft.dispose()
    }
    drafts.clear()
    indicators.set(new Map())
}
