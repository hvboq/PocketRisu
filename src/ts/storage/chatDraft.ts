import { v4 as uuidv4 } from 'uuid'
import { forageStorage } from "../globalApi.svelte"

// Per-chat composer drafts. The unsent text in the message input is stored
// outside the chat content so that unmounting the chat view (e.g. opening
// Settings) does not lose it. Each draft is its own forage key (a single row in
// the server SQLite `kv` table), keyed by character + chat id, so it:
//   - syncs across devices (shared server backend),
//   - is isolated from the chat body (a draft write never re-uploads the chat),
//   - never touches the Chat schema (no data-compat concerns).
//
// Writes are debounced (each is a network round-trip) and flushed immediately on
// blur / chat switch / unmount / page hide. All writes run through one serialized
// queue so a delayed save can never land after a later remove (which would
// resurrect a sent draft). Drafts of deleted chats are NOT cleaned per-delete;
// sweepOrphanDrafts() clears them in a single boot pass instead.

export interface ChatDraft {
    /** Raw message input. */
    m: string
    /** Translate-input buffer (input-translation feature). */
    t: string
    /** The translate-input buffer has not been translated into the message input. */
    needsInputTranslation?: boolean
    /** Start of the appended text that subsequent input translations preserve. */
    inputTranslationAppendFrom?: number
    /** IDs of uploaded inlay assets. */
    files?: string[]
    /** User message to look for before restoring this draft. */
    submittedMessageId?: string
    /** Recovery items already copied into this editor draft. */
    restoredSubmissionIds?: string[]
}

type DraftEdit = Partial<ChatDraft> & { fileChanges?: Record<string, boolean> }

const PREFIX = 'drafts/'
const SUBMITTED = '/submitted/'
const PENDING_PREFIX = 'pocketrisu:pending-draft:'
const DEBOUNCE_MS = 800

export function chatDraftKey(chaId: string, chatId: string): string {
    return `${PREFIX}${chaId}/${chatId}`
}

// In-memory index of keys known to have a draft. Loaded once per session via a
// single prefix list, so opening a chat without a draft costs no server round
// trip. Stale only w.r.t. drafts another device creates mid-session (picked up
// on next load) — acceptable for drafts.
let draftKeys: Set<string> | null = null
let indexLoading: Promise<void> | null = null

async function ensureIndex(): Promise<void> {
    if (draftKeys) return
    if (!indexLoading) {
        indexLoading = forageStorage.keys(PREFIX)
            .then((keys) => { draftKeys = new Set(keys) })
            .catch(() => {})
            .finally(() => { indexLoading = null })
    }
    await indexLoading
}

// Keys for which a server write was attempted. The server may hold the value
// even if the response was lost (so the key never made it into `draftKeys`); a
// later remove must still fire for these, or a sent draft could reappear next
// session. Keys never written stay out, so no needless remove round trips.
const maybeSaved = new Set<string>()

// Serialized write queue. Every persist runs after the previous one settles, so
// operations on the same key keep their submission order. Errors are swallowed:
// a failed draft write must never disrupt chatting.
let writeChain: Promise<void> = Promise.resolve()
function enqueue(op: () => Promise<void>): Promise<boolean> {
    const saved = writeChain.then(op).then(() => true, () => false)
    writeChain = saved.then(() => {})
    return saved
}

function isComplete(draft: DraftEdit): draft is ChatDraft & { files: string[]; restoredSubmissionIds: string[] } {
    return draft.m !== undefined && draft.t !== undefined && draft.files !== undefined &&
        draft.restoredSubmissionIds !== undefined && !draft.fileChanges
}

function stringIds(value: unknown): string[] | undefined {
    return Array.isArray(value) ? value.filter(id => typeof id === 'string' && id.length > 0) : undefined
}

function applyFileChanges(files: string[] | undefined, changes?: Record<string, boolean>): string[] | undefined {
    if (!changes) return files
    const ids = new Set(files)
    for (const [id, added] of Object.entries(changes)) {
        if (added) ids.add(id)
        else ids.delete(id)
    }
    return [...ids]
}

function hasDraft(draft: Partial<ChatDraft>): boolean {
    return Boolean(draft.m || draft.t || draft.files?.length || draft.restoredSubmissionIds?.length)
}

function isAppendOffset(value: unknown, text: string | undefined): value is number {
    return typeof text === 'string' && typeof value === 'number' && Number.isInteger(value) && value >= 0 && value < text.length
}

