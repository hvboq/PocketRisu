import { forageStorage } from "../globalApi.svelte"
import { type Chat, type ChatStub, type ChatOrStub, getDatabase, isChatStub } from "./database.svelte"
import { tick } from "svelte"
import { writable } from "svelte/store"
import {
    createChatDeltaSync,
    indexedDbChatCopies,
    isChatDeltaConflictError,
    type ClearConflictTrackingOptions,
} from "./chatDeltaSync"
import { clearChatSyncConflict, recordChatSyncConflict } from "../status/chatSyncConflict"
import {
    captureChatStubMetadata,
    preserveChatStubMetadata,
    recordSyncedChatBody,
    recordSyncedChatBodyDigest,
} from "./chatBodyDigest"

// ── Stub ↔ Placeholder conversion ───────────────────────────────────────────

/**
 * Convert a ChatStub to a placeholder Chat with safe empty defaults.
 * The placeholder passes all Chat type checks so existing code works unchanged.
 * `_placeholder: true` marks it for hydration and dirty-tracking suppression.
 *
 * Key presence is preserved (mirroring chatToStub) so an explicit null from
 * the server — meaning "user cleared this field" — survives the placeholder
 * round-trip. Otherwise the next chatToStub call would emit a "remove" patch
 * op and the server merge would fall back to a stale fullChat value.
 */
export function stubToPlaceholder(stub: ChatStub): Chat {
    const placeholder: Chat = {
        message: [],
        note: '',
        name: stub.name,
        localLore: [],
        id: stub.id,
        fmIndex: -1,
        _placeholder: true,
    }
    if ('lastDate' in stub) placeholder.lastDate = stub.lastDate ?? null
    if ('folderId' in stub) placeholder.folderId = stub.folderId ?? null
    if ('modules' in stub) placeholder.modules = stub.modules ?? null
    return placeholder
}

/**
 * Convert a Chat (or placeholder) to a ChatStub for database.bin encoding.
 *
 * Key presence is preserved even when the value is null/undefined so the
 * stub round-trip distinguishes "user cleared" from "field absent". The
 * server merge layer relies on `in` semantics — see mergeChatStubWithFullChat.
 */
export function chatToStub(chat: Chat | ChatStub): ChatStub {
    if (isChatStub(chat)) return chat
    const stub: ChatStub = {
        id: chat.id ?? '',
        name: chat.name ?? '',
        _stub: true,
    }
    if ('lastDate' in chat) stub.lastDate = chat.lastDate ?? null
    if ('folderId' in chat) stub.folderId = chat.folderId ?? null
    if ('modules' in chat) stub.modules = chat.modules ?? null
    return stub
}

/**
 * Replace all ChatStubs in a character's chats array with placeholder Chats.
 * Call this once after decoding database.bin so runtime code only sees Chat objects.
 *
 * Self-healing for hybrid corruption: if a chat carries the `_stub: true`
 * flag *and* a real message array (legacy v1.4.x disk corruption), strip the
 * flag and keep the Chat as-is. Converting it to a placeholder would call
 * stubToPlaceholder, which resets `message` to `[]` — the corruption would
 * become real data loss the moment the user sees the chat list.
 */
export function convertStubsToPlaceholders(chats: ChatOrStub[]): Chat[] {
    return chats.map(c => {
        if (!c) return c as Chat
        if ((c as any)._stub === true && Array.isArray((c as any).message)) {
            const { _stub: _drop, ...rest } = c as any
            return rest as Chat
        }
        return isChatStub(c) ? stubToPlaceholder(c) : (c as Chat)
    })
}

// Classify a chat slot by shape. Used by the chat-data guard's diagnostic
// dump to surface hybrid corruption (the `_stub: true` + message pattern that
// caused widespread chat data loss in v1.4.x).
export type ChatShape = 'stub' | 'placeholder' | 'hybrid' | 'full' | 'empty' | 'neither'

export function classifyChat(c: any): ChatShape {
    if (!c) return 'empty'
    const isStub = c._stub === true
    const isPh = c._placeholder === true
    const hasMessage = Array.isArray(c.message)
    if (isStub && hasMessage) return 'hybrid'
    if (isStub) return 'stub'
    if (isPh) return 'placeholder'
    if (hasMessage) return 'full'
    return 'neither'
}

// ── Hydration state ──────────────────────────────────────────────────────────

function chatKey(chaId: string, chatId: string): string {
    return `${chaId}/${chatId}`
}

/** Hydration in progress — suppress dirty tracking */
export const hydrationInFlight = new Set<string>()

/** Hydration just applied to memory — suppress until next tick */
export const hydrationJustApplied = new Set<string>()

/** Track in-flight hydration promises to avoid duplicate fetches */
const hydrationPromises = new Map<string, Promise<Chat | null>>()

// ── Server fetch/save ───────────────────────────────────────────────────────

export async function fetchChatFromServer(chaId: string, chatIndex: number, chatId: string): Promise<Chat | null> {
    const storage = forageStorage.realStorage
    return storage.fetchChatContent(chaId, chatIndex, chatId)
}

