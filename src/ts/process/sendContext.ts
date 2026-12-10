import { get } from 'svelte/store'
import { DBState, selectedCharID } from 'src/ts/stores.svelte'
import type {
    botPreset,
    character,
    Chat,
    customscript,
    Database,
    FormatingOrderItem,
} from 'src/ts/storage/database.svelte'
import type { PromptItem, PromptSettings } from 'src/ts/process/prompt'
import rfdc from 'rfdc'

const rfdcClone = rfdc({ circles: true })

function cloneValue<T>(data: T): T {
    try {
        return structuredClone(data)
    } catch {
        return rfdcClone(data)
    }
}

export interface SendPresetSnapshot {
    presetName: string
    mainPrompt: string
    jailbreak: string
    globalNote: string
    promptPreprocess: boolean
    additionalPrompt: string
    descriptionPrefix: string
    promptTemplate: PromptItem[] | null
    promptSettings: PromptSettings
    formatingOrder: FormatingOrderItem[]
    bias: [string, number][]
    groupTemplate: string
    maxContext: number
    maxResponse: number
    aiModel: string
    subModel: string
    temperature: number
    frequencyPenalty: number
    PresensePenalty: number
    top_p: number
    top_k: number
    min_p: number
    top_a: number
    repetition_penalty: number
    outputImageModal: boolean
    presetRegex: customscript[]
    customPromptTemplateToggle: string
    templateDefaultVariables: string
    moduleIntergration: string
    igpPrompt: string
    jailbreakToggle: boolean
    chainOfThought: boolean
    automaticCachePoint: boolean
    removeIncompleteResponse: boolean
    autoContinueMinTokens: number
    autoContinueChat: boolean
    promptInfoInsideChat: boolean
    promptTextInfoInsideChat: boolean
}

export interface ActiveSendContext {
    chaId: string
    chatId: string
    generationId?: string
    triggerId?: string | null
    toggleSnapshot?: Record<string, string>
    presetSnapshot?: SendPresetSnapshot
}

export interface ResolvedSendTarget {
    char: character
    chat: Chat
    charIndex: number
    chatIndex: number
}

// Synchronous-only context stack for CBS, chatVar, modules, and util helpers.
// JS is single-threaded: callers MUST NOT keep a frame active across `await`.
const sendContextStack: ActiveSendContext[] = []

export function getActiveSendContext(): ActiveSendContext | null {
    return sendContextStack.length > 0 ? sendContextStack[sendContextStack.length - 1] : null
}

export function withSendContext<T>(ctx: ActiveSendContext | null | undefined, fn: () => T): T {
    if (!ctx) return fn()
    sendContextStack.push(ctx)
    try {
        return fn()
    } finally {
        sendContextStack.pop()
    }
}

export function resolveSendTarget(
    target: { chaId?: string, chatId?: string } | null | undefined,
    dbArg?: Database,
): ResolvedSendTarget | null {
    const db = dbArg ?? (DBState?.db as Database | undefined)
    if (!db || !Array.isArray(db.characters) || !target?.chaId) return null

    const charIndex = db.characters.findIndex((c) => c?.chaId === target.chaId)
    if (charIndex === -1) return null

    const char = db.characters[charIndex]
    if (!char || !Array.isArray(char.chats)) return null

    let chatIndex = -1
    if (target.chatId) {
        chatIndex = char.chats.findIndex((c) => c?.id === target.chatId)
    } else if (typeof char.chatPage === 'number' && char.chatPage >= 0 && char.chatPage < char.chats.length) {
        chatIndex = char.chatPage
    }
    if (chatIndex === -1) return null

    const chat = char.chats[chatIndex]
    if (!chat) return null

    return { char, chat, charIndex, chatIndex }
}

export function getLiveSelectedTarget(dbArg?: Database): ResolvedSendTarget | null {
    const db = dbArg ?? (DBState?.db as Database | undefined)
    if (!db || !Array.isArray(db.characters)) return null
    const charIndex = get(selectedCharID)
    if (typeof charIndex !== 'number' || charIndex < 0) return null
    const char = db.characters[charIndex]
    if (!char || !Array.isArray(char.chats)) return null
    const chatIndex = char.chatPage
    if (typeof chatIndex !== 'number' || chatIndex < 0 || chatIndex >= char.chats.length) return null
    const chat = char.chats[chatIndex]
    if (!chat) return null
    return { char, chat, charIndex, chatIndex }
}

