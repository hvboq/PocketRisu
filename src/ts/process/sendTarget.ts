import { v4 } from 'uuid'
import { get } from 'svelte/store'
import { requestImmediateSave, trackChatForSave } from '../globalApi.svelte'
import { DBState, selectedCharID } from '../stores.svelte'

export type ChatTarget = { chaId: string, chatId: string }
export type SendTarget = Partial<ChatTarget>

/** Resolve the conversation by both persisted IDs without consulting selection. */
export function resolveChatTarget(target: Partial<ChatTarget>, db = DBState.db) {
    if (!target.chaId || !target.chatId) return null
    const charIdx = db.characters.findIndex(char => char?.chaId === target.chaId)
    const char = db.characters[charIdx]
    const chatIdx = char?.chats?.findIndex(chat => chat?.id === target.chatId) ?? -1
    if (charIdx < 0 || chatIdx < 0 || db.characters.findIndex((c, i) => i > charIdx && c?.chaId === target.chaId) >= 0 ||
        char.chats.findIndex((c, i) => i > chatIdx && c?.id === target.chatId) >= 0) return null
    const chat = char.chats[chatIdx]
    return chat ? { char, chat, charIdx, chatIdx } : null
}

/** The chat a send writes to: the explicit target, or the one on screen when it starts. */
export function getSendTarget(targetChaId?: string, targetChatId?: string): SendTarget {
    if (targetChaId !== undefined || targetChatId !== undefined) {
        return { chaId: targetChaId, chatId: targetChatId }
    }
    const char = DBState.db.characters[get(selectedCharID)]
    return { chaId: char?.chaId, chatId: char?.chats?.[char.chatPage]?.id }
}

/** Legacy rooms acquire an ID at the start of a mutating action. */
export function captureSendTarget(): SendTarget {
    const char = DBState.db.characters[get(selectedCharID)]
    const chat = char?.chats?.[char.chatPage]
    if (chat && !chat._placeholder) chat.id ??= v4()
    return { chaId: char?.chaId, chatId: chat?.id }
}

/**
 * Only the chat on screen is saved on its own. If the user moved to another
 * chat while the reply came in, queue the send's chat, or the reply is lost
 * on reload (its server job is already claimed).
 */
export function saveSendTargetIfHidden({ chaId, chatId }: SendTarget) {
    if (!chaId || !chatId) return
    const target = DBState.db.characters.find((c) => c?.chaId === chaId)?.chats?.find((c) => c?.id === chatId)
    // Gone, or reloaded as an unloaded placeholder: nothing to save.
    if (!target || target._placeholder) return
    const shown = DBState.db.characters[get(selectedCharID)]
    if (shown?.chaId === chaId && shown?.chats?.[shown.chatPage]?.id === chatId) return
    trackChatForSave(chaId, chatId)
    void requestImmediateSave()
}