async function readSavedDraft(key: string): Promise<ChatDraft | null> {
    const buf = await forageStorage.getItem(key)
    if (!buf || buf.length === 0) return null
    const obj = JSON.parse(new TextDecoder().decode(buf))
    const draft: ChatDraft = { m: obj.m ?? '', t: obj.t ?? '' }
    if (draft.t && obj.needsInputTranslation === true) draft.needsInputTranslation = true
    if (isAppendOffset(obj.inputTranslationAppendFrom, draft.m)) {
        draft.inputTranslationAppendFrom = obj.inputTranslationAppendFrom
    }
    const files = stringIds(obj.files)
    if (files?.length) draft.files = files
    if (typeof obj.submittedMessageId === 'string') draft.submittedMessageId = obj.submittedMessageId
    const restored = stringIds(obj.restoredSubmissionIds)
    if (restored?.length) draft.restoredSubmissionIds = restored
    return draft
}

async function persistSave(key: string, edit: DraftEdit, retry = false): Promise<void> {
    const saved = isComplete(edit) ? undefined : await readSavedDraft(key)
    const draft: ChatDraft = { m: edit.m ?? saved?.m ?? '', t: edit.t ?? saved?.t ?? '', submittedMessageId: edit.submittedMessageId }
    if (draft.t && (edit.needsInputTranslation ?? saved?.needsInputTranslation)) draft.needsInputTranslation = true
    const appendFrom = edit.m === undefined ? saved?.inputTranslationAppendFrom : edit.inputTranslationAppendFrom
    if (isAppendOffset(appendFrom, draft.m)) draft.inputTranslationAppendFrom = appendFrom
    const files = applyFileChanges(edit.files ?? saved?.files, edit.fileChanges)
    if (files?.length) draft.files = files
    const restored = edit.restoredSubmissionIds ?? saved?.restoredSubmissionIds
    if (restored?.length) draft.restoredSubmissionIds = restored
    if (!hasDraft(draft)) { await persistRemove(key, retry); return }
    await ensureIndex()
    const bytes = new TextEncoder().encode(JSON.stringify(draft))
    maybeSaved.add(key) // mark before the write: the server may keep it even if the response is lost
    await forageStorage.setItem(key, bytes)
    draftKeys?.add(key)
}

async function persistRemove(key: string, retry: boolean): Promise<void> {
    await ensureIndex()
    // Skip only when nothing was ever written for this key; `maybeSaved` covers
    // a save whose response was lost (server has it, but it is not in the index).
    if (!retry && draftKeys?.has(key) === false && !maybeSaved.has(key)) return
    await forageStorage.removeItem(key)
    draftKeys?.delete(key)
    maybeSaved.delete(key)
}

// Keep unacknowledged writes in this tab because navigation can cancel the request.
const queuedWrites = new Set<string>()
const attachmentScans = new Set<Set<string>>()

function readPending(key: string): { record: string; draft: DraftEdit } | undefined {
    try {
        const record = sessionStorage.getItem(PENDING_PREFIX + key)
        if (!record) return
        const saved = JSON.parse(record)
        const draft: DraftEdit = {}
        if (typeof saved?.m === 'string') draft.m = saved.m
        if (typeof saved?.t === 'string') draft.t = saved.t
        if (typeof saved?.needsInputTranslation === 'boolean') draft.needsInputTranslation = saved.needsInputTranslation
        if (isAppendOffset(saved?.inputTranslationAppendFrom, draft.m)) draft.inputTranslationAppendFrom = saved.inputTranslationAppendFrom
        draft.files = stringIds(saved?.files)
        draft.restoredSubmissionIds = stringIds(saved?.restoredSubmissionIds)
        if (saved?.fileChanges && typeof saved.fileChanges === 'object') {
            draft.fileChanges = Object.fromEntries(Object.entries(saved.fileChanges)
                .filter((entry): entry is [string, boolean] => typeof entry[1] === 'boolean'))
        }
        if (typeof saved?.submittedMessageId === 'string') draft.submittedMessageId = saved.submittedMessageId
        if (draft.m !== undefined || draft.t !== undefined || draft.needsInputTranslation !== undefined ||
            draft.files || draft.fileChanges || draft.restoredSubmissionIds) return { record, draft }
    } catch {
        // Tab storage may be unavailable.
    }
}