export function snapshotChatToggles(chat: Chat | undefined, dbArg?: Database): Record<string, string> {
    const db = dbArg ?? (DBState?.db as Database | undefined)
    const snapshot: Record<string, string> = {}
    const globalVars = db?.globalChatVariables ?? {}
    for (const [key, value] of Object.entries(globalVars)) {
        if (key.startsWith('toggle_') && value !== undefined) {
            snapshot[key] = value
        }
    }
    if (!db?.disableToggleBinding && chat?.savedToggleValues) {
        const clear = new Set(chat.savedToggleUnsetKeys ?? [])
        for (const key of clear) {
            if (chat.savedToggleValues[key] === undefined) {
                delete snapshot[key]
            }
        }
        for (const [key, value] of Object.entries(chat.savedToggleValues)) {
            if (value !== undefined) {
                snapshot[key] = value
            }
        }
    }
    return snapshot
}

export function getEffectiveToggleValue(key: string, dbArg?: Database): string | undefined {
    if (key.startsWith('toggle_')) {
        const ctx = getActiveSendContext()
        if (ctx?.toggleSnapshot) {
            return ctx.toggleSnapshot[key]
        }
    }
    const db = dbArg ?? (DBState?.db as Database | undefined)
    return db?.globalChatVariables?.[key]
}

function normalizePromptRole(role: unknown): 'user' | 'system' | 'assistant' | null {
    if (role === 'user' || role === 'system' || role === 'assistant') return role
    if (role === 'bot' || role === 'char' || role === 'model') return 'assistant'
    return null
}

function normalizeCacheRole(role: unknown): 'user' | 'system' | 'assistant' | 'all' {
    if (role === 'user' || role === 'system' || role === 'assistant' || role === 'all') return role
    if (role === 'bot' || role === 'char' || role === 'model') return 'assistant'
    return 'all'
}

function normalizePromptTemplateCopy(template: PromptItem[] | null | undefined): PromptItem[] | null {
    if (!Array.isArray(template)) return null
    const normalized = cloneValue(template) as any[]
    for (const item of normalized) {
        if (!item || typeof item !== 'object') continue
        switch (item.type) {
            case 'plain':
            case 'jailbreak':
            case 'cot':
                item.role = normalizePromptRole(item.role) ?? 'system'
                break
            case 'persona':
            case 'description':
            case 'authornote':
            case 'memory':
                if (item.role2 !== undefined && item.role2 !== null) {
                    item.role2 = normalizePromptRole(item.role2) ?? 'system'
                }
                break
            case 'cache':
                item.role = normalizeCacheRole(item.role)
                break
        }
    }
    return normalized as PromptItem[]
}

const DEFAULT_PROMPT_SETTINGS: PromptSettings = {
    assistantPrefill: '',
    postEndInnerFormat: '',
    sendChatAsSystem: false,
    sendName: false,
    utilOverride: false,
    maxThoughtTagDepth: -1,
}

