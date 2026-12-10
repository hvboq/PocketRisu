import { v4 } from 'uuid'
import { ensureCurrentChatReady } from '../storage/chatStorage'
import type { character } from '../storage/database.svelte'
import { resolveSendTarget } from './sendContext'

/** Capture a stable chat identity before hydration or a selection change. */
export async function prepareComposerTarget(char: character) {
    const chatIndex = char?.chatPage
    const chat = char?.chats?.[chatIndex]
    if (!chat || (chat._placeholder && !chat.id)) return null
    chat.id ||= v4()
    const target = { chaId: char.chaId, chatId: chat.id }
    if (!await ensureCurrentChatReady(char.chats, chatIndex, char.chaId)) return null
    const resolved = resolveSendTarget(target)
    return resolved && !resolved.chat._placeholder ? { target, ...resolved } : null
}
