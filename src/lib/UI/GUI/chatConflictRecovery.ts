import { get } from 'svelte/store'
import { v4 } from 'uuid'
import { notifyError, notifySuccess } from 'src/ts/alert'
import { language } from 'src/lang'
import { getChatNavigationToken } from 'src/ts/characters'
import { reissueMessageIds } from 'src/ts/chatClone'
import {
    downloadFile,
    flushSaves,
    requestImmediateSave,
    trackCharacterForSave,
    trackChatForSave,
} from 'src/ts/globalApi.svelte'
import { resolveChatTarget, type ChatTarget } from 'src/ts/process/sendTarget'
import {
    chatSyncConflicts,
    getChatSyncConflict,
} from 'src/ts/status/chatSyncConflict'
import { clonePlainChatSnapshot } from 'src/ts/storage/chatDeltaSync'
import { computeClientChatBodyDigest } from 'src/ts/storage/chatBodyDigest'
import {
    clearChatDeltaConflictTracking,
    forceReloadChatFromServer,
} from 'src/ts/storage/chatStorage'
import type { Chat } from 'src/ts/storage/database.svelte'
import {
    activityLabels,
    mutationBlocked,
    showConversation,
} from './conversationActivity'

/**
 * Remove only the specified dangling message IDs from chat metadata
 * (`bookmarks`, `bookmarkNames`, `hypaV3Data.summaries[].chatMemos`).
 * Valid references and `null` HypaV3 first-message markers are preserved.
 */
export function pruneMissingMessageRefs(chat: Chat, missingRefIds: Iterable<string>): number {
    const missing = new Set<string>()
    for (const id of missingRefIds) {
        if (id) missing.add(id)
    }
    if (missing.size === 0) return 0

    let removed = 0
    if (Array.isArray(chat.bookmarks)) {
        const before = chat.bookmarks.length
        chat.bookmarks = chat.bookmarks.filter((id) => !missing.has(id))
        removed += before - chat.bookmarks.length
    }
    if (chat.bookmarkNames && typeof chat.bookmarkNames === 'object') {
        for (const id of missing) {
            if (Object.prototype.hasOwnProperty.call(chat.bookmarkNames, id)) {
                delete chat.bookmarkNames[id]
                removed++
            }
        }
    }
    if (Array.isArray(chat.hypaV3Data?.summaries)) {
        for (const summary of chat.hypaV3Data.summaries) {
            if (!Array.isArray(summary?.chatMemos)) continue
            const before = summary.chatMemos.length
            summary.chatMemos = summary.chatMemos.filter(
                (memo) => typeof memo !== 'string' || !missing.has(memo),
            )
            removed += before - summary.chatMemos.length
        }
    }
    return removed
}

function remapMetadataMessageId(chat: Chat, oldId: string, newId: string): void {
    if (Array.isArray(chat.bookmarks)) {
        chat.bookmarks = chat.bookmarks.map((id) => (id === oldId ? newId : id))
    }
    if (chat.bookmarkNames && Object.prototype.hasOwnProperty.call(chat.bookmarkNames, oldId)) {
        chat.bookmarkNames[newId] = chat.bookmarkNames[oldId]
        delete chat.bookmarkNames[oldId]
    }
    if (Array.isArray(chat.hypaV3Data?.summaries)) {
        for (const summary of chat.hypaV3Data.summaries) {
            if (!Array.isArray(summary?.chatMemos)) continue
            summary.chatMemos = summary.chatMemos.map((memo) => (memo === oldId ? newId : memo))
        }
    }
}

/**
 * Resolve concurrent-append ID collisions in-place without losing any message.
 * - If multiple messages share a colliding ID, keep the first (server-acknowledged)
 *   message's ID intact and assign fresh IDs to subsequent colliding copies.
 * - If a single local message holds a colliding ID (diverged content vs. server),
 *   assign it a fresh ID and remap matching bookmark/HypaV3 refs to the new ID.
 */
export function reissueConflictingMessageIds(
    chat: Chat,
    conflictIds: Iterable<string>,
    newIdFactory: () => string = v4,
): string[] {
    const conflicts = new Set<string>()
    for (const id of conflictIds) {
        if (id) conflicts.add(id)
    }
    if (conflicts.size === 0 || !Array.isArray(chat.message)) return []

    const counts = new Map<string, number>()
    for (const msg of chat.message) {
        if (msg?.chatId && conflicts.has(msg.chatId)) {
            counts.set(msg.chatId, (counts.get(msg.chatId) ?? 0) + 1)
        }
    }

    const seenFirst = new Set<string>()
    const reissued: string[] = []
    for (const msg of chat.message) {
        const id = msg?.chatId
        if (!id || !conflicts.has(id)) continue
        const total = counts.get(id) ?? 0
        if (total > 1) {
            if (!seenFirst.has(id)) {
                seenFirst.add(id)
                continue
            }
            const freshId = newIdFactory()
            msg.chatId = freshId
            reissued.push(freshId)
        } else {
            const freshId = newIdFactory()
            msg.chatId = freshId
            remapMetadataMessageId(chat, id, freshId)
            reissued.push(freshId)
        }
    }
    return reissued
}

async function saveRepairedChat(target: ChatTarget): Promise<boolean> {
    trackChatForSave(target.chaId, target.chatId)
    return await flushSaves({ persistOnDisk: true }) && !getChatSyncConflict(get(chatSyncConflicts), target)
}