// Opening and saving go through delta sync (chatDeltaSync.ts): only what
// changed crosses the wire for long chats. Exports and backups keep using
// fetchChatFromServer above, which always transfers the whole chat.
const chatDeltaSync = createChatDeltaSync({
    fetchChatContentDelta: (chaId, chatIndex, chatId, base) => forageStorage.realStorage.fetchChatContentDelta(chaId, chatIndex, chatId, base),
    saveChatContentDelta: (chaId, chatIndex, chatId, chat, base) => forageStorage.realStorage.saveChatContentDelta(chaId, chatIndex, chatId, chat, base),
}, indexedDbChatCopies, {
    onReconcileMessages: async (chaId, chatId, apply) => {
        const key = chatKey(chaId, chatId)
        const added = !hydrationJustApplied.has(key)
        hydrationJustApplied.add(key)
        try {
            apply()
            await tick()
        } finally {
            if (added) hydrationJustApplied.delete(key)
        }
    },
    onLateConflict: ({ chaId, chatId, conflictIds }) => {
        recordChatSyncConflict({
            chaId,
            chatId,
            kind: 'conflicting-append',
            conflictIds,
            missingRefIds: [],
            message: 'Chat delta save conflict: conflicting message ID on concurrent append',
            detectedAt: Date.now(),
            proactive: true,
        })
    },
})

const suspendedChatAutosaves = new Map<string, symbol>()

export function isChatAutosaveSuspended(chaId: string, chatId: string): boolean {
    return suspendedChatAutosaves.has(chatKey(chaId, chatId))
}

export function suspendChatAutosave(chaId: string, chatId: string) {
    const key = chatKey(chaId, chatId)
    const suspension = Symbol()
    suspendedChatAutosaves.set(key, suspension)
    return {
        idle: chatDeltaSync.waitForIdleSave(chaId, chatId),
        resume() {
            if (suspendedChatAutosaves.get(key) !== suspension) return false
            return suspendedChatAutosaves.delete(key)
        },
    }
}

export async function saveChatToServer(
    chaId: string,
    chatIndex: number,
    chatId: string,
    chat: Chat,
    opts?: { skipIfDigestMatches?: string },
): Promise<void> {
    try {
        const persisted = await chatDeltaSync.saveChat(chaId, chatIndex, chatId, chat, {
            ...opts,
            skipResultChat: true,
        })
        recordSyncedChatBodyDigest(chaId, chatId, persisted.digest)
        clearChatSyncConflict({ chaId, chatId })
    } catch (err) {
        if (isChatDeltaConflictError(err)) {
            recordChatSyncConflict({
                chaId,
                chatId,
                kind: err.kind,
                conflictIds: err.conflictIds,
                missingRefIds: err.missingRefIds,
                message: err.message,
                detectedAt: Date.now(),
                proactive: false,
            })
        }
        throw err
    }
}

export async function updateChatFromServer(
    chaId: string,
    chatIndex: number,
    chatId: string,
    chat: Chat,
    update: (remote: Chat, original: Chat) => boolean,
    canApply: () => boolean,
    savedBeforeCleanup?: Chat,
): Promise<Chat | null> {
    const persisted = await chatDeltaSync.updateChatFromServer(chaId, chatIndex, chatId, chat, update, canApply, savedBeforeCleanup)
    if (!persisted) return null
    recordSyncedChatBodyDigest(chaId, chatId, persisted.digest)
    return persisted.chat
}

export function clearChatDeltaConflictTracking(
    chaId: string,
    chatId: string,
    opts?: ClearConflictTrackingOptions,
): void {
    chatDeltaSync.clearConflictTracking(chaId, chatId, opts)
}

/**
 * Reload a chat directly from the server, bypassing the `_placeholder` check
 * and waiting for any in-flight save of the same chat to settle first.
 * Used by conflict recovery ("Save copy & resync") to restore server truth.
 */
export async function forceReloadChatFromServer(chaId: string, chatId: string, canReplace?: () => boolean): Promise<boolean> {
    if (!chaId || !chatId) return false
    await chatDeltaSync.waitForIdleSave(chaId, chatId)
    const db = getDatabase()
    const char = db?.characters?.find((c) => c?.chaId === chaId)
    if (!char || !Array.isArray(char.chats)) return false
    const chatIndex = char.chats.findIndex((c) => c?.id === chatId)
    if (chatIndex === -1) return false

    const key = chatKey(chaId, chatId)
    const preFetchMeta = captureChatStubMetadata(char.chats[chatIndex])
    const reloadStillCurrent = chatDeltaSync.captureReloadGuard(chaId, chatId)
    let superseded = false
    const canApply = () => {
        superseded ||= !reloadStillCurrent() || canReplace?.() === false
        return !superseded
    }
    let installed = false
    setChatLoadFailure(key, null)
    try {
        let full: Chat | null
        try {
            full = await chatDeltaSync.fetchChat(chaId, chatIndex, chatId, canApply, (serverChat) => {
                const currentChar = getDatabase()?.characters?.find((c) => c?.chaId === chaId)
                const currentIndex = currentChar?.chats?.findIndex((c) => c?.id === chatId) ?? -1
                if (!currentChar || currentIndex === -1) return

                serverChat.isStreaming = false
                serverChat.activeStreamingDisplayOptimizationMode = undefined
                hydrationJustApplied.add(key)
                installed = true
                preserveChatStubMetadata(preFetchMeta, currentChar.chats[currentIndex], serverChat)
                recordSyncedChatBody(chaId, chatId, serverChat)
                currentChar.chats[currentIndex] = serverChat
                clearChatSyncConflict({ chaId, chatId })
            })
        } catch (error) {
            setChatLoadFailure(key, 'error')
            throw error
        }
        if (!full && canApply()) {
            console.error(`[chatStorage] force reload failed: chat not found on server (${key})`)
            setChatLoadFailure(key, 'missing')
        }
        if (installed) await tick()
        return installed
    } finally {
        if (installed) hydrationJustApplied.delete(key)
    }
}