function enqueueDraft(key: string, draft: DraftEdit, record?: string, retry = false): Promise<boolean> {
    if (attachmentScans.size) {
        // A save can clear its pending record after a scan has listed server keys.
        const files = applyFileChanges(draft.files, draft.fileChanges)
        for (const ids of attachmentScans) {
            for (const id of files ?? []) ids.add(id)
        }
    }
    if (record) queuedWrites.add(record)
    return enqueue(async () => {
        try {
            await persistSave(key, draft, retry)
            try {
                if (record && sessionStorage.getItem(PENDING_PREFIX + key) === record) {
                    sessionStorage.removeItem(PENDING_PREFIX + key)
                }
            } catch {
                // The save succeeded even if the browser now blocks tab storage.
            }
        } finally {
            if (record) queuedWrites.delete(record)
        }
    })
}

let saveTimer: ReturnType<typeof setTimeout> | null = null

function cancelPending() {
    if (saveTimer) {
        clearTimeout(saveTimer)
        saveTimer = null
    }
}

/** Load a chat's draft, or null if none. No round trip when the index says none. */
export async function loadChatDraft(chaId: string, chatId: string): Promise<Partial<ChatDraft> | null | undefined> {
    if (!chaId || !chatId) return null
    return loadDraftKey(chatDraftKey(chaId, chatId))
}

async function loadDraftKey(key: string): Promise<Partial<ChatDraft> | null | undefined> {
    const pending = readPending(key)
    if (pending && !queuedWrites.has(pending.record)) {
        enqueueDraft(key, pending.draft, pending.record, true)
        if (isComplete(pending.draft)) return hasDraft(pending.draft) ? pending.draft : null
    }
    await ensureIndex()
    // Let any in-flight writes land first so a quick leave→return reads the value
    // we just saved, not a stale one.
    await writeChain
    const remaining = readPending(key)?.draft
    if (remaining) {
        const { fileChanges, ...draft } = remaining
        const files = applyFileChanges(draft.files, fileChanges)
        if (draft.m === '' && draft.t === '' && files?.length === 0 && !draft.restoredSubmissionIds?.length) return null
        if (files?.length) draft.files = files
        else delete draft.files
        return draft
    }
    if (draftKeys?.has(key) === false) return null
    try {
        return await readSavedDraft(key)
    } catch {
        // An unread field is still unknown and must not be replaced with an empty string.
        return undefined
    }
}

/** Debounced save while the user is typing. */
export function scheduleSaveChatDraft(chaId: string, chatId: string, draft: ChatDraft): void {
    if (!chaId || !chatId) return
    cancelPending()
    saveTimer = setTimeout(() => {
        saveTimer = null
        flushChatDraft(chaId, chatId, draft)
    }, DEBOUNCE_MS)
}

/** Immediate save (blur / chat switch / unmount / page hide). Cancels any pending debounce. */
export function flushChatDraft(chaId: string, chatId: string, draft: DraftEdit): Promise<boolean> {
    if (!chaId || !chatId) return Promise.resolve(false)
    cancelPending()
    return flushDraftKey(chatDraftKey(chaId, chatId), draft)
}

function flushDraftKey(key: string, draft: DraftEdit): Promise<boolean> {
    const pending = isComplete(draft) ? undefined : readPending(key)?.draft
    const edit: DraftEdit = {
        m: draft.m ?? pending?.m,
        t: draft.t ?? pending?.t,
        needsInputTranslation: draft.needsInputTranslation ?? pending?.needsInputTranslation,
        inputTranslationAppendFrom: draft.m === undefined ? pending?.inputTranslationAppendFrom : draft.inputTranslationAppendFrom,
        files: draft.files ?? pending?.files,
        submittedMessageId: draft.submittedMessageId,
        restoredSubmissionIds: draft.restoredSubmissionIds ?? pending?.restoredSubmissionIds,
    }
    if ((draft.files === undefined && pending?.fileChanges) || draft.fileChanges) {
        edit.fileChanges = { ...(draft.files === undefined ? pending?.fileChanges : undefined), ...draft.fileChanges }
    }
    let record: string | undefined
    try {
        record = JSON.stringify({ ...edit, id: uuidv4() })
        sessionStorage.setItem(PENDING_PREFIX + key, record)
    } catch {
        // Keep the server save available if this tab cannot store the draft.
    }
    return enqueueDraft(key, edit, record)
}

/** Drop a chat's draft after its message is sent. The chat lives on, so the key stays writable. */
export function removeChatDraft(chaId: string, chatId: string): void {
    flushChatDraft(chaId, chatId, { m: '', t: '', files: [], restoredSubmissionIds: [] })
}

export type SubmittedDraft = Pick<ChatDraft, 'm' | 't' | 'files'> & { messageId: string }

