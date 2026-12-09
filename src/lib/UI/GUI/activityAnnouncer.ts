import type { ChatSyncConflict } from 'src/ts/status/chatSyncConflict'
import type { ReplyReceipt } from 'src/ts/status/replyActivity'
import type { RequestPhase, RequestStatusEntry } from 'src/ts/status/requestStatus'
import type { ChatTarget } from 'src/ts/process/sendTarget'

export interface ActivityAnnouncementSnapshot {
    unreadKeys: ReadonlySet<string>
    conflictKeys: ReadonlySet<string>
    statusPhases: ReadonlyMap<string, RequestPhase>
}

export interface ActivityAnnouncementLabels {
    announceReplyReady: string
    announceStalled: string
    announceFailed: string
    announceConflict: string
    fallbackCharacter: string
    fallbackChat: string
}

export interface ActivityAnnouncementInput {
    unread: ReadonlyMap<string, ReplyReceipt>
    conflicts: ReadonlyMap<string, ChatSyncConflict>
    statuses: ReadonlyMap<string, RequestStatusEntry>
    activeTarget?: Partial<ChatTarget> | null
    resolveNames: (target: Partial<ChatTarget>) => { character?: string; chat?: string }
}

export function createActivitySnapshot(
    unread: ReadonlyMap<string, ReplyReceipt>,
    conflicts: ReadonlyMap<string, ChatSyncConflict>,
    statuses: ReadonlyMap<string, RequestStatusEntry>,
): ActivityAnnouncementSnapshot {
    const statusPhases = new Map<string, RequestPhase>()
    for (const [id, entry] of statuses) {
        statusPhases.set(id, entry.phase)
    }
    return {
        unreadKeys: new Set(unread.keys()),
        conflictKeys: new Set(conflicts.keys()),
        statusPhases,
    }
}

function formatMessage(template: string, character: string, chat: string): string {
    return template.replace('{character}', character).replace('{chat}', chat)
}

export function diffActivityAnnouncements(
    prev: ActivityAnnouncementSnapshot,
    next: ActivityAnnouncementInput,
    labels: ActivityAnnouncementLabels,
): { polite: string[]; assertive: string[]; snapshot: ActivityAnnouncementSnapshot } {
    const polite: string[] = []
    const assertive: string[] = []

    for (const [key, receipt] of next.unread) {
        if (prev.unreadKeys.has(key)) continue
        if (
            next.activeTarget?.chaId === receipt.chaId
            && next.activeTarget?.chatId === receipt.chatId
        ) {
            continue
        }
        const names = next.resolveNames(receipt)
        polite.push(
            formatMessage(
                labels.announceReplyReady,
                names.character || labels.fallbackCharacter,
                names.chat || labels.fallbackChat,
            ),
        )
    }

    for (const [id, entry] of next.statuses) {
        const prevPhase = prev.statusPhases.get(id)
        if (prevPhase === entry.phase) continue
        if (entry.phase !== 'stalled' && entry.phase !== 'failed') continue
        const names = entry.chaId && entry.chatId
            ? next.resolveNames({ chaId: entry.chaId, chatId: entry.chatId })
            : {}
        const charName = names.character || entry.charName || labels.fallbackCharacter
        const chatName = names.chat || entry.chatName || labels.fallbackChat
        const template = entry.phase === 'stalled' ? labels.announceStalled : labels.announceFailed
        assertive.push(formatMessage(template, charName, chatName))
    }

    for (const [key, conflict] of next.conflicts) {
        if (prev.conflictKeys.has(key)) continue
        const names = next.resolveNames(conflict)
        assertive.push(
            formatMessage(
                labels.announceConflict,
                names.character || labels.fallbackCharacter,
                names.chat || labels.fallbackChat,
            ),
        )
    }

    return {
        polite,
        assertive,
        snapshot: createActivitySnapshot(next.unread, next.conflicts, next.statuses),
    }
}