export function snapshotPresetForChat(chat: Chat | undefined, dbArg?: Database): SendPresetSnapshot {
    const db = (dbArg ?? DBState?.db ?? {}) as Partial<Database>
    const presets = Array.isArray(db.botPresets) ? db.botPresets : []
    const activePresetIndex = typeof db.botPresetsId === 'number' ? db.botPresetsId : -1

    let boundPreset: botPreset | undefined
    if (chat?.bindedBotPreset) {
        const idx = presets.findIndex((p) => p?.id === chat.bindedBotPreset)
        if (idx >= 0 && idx !== activePresetIndex) {
            boundPreset = presets[idx]
        }
    }

    const activePreset = activePresetIndex >= 0 ? presets[activePresetIndex] : undefined
    const promptSettings = cloneValue(
        boundPreset
            ? (boundPreset.promptSettings ?? DEFAULT_PROMPT_SETTINGS)
            : (db.promptSettings ?? DEFAULT_PROMPT_SETTINGS)
    )
    promptSettings.maxThoughtTagDepth ??= -1

    return {
        presetName: boundPreset ? (boundPreset.name ?? '') : (activePreset?.name ?? ''),
        mainPrompt: boundPreset ? (boundPreset.mainPrompt ?? db.mainPrompt ?? '') : (db.mainPrompt ?? ''),
        jailbreak: boundPreset ? (boundPreset.jailbreak ?? db.jailbreak ?? '') : (db.jailbreak ?? ''),
        globalNote: boundPreset ? (boundPreset.globalNote ?? db.globalNote ?? '') : (db.globalNote ?? ''),
        promptPreprocess: boundPreset ? (boundPreset.promptPreprocess ?? db.promptPreprocess ?? false) : (db.promptPreprocess ?? false),
        additionalPrompt: db.additionalPrompt ?? '',
        descriptionPrefix: db.descriptionPrefix ?? '',
        promptTemplate: boundPreset
            ? normalizePromptTemplateCopy(boundPreset.promptTemplate)
            : normalizePromptTemplateCopy(db.promptTemplate),
        promptSettings,
        formatingOrder: cloneValue(
            boundPreset ? (boundPreset.formatingOrder ?? db.formatingOrder ?? []) : (db.formatingOrder ?? [])
        ),
        bias: cloneValue(
            boundPreset ? (boundPreset.bias ?? db.bias ?? []) : (db.bias ?? [])
        ),
        groupTemplate: boundPreset ? (boundPreset.groupTemplate ?? '') : (db.groupTemplate ?? ''),
        maxContext: boundPreset ? (boundPreset.maxContext ?? db.maxContext ?? 4000) : (db.maxContext ?? 4000),
        maxResponse: boundPreset ? (boundPreset.maxResponse ?? db.maxResponse ?? 500) : (db.maxResponse ?? 500),
        aiModel: boundPreset ? (boundPreset.aiModel ?? db.aiModel ?? '') : (db.aiModel ?? ''),
        subModel: boundPreset ? (boundPreset.subModel ?? db.subModel ?? '') : (db.subModel ?? ''),
        temperature: boundPreset ? (boundPreset.temperature ?? db.temperature ?? 80) : (db.temperature ?? 80),
        frequencyPenalty: boundPreset ? (boundPreset.frequencyPenalty ?? db.frequencyPenalty ?? 0) : (db.frequencyPenalty ?? 0),
        PresensePenalty: boundPreset ? (boundPreset.PresensePenalty ?? db.PresensePenalty ?? 0) : (db.PresensePenalty ?? 0),
        top_p: boundPreset ? (boundPreset.top_p ?? 1) : (db.top_p ?? 1),
        top_k: boundPreset ? (boundPreset.top_k ?? db.top_k ?? 0) : (db.top_k ?? 0),
        min_p: boundPreset ? (boundPreset.min_p ?? 0) : (db.min_p ?? 0),
        top_a: boundPreset ? (boundPreset.top_a ?? 0) : (db.top_a ?? 0),
        repetition_penalty: boundPreset ? (boundPreset.repetition_penalty ?? 1) : (db.repetition_penalty ?? 1),
        outputImageModal: boundPreset ? (boundPreset.outputImageModal ?? false) : (db.outputImageModal ?? false),
        presetRegex: cloneValue(boundPreset ? (boundPreset.regex ?? []) : (db.presetRegex ?? [])),
        customPromptTemplateToggle: boundPreset
            ? (boundPreset.customPromptTemplateToggle ?? '')
            : (db.customPromptTemplateToggle ?? ''),
        templateDefaultVariables: boundPreset
            ? (boundPreset.templateDefaultVariables ?? '')
            : (db.templateDefaultVariables ?? ''),
        moduleIntergration: boundPreset
            ? (boundPreset.moduleIntergration ?? '')
            : (db.moduleIntergration ?? ''),
        igpPrompt: db.igpPrompt ?? '',
        jailbreakToggle: db.jailbreakToggle ?? false,
        chainOfThought: db.chainOfThought ?? false,
        automaticCachePoint: db.automaticCachePoint ?? false,
        removeIncompleteResponse: db.removeIncompleteResponse ?? false,
        autoContinueMinTokens: db.autoContinueMinTokens ?? 0,
        autoContinueChat: db.autoContinueChat ?? false,
        promptInfoInsideChat: db.promptInfoInsideChat ?? false,
        promptTextInfoInsideChat: db.promptTextInfoInsideChat ?? false,
    }
}

export function createSendContext(
    char: character,
    chat: Chat,
    dbArg?: Database,
    generationId?: string,
): ActiveSendContext {
    return {
        chaId: char.chaId,
        chatId: chat.id ?? '',
        generationId,
        toggleSnapshot: snapshotChatToggles(chat, dbArg),
        presetSnapshot: snapshotPresetForChat(chat, dbArg),
    }
}
