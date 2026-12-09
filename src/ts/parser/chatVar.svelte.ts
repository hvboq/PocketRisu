import { get } from 'svelte/store'
import { DBState, selectedCharID } from '../stores.svelte'
import type { Database, Chat, character } from '../storage/database.svelte'
import type { simpleCharacterArgument } from './parser.svelte'
import { parseKeyValue } from '../util'

export interface ParserContext {
    db?: Database
    triggerId?: string
    char?: character | simpleCharacterArgument
    chat?: Chat
    toggleSnapshot?: Record<string, string>
}

let activeParserContext: ParserContext | null = null

export function getActiveParserContext(): ParserContext | null {
    return activeParserContext
}

export function runWithParserContext<T>(ctx: ParserContext, fn: () => T & (T extends PromiseLike<unknown> ? never : unknown)): T {
    const prev = activeParserContext
    activeParserContext = {
        db: ctx.db ?? prev?.db,
        triggerId: ctx.triggerId ?? prev?.triggerId,
        char: ctx.char ?? prev?.char,
        chat: ctx.chat ?? prev?.chat,
        toggleSnapshot: ctx.toggleSnapshot ?? prev?.toggleSnapshot,
    }
    try {
        const result = fn()
        if (typeof (result as { then?: unknown })?.then === 'function') throw new TypeError('Parser contexts must be synchronous')
        return result
    } finally {
        activeParserContext = prev
    }
}

export function getChatVar(key:string): string {
    if (activeParserContext?.chat) {
        const ctxChar = activeParserContext.char as character | undefined
        return getChatVarOf(activeParserContext.chat, key, ctxChar?.defaultVariables)
    }
    const selectedChar = get(selectedCharID)
    const char = DBState.db.characters[selectedChar]
    if(!char){
        return 'null'
    }
    return getChatVarOf(char.chats[char.chatPage], key, char.defaultVariables)
}

/** getChatVar for a given chat instead of the open one. */
export function getChatVarOf(chat:Chat, key:string, defaultVariables?:string): string {
    chat.scriptstate ??= {}
    const state = (chat.scriptstate['$' + key])
    if(state === undefined || state === null){
        const defaults = parseKeyValue(defaultVariables).concat(parseKeyValue((activeParserContext?.db ?? DBState.db).templateDefaultVariables))
        const findResult = defaults.find((f) => {
            return f[0] === key
        })
        if(findResult){
            return findResult[1]
        }
        return 'null'
    }
    return state.toString()
}

export function setChatVar(key:string, value:string): boolean {
    if (activeParserContext?.chat) {
        return setChatVarOf(activeParserContext.chat, key, value)
    }
    const selectedChar = get(selectedCharID)
    return setChatVarOf(DBState.db.characters[selectedChar].chats[DBState.db.characters[selectedChar].chatPage], key, value)
}

/** setChatVar for a given chat instead of the open one. */
export function setChatVarOf(chat:Chat, key:string, value:string): boolean {
    chat.scriptstate ??= {}

    const stateKey = '$' + key
    if(chat.scriptstate[stateKey] === value){
        return false
    }

    chat.scriptstate[stateKey] = value
    return true
}

export function getGlobalChatVar(key:string): string {
    if (activeParserContext?.toggleSnapshot && key.startsWith('toggle_')) {
        return activeParserContext.toggleSnapshot[key] ?? 'null'
    }
    return DBState.db.globalChatVariables[key] ?? 'null'
}