export function saveSubmittedDraft(chaId: string, chatId: string, draft: SubmittedDraft): void {
    if (draft.m || draft.t || draft.files?.length) {
        flushDraftKey(chatDraftKey(chaId, chatId) + SUBMITTED + draft.messageId, {
            m: draft.m, t: draft.t, files: draft.files ?? [], restoredSubmissionIds: [],
        })
    }
}

export function removeSubmittedDraft(chaId: string, chatId: string, messageId: string): void {
    flushDraftKey(chatDraftKey(chaId, chatId) + SUBMITTED + messageId, { m: '', t: '', files: [], restoredSubmissionIds: [] })
}

/** A tab may have been closed before the restore could remove its source. */
export async function removeCopiedSubmittedDrafts(chaId: string, chatId: string, ids: string[]): Promise<string[]> {
    const key = chatDraftKey(chaId, chatId)
    const removed: string[] = []
    await enqueue(async () => {
        // Read storage after queued writes settle. A pending tab copy alone cannot authorize removal.
        const saved = await readSavedDraft(key)
        const restored = new Set(saved?.restoredSubmissionIds)
        for (const id of ids) {
            if (!restored.has(id)) continue
            await persistRemove(key + SUBMITTED + id, true)
            removed.push(id)
        }
    })
    return removed
}

function pendingDraftKeys(prefix: string): string[] {
    const keys: string[] = []
    try {
        for (let i = 0; i < sessionStorage.length; i++) {
            const key = sessionStorage.key(i)
            if (key?.startsWith(PENDING_PREFIX + prefix)) keys.push(key.slice(PENDING_PREFIX.length))
        }
    } catch {
        // Server copies are still available when the browser blocks tab storage.
    }
    return keys
}

export async function loadSubmittedDrafts(chaId: string, chatId: string): Promise<SubmittedDraft[]> {
    const prefix = chatDraftKey(chaId, chatId) + SUBMITTED
    await ensureIndex()
    const keys = new Set([...draftKeys ?? []].filter(key => key.startsWith(prefix)))
    for (const key of pendingDraftKeys(prefix)) keys.add(key)
    const drafts = await Promise.all([...keys].map(async key => {
        const draft = await loadDraftKey(key)
        const recovered: SubmittedDraft = { messageId: key.slice(prefix.length), m: draft?.m ?? '', t: draft?.t ?? '' }
        if (draft?.files?.length) recovered.files = draft.files
        return recovered
    }))
    return drafts.filter(draft => draft.m || draft.t || draft.files?.length)
}

/** Draft attachments count as used when the inlay manager scans for unused assets. */
export async function getDraftAttachmentIds(): Promise<Set<string>> {
    const ids = new Set<string>()
    attachmentScans.add(ids)
    try {
        await writeChain
        const keys = await forageStorage.keys(PREFIX)
        for (let start = 0; start < keys.length; start += 8) {
            const drafts = await Promise.all(keys.slice(start, start + 8).map(readSavedDraft))
            for (const draft of drafts) for (const id of draft?.files ?? []) ids.add(id)
        }
        for (const key of pendingDraftKeys(PREFIX)) {
            const draft = readPending(key)?.draft
            for (const id of applyFileChanges(draft?.files, draft?.fileChanges) ?? []) ids.add(id)
        }
        return ids
    } finally {
        attachmentScans.delete(ids)
    }
}

/**
 * Remove drafts whose chat no longer exists. One boot pass handles every way a
 * chat can disappear (chat/character deletion, trash purge, plugin/script
 * removal), so individual delete paths need no draft-cleanup wiring. `validKeys`
 * is the set of chatDraftKey() values for all currently existing chats.
 */
export async function sweepOrphanDrafts(validKeys: Set<string>): Promise<void> {
    const belongsToLiveChat = (key: string) => {
        const submittedAt = key.lastIndexOf(SUBMITTED)
        return validKeys.has(key) || (submittedAt !== -1 && validKeys.has(key.slice(0, submittedAt)))
    }

    try {
        for (const key of pendingDraftKeys(PREFIX)) {
            if (!belongsToLiveChat(key)) sessionStorage.removeItem(PENDING_PREFIX + key)
        }
    } catch {
        // The server sweep is still available when tab storage is blocked.
    }

    await enqueue(async () => {
        for (const key of await forageStorage.keys(PREFIX)) {
            if (belongsToLiveChat(key)) continue
            try {
                await forageStorage.removeItem(key)
                draftKeys?.delete(key)
                maybeSaved.delete(key)
            } catch {
                // Try the other drafts and retry this one on the next boot.
            }
        }
    })
}