/**
 * In-place non-destructive auto-repair for `unresolved-ref` and `conflicting-append`
 * sync conflicts. Scopes conflict-tracking cleanup strictly to the repaired IDs.
 */
export async function repairChatSyncConflictInPlace(target: ChatTarget): Promise<boolean> {
    if (mutationBlocked(target)) return false
    const conflict = getChatSyncConflict(get(chatSyncConflicts), target)
    const loc = resolveChatTarget(target)
    if (!conflict || !loc || loc.chat._placeholder) return false

    if (conflict.kind === 'unresolved-ref') {
        pruneMissingMessageRefs(loc.chat, conflict.missingRefIds)
        clearChatDeltaConflictTracking(target.chaId, target.chatId, {
            missingRefIds: conflict.missingRefIds,
        })
    } else if (conflict.kind === 'conflicting-append') {
        reissueConflictingMessageIds(loc.chat, conflict.conflictIds)
        clearChatDeltaConflictTracking(target.chaId, target.chatId, {
            clearLateConflicts: true,
            conflictIds: conflict.conflictIds,
        })
    } else {
        return false
    }

    if (!await saveRepairedChat(target)) return false
    notifySuccess(activityLabels().conflictRepaired)
    return true
}

function createConflictCopyName(
    originalName: string,
    suffix: string,
    existingChats: readonly { name?: string }[],
): string {
    const base = (originalName || 'Chat').trim()
    let copyIndex = 1
    let candidate = `${base} (${suffix})`
    while (existingChats.some((c) => c?.name === candidate)) {
        copyIndex++
        candidate = `${base} (${suffix} ${copyIndex})`
    }
    return candidate
}

const pendingCopies = new WeakMap<Chat, { id: string; originalDigest: string }>()

/** Persist the conflict copy before replacing local edits with the server version. */
export async function saveConflictCopyAndResync(target: ChatTarget): Promise<boolean> {
    if (mutationBlocked(target)) return false
    const loc = resolveChatTarget(target)
    if (!loc || loc.chat._placeholder) return false

    const navigationToken = getChatNavigationToken()
    const original = loc.chat
    const originalDigest = computeClientChatBodyDigest(original)
    const pending = pendingCopies.get(original)
    let copy = pending?.originalDigest === originalDigest ? loc.char.chats.find(chat => chat.id === pending.id) : undefined
    if (!copy) {
        const conflict = getChatSyncConflict(get(chatSyncConflicts), target)
        const snapshot = clonePlainChatSnapshot(original)
        if (conflict?.missingRefIds?.length) pruneMissingMessageRefs(snapshot, conflict.missingRefIds)
        const sourceMessageIds = Array.isArray(snapshot.message) ? snapshot.message.map(m => m?.chatId) : []
        copy = reissueMessageIds(snapshot, sourceMessageIds)
        copy.name = createConflictCopyName(copy.name, activityLabels().conflictCopySuffix, loc.char.chats)
        copy.id = v4()
        const selectedChat = loc.char.chats[loc.char.chatPage]
        loc.char.chats.unshift(copy)
        if (selectedChat) loc.char.chatPage = loc.char.chats.indexOf(selectedChat)
        pendingCopies.set(original, { id: copy.id, originalDigest })
    }
    trackChatForSave(target.chaId, copy.id)
    trackCharacterForSave(target.chaId)

    if (!await flushSaves({ persistOnDisk: true, deferredChat: target })) return false
    const originalUnchanged = () => resolveChatTarget(target)?.chat === original &&
        computeClientChatBodyDigest(original) === originalDigest
    if (!originalUnchanged()) return false
    try {
        if (!await forceReloadChatFromServer(target.chaId, target.chatId, originalUnchanged)) return false
    } catch {
        notifyError(language.errors.chatLoadFailed)
        return false
    }
    pendingCopies.delete(original)
    void requestImmediateSave()
    if (navigationToken === getChatNavigationToken()) {
        await showConversation({ chaId: target.chaId, chatId: copy.id })
    }
    notifySuccess(activityLabels().conflictCopySaved.replace('{chat}', copy.name))
    return true
}

/**
 * Immediately download the local conflicted chat as a standard `risuChat` v2 JSON
 * backup without requiring hydration or server access.
 */
export async function exportConflictedChatBackup(target: ChatTarget): Promise<boolean> {
    if (mutationBlocked(target)) return false
    const loc = resolveChatTarget(target)
    if (!loc || loc.chat._placeholder) return false

    const snapshot = clonePlainChatSnapshot(loc.chat)
    const folders = snapshot.folderId
        ? (loc.char.chatFolders?.filter((f) => f.id === snapshot.folderId) ?? [])
        : []
    const payload = new TextEncoder().encode(JSON.stringify({
        type: 'risuChat',
        ver: 2,
        data: snapshot,
        folders,
    }))
    const filename = `${loc.char.name || 'chat'}_${new Date().toJSON()}_conflict_backup`
        .replace(/[<>:"/\\|?*\.\,]/g, '') + '.json'
    await downloadFile(filename, payload)
    return true
}

/**
 * Retry saving a chat whose sync attempts were exhausted.
 */
export async function retryChatSyncConflict(target: ChatTarget): Promise<boolean> {
    if (mutationBlocked(target)) return false
    const loc = resolveChatTarget(target)
    if (!loc || loc.chat._placeholder) return false

    return saveRepairedChat(target)
}
