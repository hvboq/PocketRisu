import { hash64 } from '../storage/chatFingerprint'
import type { Message, PendingContinuation } from '../storage/database.svelte'

export function findPendingContinuation(message: Message | undefined, generationId: string): PendingContinuation | undefined {
    return message?.pendingContinuations?.find(link => link.generationId === generationId)
        ?? (message?.pendingContinuation?.generationId === generationId ? message.pendingContinuation : undefined)
}

export function setPendingContinuation(message: Message, link: PendingContinuation): void {
    const previous = message.pendingContinuation
    const links = (message.pendingContinuations ?? []).filter(existing => existing.generationId !== link.generationId)
    if (previous && previous.generationId !== link.generationId && !links.some(existing => existing.generationId === previous.generationId)) {
        links.push(previous)
    }
    message.pendingContinuations = [...links, link]
    delete message.pendingContinuation
}

export function removePendingContinuation(message: Message, generationId: string): boolean {
    if (!findPendingContinuation(message, generationId)) return false
    if (message.pendingContinuation?.generationId === generationId) delete message.pendingContinuation
    if (message.pendingContinuations) {
        const remaining = message.pendingContinuations.filter(link => link.generationId !== generationId)
        if (remaining.length) message.pendingContinuations = remaining
        else delete message.pendingContinuations
    }
    return true
}

export function replyFingerprint(message: Pick<Message, 'role' | 'swipeId' | 'data'>): string {
    return hash64(`${message.role}:${message.swipeId ?? ''}:${message.data}`)
}

export function rememberReplyBeforeEdit(message: Message): void {
    if (message.role === 'char' && message.chatId && message.generationInfo?.generationId === message.chatId) {
        message.generatedReplyFingerprint ??= replyFingerprint(message)
    }
}

export function markPendingContinuationApplied(message: Message, generationId: string): void {
    const link = findPendingContinuation(message, generationId)
    if (!link) return
    const appliedFingerprint = replyFingerprint(message)
    if (link.appliedFingerprint !== appliedFingerprint) {
        setPendingContinuation(message, { ...link, applied: true, appliedFingerprint })
    }
}

export function syncSelectedSwipe(message: Message): number | undefined {
    const { swipes, swipeId } = message
    if (Array.isArray(swipes) && swipeId !== undefined && Number.isInteger(swipeId) && swipeId >= 0 && swipeId < swipes.length) {
        swipes[swipeId] = message.data
        return swipeId
    }
}

// Continue appends to the last reply. Update it in place: a new object
// dropped its swipes, name and disabled state. The original chatId stays,
// since older jobs match on it (jobRecovery secondary match).
export function writeContinuedMessage(
    messages: Message[],
    index: number,
    update: Pick<Message, 'role' | 'data' | 'saying' | 'time' | 'generationInfo' | 'promptInfo'>,
    newChatId: string,
){
    const target = messages[index]
    if(!target){
        messages[index] = { ...update, chatId: newChatId }
        return
    }
    const changed = update.data !== target.data
    Object.assign(target, update)
    if (changed) markPendingContinuationApplied(target, newChatId)
    target.chatId ??= newChatId
    syncSelectedSwipe(target)
}