// ── Hydration ───────────────────────────────────────────────────────────────

/**
 * Check if a specific chat is currently being hydrated (for dirty tracking suppression).
 */
export function isHydrating(chaId: string, chatId: string): boolean {
    const key = chatKey(chaId, chatId)
    return hydrationInFlight.has(key) || hydrationJustApplied.has(key)
}

/**
 * Chats whose last hydration failed, keyed `chaId/chatId`: 'missing' when the
 * server holds no body (404), 'error' for any other failure. The chat screen
 * shows this instead of "loading" forever. A missing body is left as a
 * placeholder, never replaced by an empty chat: an empty save could overwrite
 * messages another device or a backup still holds.
 */
export type ChatLoadFailure = 'missing' | 'error'
export const chatLoadFailures = writable<ReadonlyMap<string, ChatLoadFailure>>(new Map())

function setChatLoadFailure(key: string, failure: ChatLoadFailure | null): void {
    chatLoadFailures.update(failures => {
        if ((failures.get(key) ?? null) === failure) return failures
        const next = new Map(failures)
        if (failure) next.set(key, failure)
        else next.delete(key)
        return next
    })
}

/**
 * Hydrate a placeholder Chat in-place on the character's chats array.
 * If the slot is already a real Chat (not placeholder), returns it as-is.
 * Returns the hydrated Chat, or null if fetch failed.
 */
export async function ensureChatHydrated(
    chats: Chat[],
    index: number,
    chaId: string,
): Promise<Chat | null> {
    const slot = chats[index]
    if (!slot) return null
    if (!slot._placeholder) return slot

    const chatId = slot.id
    if (!chatId) return null
    const key = chatKey(chaId, chatId)

    const preFetchMeta = captureChatStubMetadata(slot)

    // Deduplicate concurrent hydration for the same chat
    const existing = hydrationPromises.get(key)
    if (existing) return existing

    const promise = (async () => {
        hydrationInFlight.add(key)
        setChatLoadFailure(key, null)
        try {
            let full: Chat | null
            try {
                full = await chatDeltaSync.fetchChat(chaId, index, chatId)
            } catch (error) {
                setChatLoadFailure(key, 'error')
                throw error
            }
            if (!full) {
                console.error(`[chatStorage] hydrate failed: chat not found on server (${key})`)
                setChatLoadFailure(key, 'missing')
                return null
            }

            // Clear stale streaming flags: if the app died mid-stream after a
            // save, the server copy can carry isStreaming=true forever.
            // (setDatabase does the same for chats present at boot.)
            full.isStreaming = false
            full.activeStreamingDisplayOptimizationMode = undefined

            // Yield one frame so loading overlay dismissal paints before heavy DOM work
            await new Promise<void>(r => requestAnimationFrame(() => r()))

            const currentIndex = chats.findIndex(chat => chat?.id === chatId)
            if (currentIndex === -1) {
                console.warn(`[chatStorage] hydrate skipped: chat removed before apply (${key})`)
                return null
            }

            const currentSlot = chats[currentIndex]
            if (!currentSlot?._placeholder) {
                return currentSlot
            }

            // Apply to memory — mark JustApplied to suppress the reactive write-back
            hydrationJustApplied.add(key)
            preserveChatStubMetadata(preFetchMeta, currentSlot, full)
            recordSyncedChatBody(chaId, chatId, full)
            chats[currentIndex] = full

            // Wait one tick so Svelte reactivity settles before allowing dirty tracking
            await tick()

            return full
        } finally {
            hydrationJustApplied.delete(key)
            hydrationInFlight.delete(key)
            hydrationPromises.delete(key)
        }
    })()

    hydrationPromises.set(key, promise)
    return promise
}

/**
 * Convenience: ensure the current active chat for a character is hydrated.
 */
export async function ensureCurrentChatReady(
    chats: Chat[],
    chatPage: number,
    chaId: string,
): Promise<Chat | null> {
    return ensureChatHydrated(chats, chatPage, chaId)
}
