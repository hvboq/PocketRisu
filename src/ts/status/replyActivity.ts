import { derived, writable, type Readable } from 'svelte/store'
import { generationStates } from '../process/generationState'
import type { ChatTarget } from '../process/sendTarget'

export type ReplyReceipt = ChatTarget & { runId: string, messageId: string, completedAt: number }
export function replyKey(target: Pick<ChatTarget, 'chaId' | 'chatId'>): string {
    return `${target.chaId}\0${target.chatId}`
}
export function getUnreadReply(map: ReadonlyMap<string, ReplyReceipt>, target: Pick<ChatTarget, 'chaId' | 'chatId'>): ReplyReceipt | undefined {
    return map.get(replyKey(target))
}
const receipts = writable<ReadonlyMap<string, ReplyReceipt>>(new Map())
export const unreadReplies: Readable<ReadonlyMap<string, ReplyReceipt>> = { subscribe: receipts.subscribe }
const handled = new Set<string>()

export function recordReplyReady(receipt: ReplyReceipt): void {
    const key = JSON.stringify([receipt.chaId, receipt.chatId, receipt.runId])
    if (handled.has(key)) return
    handled.add(key)
    if (handled.size > 1024) handled.delete(handled.values().next().value)
    const mapKey = replyKey(receipt)
    receipts.update(m => (m.get(mapKey)?.completedAt ?? -Infinity) > receipt.completedAt
        ? m : new Map(m).set(mapKey, { ...receipt }))
}
export function markReplyViewed(target: ChatTarget, expectedRunId?: string): void {
    const mapKey = replyKey(target)
    receipts.update(m => {
        const current = m.get(mapKey)
        if (!current || current.chaId !== target.chaId || (expectedRunId && expectedRunId !== current.runId)) return m
        const next = new Map(m)
        next.delete(mapKey)
        return next
    })
}
export function markAllRepliesViewed(): void {
    receipts.update(m => {
        if (m.size === 0) return m
        for (const receipt of m.values()) {
            const key = JSON.stringify([receipt.chaId, receipt.chatId, receipt.runId])
            handled.add(key)
            if (handled.size > 1024) handled.delete(handled.values().next().value)
        }
        return new Map()
    })
}
export function forgetChat(target: ChatTarget) { markReplyViewed(target) }
export function forgetCharacter(chaId: string) {
    receipts.update(m => new Map([...m].filter(([, r]) => r.chaId !== chaId)))
}
export function resetReplyActivity() { handled.clear(); receipts.set(new Map()) }

export type CharacterActivity = { running: ChatTarget[], unread: ReplyReceipt[] }
export const activityByCharacter = derived([generationStates, unreadReplies], ([states, unread]) => {
    const activity = new Map<string, CharacterActivity>()
    function forCharacter(id: string) {
        if (!activity.has(id)) activity.set(id, { running: [], unread: [] })
        return activity.get(id)!
    }
    for (const [chatId, state] of states) {
        if (state.charId) forCharacter(state.charId).running.push({ chaId: state.charId, chatId })
    }
    for (const receipt of unread.values()) forCharacter(receipt.chaId).unread.push(receipt)
    return activity
})
export const totalUnreadChats = derived(unreadReplies, m => m.size)
export const totalRunningChats = derived(generationStates, m => m.size)
