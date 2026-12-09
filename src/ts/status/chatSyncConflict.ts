import { derived, writable, type Readable } from 'svelte/store'
import { replyKey } from './replyActivity'
import type { ChatTarget } from '../process/sendTarget'
import type { ChatDeltaConflictKind } from '../storage/chatDeltaSync'

export interface ChatSyncConflict {
    chaId: string
    chatId: string
    kind: ChatDeltaConflictKind
    conflictIds: string[]
    missingRefIds: string[]
    message: string
    detectedAt: number
    /** True when detected proactively via onLateConflict before a save actually threw. */
    proactive?: boolean
}

const conflicts = writable<ReadonlyMap<string, ChatSyncConflict>>(new Map())
export const chatSyncConflicts: Readable<ReadonlyMap<string, ChatSyncConflict>> = {
    subscribe: conflicts.subscribe,
}

export function getChatSyncConflict(
    map: ReadonlyMap<string, ChatSyncConflict>,
    target: Pick<ChatTarget, 'chaId' | 'chatId'>,
): ChatSyncConflict | undefined {
    return map.get(replyKey(target))
}

export function recordChatSyncConflict(conflict: ChatSyncConflict): void {
    const key = replyKey(conflict)
    conflicts.update((m) => new Map(m).set(key, {
        ...conflict,
        conflictIds: [...conflict.conflictIds],
        missingRefIds: [...conflict.missingRefIds],
    }))
}

export function clearChatSyncConflict(target: Pick<ChatTarget, 'chaId' | 'chatId'>): void {
    const key = replyKey(target)
    conflicts.update((m) => {
        if (!m.has(key)) return m
        const next = new Map(m)
        next.delete(key)
        return next
    })
}

export function forgetCharacterConflicts(chaId: string): void {
    conflicts.update((m) => {
        let changed = false
        const next = new Map<string, ChatSyncConflict>()
        for (const [k, v] of m) {
            if (v.chaId === chaId) changed = true
            else next.set(k, v)
        }
        return changed ? next : m
    })
}

export function resetChatSyncConflicts(): void {
    conflicts.set(new Map())
}

export const totalSyncConflicts: Readable<number> = derived(chatSyncConflicts, (m) => m.size)

export const conflictsByCharacter: Readable<ReadonlyMap<string, ChatSyncConflict[]>> = derived(
    chatSyncConflicts,
    (m) => {
        const byChar = new Map<string, ChatSyncConflict[]>()
        for (const item of m.values()) {
            const list = byChar.get(item.chaId)
            if (list) list.push(item)
            else byChar.set(item.chaId, [item])
        }
        return byChar
    },
)
