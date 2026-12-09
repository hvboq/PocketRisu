import { get } from "svelte/store";
import { type character, type MessageGenerationInfo, type Chat, type MessagePresetInfo, setPreset, type Database, type Message, normalizeChat, type StreamingDisplayOptimizationMode, getToggleKeys, snapshotToggleValues } from "../storage/database.svelte";
import { DBState } from '../stores.svelte';
import { CharEmotion, selectedCharID } from "../stores.svelte";
import { ChatTokenizer, tokenize, tokenizeNum } from "../tokenizer";
import { language } from "../../lang";
import { alertError, notifyError } from "../alert";
import { parseChatML } from "../parser/chatML";
import { loadLoreBookV3Prompt } from "./lorebook.svelte";
import { findCharacterbyId, getAuthorNoteDefaultText, getPersonaPrompt, getUserName, isLastCharPunctuation, trimUntilPunctuation, parseToggleSyntax, prebuiltAssetCommand } from "../util";
import { requestChatData } from "./request/request";
import { stableDiff } from "./stableDiff";
import { processScript, processScriptFull, risuChatParser } from "./scripts";
import { exampleMessage } from "./exampleMessages";
import { sayTTS } from "./tts";
import { v4 } from "uuid";
import { runTrigger } from "./triggers";
import { HypaProcesser } from "./memory/hypamemory";
import { additionalInformations } from "./embedding/addinfo";
import { getInlayAsset } from "./files/inlays";
import { getGenerationModelString } from "./models/modelString";
import { runInlayScreen } from "./inlayScreen";
import { runImageEmbedding } from "./transformers";
import { runLuaEditTrigger } from "./scriptings";
import { getModelInfo, LLMFlags } from "../model/modellist";
import { resolveChatModelBinding, resolveClassicModelId, resolvePresetMaxOutputTokens, presetSupportsVision } from "./request/modelPresetBinding";
import { hypaMemoryV3 } from "./memory/hypav3";
import { getActiveHypaV3Preset } from "./memory/memoryPresets"
import { resolveModelPresetContextBudget } from "./request/contextBudget"
import { getModuleAssets, getModuleLorebooks, getModuleRegexScripts, getModules, getModuleToggles, getModuleTriggers } from "./modules";
import { canonMetadata, hash64, prefixFingerprint } from "../storage/chatFingerprint";
import { hydrateAssetListsForCbs, serializeForCbsScan } from "../parser/assetListHydration";
import { flushSaves, trackChatForSave, forageStorage, readImage, resolvePrioritizedAssetManifestNames } from "../globalApi.svelte";
import { getSendTarget, resolveChatTarget, saveSendTargetIfHidden, type ChatTarget } from "./sendTarget";
import { pluginV2 } from "../plugins/plugins.svelte";
import { generationStates, getSendAbortController, getPreparingSend, releasePreparingSend, type PreparingSend, isCharacterInMaintenance, chatGenKey, chatProcessStage, endGeneration, isCharacterGenerating, isChatGenerating, onDatabaseRebased, registerAbort, setGenerationStage, startGeneration } from "./generationState";
import { clearPendingSend, registerPendingSend } from "./request/pendingSends";
import { openChatTarget } from '../characters'
import { recordReplyReady } from '../status/replyActivity'
import { isNodeServer } from '../platform'
import { findPendingContinuation, markPendingContinuationApplied, removePendingContinuation, replyFingerprint, setPendingContinuation, syncSelectedSwipe, writeContinuedMessage } from "./continueMessage";

export interface OpenAIChat{
    role: 'system'|'user'|'assistant'|'function'
    content: string
    memo?:string
    name?:string
    removable?:boolean
    attr?:string[]
    multimodals?: MultiModal[]
    thoughts?: string[]
    cachePoint?: boolean
}

function findMessageIndexByChatId(chat: Chat, chatId?: string){
    if(!chatId){
        return -1
    }

    return chat.message.findIndex((message) => message.chatId === chatId)
}

async function runChatOutputListeners(char: any, chat: any, characterIndex: number, chatIndex: number, messageIndex: number){
    if(pluginV2.chatOutput.size === 0){
        return
    }

    const charSnapshot = $state.snapshot(char)
    const chatSnapshot = $state.snapshot(chat)
    for(const listener of pluginV2.chatOutput){
        try {
            await listener({
                char: charSnapshot,
                chat: chatSnapshot,
                characterIndex,
                chatIndex,
                messageIndex,
            })
        }
        catch(e) {
            console.error(e)
        }
    }
}

export interface MultiModal{
    type:'image'|'video'|'audio'|'signature'
    base64:string,
    height?:number,
    width?:number
}

export interface requestTokenPart{
    name:string
    tokens:number
}

export { doingChat, chatProcessStage } from "./generationState"

// 403 (not loopback) and 503 (not a Termux environment) cannot change within
// a session, so remember the verdict instead of probing on every response.
let termuxNotifyUnavailable = false

export const MAX_REQUEST_TOKEN_PARTS = 64
export let requestTokenParts:{[key:string]:requestTokenPart[]} = {}
const requestTokenPartsOrder: string[] = []

export function recordRequestTokenParts(key: string, parts: requestTokenPart[]): void {
    const existingIdx = requestTokenPartsOrder.indexOf(key)
    if (existingIdx !== -1) {
        requestTokenPartsOrder.splice(existingIdx, 1)
    }
    requestTokenParts[key] = parts
    requestTokenPartsOrder.push(key)
    while (requestTokenPartsOrder.length > MAX_REQUEST_TOKEN_PARTS) {
        const oldest = requestTokenPartsOrder.shift()
        if (oldest !== undefined) {
            delete requestTokenParts[oldest]
        }
    }
    const allKeys = Object.keys(requestTokenParts)
    if (allKeys.length > MAX_REQUEST_TOKEN_PARTS) {
        const excess = allKeys.length - MAX_REQUEST_TOKEN_PARTS
        for (let i = 0; i < excess; i++) {
            const k = allKeys[i]
            if (k !== key) {
                delete requestTokenParts[k]
            }
        }
    }
}

export function losslessMessageFingerprints(messages: readonly unknown[]): string[] {
    const out = new Array<string>(messages.length)
    for (let i = 0; i < messages.length; i++) {
        out[i] = hash64(canonMetadata(messages[i]))
    }
    return out
}

export function losslessMessagesHash(messages: readonly unknown[]): string {
    const fps = losslessMessageFingerprints(messages)
    return prefixFingerprint(fps, fps.length)
}

const STATEFUL_EDITPROCESS_CBS_RE = /\{\{(?:setvar|addvar|setdefaultvar|settempvar|calc)::/i

export function canUseReversePromptWindow(opts: {
    hasHypaV3: boolean
    promptTemplate?: readonly { type: string; rangeStart?: number; rangeEnd?: number | 'end' }[] | null
    pluginEditProcessCount: number
    triggers?: readonly { effect?: readonly { type?: string }[] }[]
    editProcessScripts?: readonly { type?: string; in?: string; out?: string; flag?: string }[]
    messageCount: number
}): boolean {
    if (opts.hasHypaV3 || opts.messageCount <= 0) return false
    if (opts.pluginEditProcessCount > 0) return false
    if (opts.promptTemplate?.some((card) =>
        card.type === 'chat' && (
            (card.rangeStart !== 0 && card.rangeStart !== -1000) || card.rangeEnd !== 'end'
        )
    )) {
        return false
    }
    if (opts.triggers?.some((t) =>
        t.effect?.some((e) => e.type === 'triggerlua' || e.type === 'triggercode')
    )) {
        return false
    }
    if (opts.editProcessScripts?.some((s) =>
        s.type === 'editprocess' && (
            STATEFUL_EDITPROCESS_CBS_RE.test(s.out ?? '')
            || STATEFUL_EDITPROCESS_CBS_RE.test(s.in ?? '')
            || (s.out ?? '').startsWith('@@emo ')
            || (s.out ?? '').startsWith('@@inject')
            || (s.flag ?? '').includes('<inject>')
        )
    )) {
        return false
    }
    return true
}

export function trimChatsToTokenBudget<TChat>(
    chats: TChat[],
    chatTokens: number[],
    currentTokens: number,
    maxContextTokens: number,
): { chats: TChat[]; chatTokens: number[]; currentTokens: number; overflow: boolean } {
    let dropCount = 0
    while (currentTokens > maxContextTokens) {
        if (chats.length - dropCount <= 1) {
            return {
                chats: dropCount > 0 ? chats.slice(dropCount) : chats,
                chatTokens: dropCount > 0 ? chatTokens.slice(dropCount) : chatTokens,
                currentTokens,
                overflow: true,
            }
        }
        currentTokens -= chatTokens[dropCount++]
    }
    return {
        chats: dropCount > 0 ? chats.slice(dropCount) : chats,
        chatTokens: dropCount > 0 ? chatTokens.slice(dropCount) : chatTokens,
        currentTokens,
        overflow: false,
    }
}

export async function selectSlidingChatWindow<TMsg, TChat>(opts: {
    messages: readonly TMsg[]
    prefixChats: readonly TChat[]
    prefixChatTokens: readonly number[]
    initialCurrentTokens: number
    maxContextTokens: number
    reverseWindow: boolean
    formatAndTokenize: (msg: TMsg, index: number) => Promise<{ chat: TChat; tokens: number }>
}): Promise<{
    chats: TChat[]
    chatTokens: number[]
    currentTokens: number
    overflow: boolean
    processedCount: number
}> {
    let processedCount = 0
    if (opts.reverseWindow && opts.messages.length > 0) {
        let prefixTotalTokens = 0
        for (let i = 0; i < opts.prefixChatTokens.length; i++) {
            prefixTotalTokens += opts.prefixChatTokens[i]
        }
        const fixedTokens = opts.initialCurrentTokens - prefixTotalTokens
        const keptReversed: TChat[] = []
        const keptTokensReversed: number[] = []
        let windowTokens = 0
        let stoppedEarly = false

        for (let idx = opts.messages.length - 1; idx >= 0; idx--) {
            const { chat, tokens } = await opts.formatAndTokenize(opts.messages[idx], idx)
            processedCount++
            keptReversed.push(chat)
            keptTokensReversed.push(tokens)
            windowTokens += tokens
            if (fixedTokens + windowTokens > opts.maxContextTokens) {
                if (keptReversed.length > 1) {
                    keptReversed.pop()
                    keptTokensReversed.pop()
                    windowTokens -= tokens
                }
                stoppedEarly = true
                break
            }
        }

        keptReversed.reverse()
        keptTokensReversed.reverse()

        if (stoppedEarly) {
            const finalTokens = fixedTokens + windowTokens
            return {
                chats: keptReversed,
                chatTokens: keptTokensReversed,
                currentTokens: finalTokens,
                overflow: finalTokens > opts.maxContextTokens,
                processedCount,
            }
        }

        const combinedChats = opts.prefixChats.concat(keptReversed)
        const combinedTokens = opts.prefixChatTokens.concat(keptTokensReversed)
        const trimmed = trimChatsToTokenBudget(
            combinedChats,
            combinedTokens,
            opts.initialCurrentTokens + windowTokens,
            opts.maxContextTokens,
        )
        return { ...trimmed, processedCount }
    }

    const chats: TChat[] = opts.prefixChats.slice()
    const chatTokens: number[] = opts.prefixChatTokens.slice()
    let currentTokens = opts.initialCurrentTokens
    for (let idx = 0; idx < opts.messages.length; idx++) {
        const { chat, tokens } = await opts.formatAndTokenize(opts.messages[idx], idx)
        processedCount++
        chats.push(chat)
        chatTokens.push(tokens)
        currentTokens += tokens
    }
    const trimmed = trimChatsToTokenBudget(chats, chatTokens, currentTokens, opts.maxContextTokens)
    return { ...trimmed, processedCount }
}
export let previewFormated:OpenAIChat[] = []
export let previewBody:string = ''

// Text that sendChat feeds to the synchronous parser, serialized so one scan
// covers all of it.
function promptCbsSources(char:character, chat:Chat, db = DBState.db):string[] {
    return [serializeForCbsScan([
        db.mainPrompt, db.jailbreak, db.globalNote, db.descriptionPrefix, db.additionalPrompt, db.promptTemplate,
        char.systemPrompt, char.replaceGlobalNote, char.desc, char.personality, char.scenario,
        char.firstMessage, char.alternateGreetings, char.exampleMessage, char.additionalText, char.depth_prompt,
        char.globalLore, char.triggerscript, chat?.note, chat?.localLore, chat?.message,
        // Injected into the prompt when the character opts in (see the
        // customimageinstruction handling below); it carries {{chardisplayasset}}.
        char.prebuiltAssetCommand ? prebuiltAssetCommand : '',
        getPersonaPrompt(chat), getModuleLorebooks({ char, chat }), getModuleTriggers({ char, chat }),
    ])]
}

type SendOptions = {
    preparingToken?: PreparingSend
    deferReplyReady?: boolean
    onReplySaveFailed?: () => void
    previewOut?: { body?: string, formated?: OpenAIChat[] }
    chatAdditonalTokens?:number,
    signal?:AbortSignal,
    continue?:boolean,
    usedContinueTokens?:number,
    preview?:boolean
    previewPrompt?:boolean
    responseStartedAt?:number
    targetChaId?:string
    targetChatId?:string
    toggleSnapshot?:Record<string, string>
    beforeClaim?: (ctx: { chat: Chat, runId: string, messageId?: string }) => boolean | void
}

class SendSuperseded extends Error {}

interface SendRun {
    target: ChatTarget
    runId: string
    generationId: string
    controller: AbortController
    messageId?: string
    settings: Database
    release: () => void
    claims: (() => Promise<void>)[]
}

export async function sendChat(chatProcessIndex = -1, arg: SendOptions = {}): Promise<boolean> {
    if (arg.previewOut) { delete arg.previewOut.body; delete arg.previewOut.formated }
    if (arg.preview && !arg.previewOut) previewFormated = []
    if (arg.previewPrompt && !arg.previewOut) previewBody = ''
    const target = getSendTarget(arg.targetChaId, arg.targetChatId)
    const db = DBState.db
    if (arg.targetChatId !== undefined && !arg.targetChaId) return false
    const char = db.characters.find(c => c?.chaId === target.chaId)
    if (!char || isCharacterInMaintenance(char.chaId)) return false
    const chat = target.chatId === undefined ? char.chats[char.chatPage] : resolveChatTarget(target, db)?.chat
    if (!chat || chat._placeholder || arg.signal?.aborted) return false
    if (arg.targetChaId !== undefined && target.chatId === undefined && chat.id) return false
    chat.id ??= v4()
    const chatId = chat.id
    const preparing = getPreparingSend(char.chaId)
    if (arg.preparingToken !== preparing || (preparing && preparing.chatId !== chatId)) return false
    if (isChatGenerating(chatId) || isCharacterGenerating(char.chaId, char.chats.map(c => c?.id))) return false
    const controller = preparing?.controller ?? getSendAbortController(chatId, arg.signal)
    const abort = () => { if (!controller.signal.aborted) controller.abort() }
    arg.signal?.addEventListener('abort', abort, { once: true })
    const runId = preparing?.runId ?? v4()
    const release = () => {
        const loc = resolveChatTarget({ chaId: char.chaId, chatId })
        if (loc && !loc.chat._placeholder && loc.chat.isStreaming) {
            loc.chat.isStreaming = false
            loc.chat.activeStreamingDisplayOptimizationMode = undefined
        }
    }
    const settings = { ...db, promptTemplate: $state.snapshot(db.promptTemplate), bias: $state.snapshot(db.bias),
        seperateModels: $state.snapshot(db.seperateModels), promptSettings: $state.snapshot(db.promptSettings) }
    const run: SendRun = { release, target: { chaId: char.chaId, chatId }, runId, generationId: runId, controller, settings, claims: [] }
    registerAbort(chatId, controller)
    startGeneration(chatId, runId, 'live', char.chaId, runId, release)
    if (preparing) releasePreparingSend(preparing)
    let completed = false
    let markedForSave = false
    try {
        if (db.presetChain && chatProcessIndex === -1) {
            const names = db.presetChain.split(',').map(n => n.trim())
            const name = names[Math.floor(Math.random() * names.length)]
            const index = db.botPresets.findIndex(p => p.name === name)
            if (index >= 0) {
                const settings = { ...db, botPresetsId: index, NAIsettings: { ...db.NAIsettings } }
                run.settings = setPreset(settings, $state.snapshot(db.botPresets[index]))
            } else notifyError('Cannot find preset: ' + name, { source: 'preset' })
        }
        const success = await runSendChat(chatProcessIndex, arg, run)
        const loc = resolveChatTarget(run.target)
        if (!loc || loc.chat._placeholder || get(generationStates).get(chatId)?.generationId !== run.generationId) return false
        completed = success && !controller.signal.aborted
        if (completed && arg.beforeClaim) {
            if (arg.beforeClaim({ chat: loc.chat, runId, messageId: run.messageId }) === false) {
                completed = false
            }
        }
        let reply = resolveChatTarget(run.target)?.chat.message?.find(m => m.chatId === run.messageId)
        if (reply?.chatId) syncSelectedSwipe(reply)
        const completedAt = Date.now()
        let replyReady = true
        if (!arg.preview && !arg.previewPrompt) {
            markedForSave = true
            if (isNodeServer && completed && !run.claims.length && reply?.role === 'char' && reply.data) {
                // Direct requests have no server job claim to flush the completed reply.
                trackChatForSave(run.target.chaId, chatId)
                replyReady = await flushSaves({ persistOnDisk: true })
                if (!replyReady) arg.onReplySaveFailed?.()
                reply = resolveChatTarget(run.target)?.chat.message?.find(m => m.chatId === run.messageId)
            } else {
                saveSendTargetIfHidden(run.target)
            }
        }
        if (completed && replyReady && !controller.signal.aborted
            && !arg.preview && !arg.previewPrompt && !arg.deferReplyReady
            && get(generationStates).get(chatId)?.generationId === run.generationId
            && reply?.role === 'char' && reply.data) {
            recordReplyReady({ ...run.target, runId, messageId: reply.chatId, completedAt })
        }
        return completed
    } catch (error) {
        if (error instanceof SendSuperseded || controller.signal.aborted) return false
        throw error
    } finally {
        arg.signal?.removeEventListener('abort', abort)
        try {
            if (get(generationStates).get(chatId)?.generationId === run.generationId && !arg.preview && !arg.previewPrompt) {
                if (!markedForSave) saveSendTargetIfHidden(run.target)
                if (completed && run.claims.length && run.messageId && resolveChatTarget(run.target)?.chat.message?.some(m => m.chatId === run.messageId)) {
                    trackChatForSave(char.chaId, chatId)
                    if (await flushSaves() && get(generationStates).get(chatId)?.generationId === run.generationId) {
                        await Promise.allSettled(run.claims.map(claim => claim()))
                    }
                }
            }
        } finally {
            if (!arg.preview && !arg.previewPrompt) clearPendingSend(chatId, run.generationId, run.target.chaId)
            endGeneration(chatId, { generationId: run.generationId })
        }
    }
}

async function runSendChat(chatProcessIndex: number, arg: SendOptions, run: SendRun): Promise<boolean> {
    const { chaId: sendChaId, chatId: realChatId } = run.target
    const sendChatId = realChatId
    const genKey = realChatId
    const generationId = run.generationId
    const abortSignal = run.controller.signal
    const settings = run.settings
    const claimsBeforeLeg = run.claims.length
    let beforeContinuation: string | undefined
    let continuationSource: { text: string, swipeId: number | undefined } | undefined
    let continuationHasJournal = false
    let outputMessageId: string | undefined
    let cached = resolveChatTarget(run.target)
    let messageIndex = -1
    const owned = () => get(generationStates).get(genKey)?.generationId === generationId
    function live(allowStopped = false) {
        const char = DBState.db.characters[cached?.charIdx]
        const chat = char?.chats[cached?.chatIdx]
        if (char?.chaId === sendChaId && chat?.id === realChatId) {
            if (cached.char !== char || cached.chat !== chat) cached = { ...cached, char, chat }
        } else cached = resolveChatTarget(run.target)
        const loc = cached
        if (outputMessageId && loc?.chat.message?.[messageIndex]?.chatId !== outputMessageId) {
            messageIndex = loc?.chat.message?.findIndex(m => m.chatId === outputMessageId) ?? -1
        }
        if (!owned() || !loc || loc.chat._placeholder || (outputMessageId && messageIndex < 0)) {
            run.controller.abort()
            throw new SendSuperseded()
        }
        if (!allowStopped && abortSignal.aborted) throw new SendSuperseded()
        return loc
    }
    function outputIndex(allowStopped = false) {
        const { chat } = live(allowStopped)
        if (continuationSource) {
            const reply = chat.message[messageIndex]
            if (reply?.role !== 'char' || reply.data !== continuationSource.text || reply.swipeId !== continuationSource.swipeId) {
                if (reply && continuationHasJournal) {
                    setPendingContinuation(reply, { generationId, prefix: beforeContinuation ?? continuationSource.text, discarded: true })
                    trackChatForSave(sendChaId, realChatId)
                }
                run.controller.abort()
                throw new SendSuperseded()
            }
        }
        return messageIndex
    }
    async function finishEmptyContinuation() {
        const claims = run.claims.splice(claimsBeforeLeg)
        await Promise.allSettled(claims.map(claim => claim()))
        return run.messageId !== undefined
    }
    async function nextLeg(options: SendOptions) {
        live()
        run.generationId = v4()
        startGeneration(genKey, run.generationId, 'live', sendChaId, run.runId, run.release)
        registerAbort(genKey, run.controller)
        return runSendChat(chatProcessIndex, { ...arg, ...options }, run)
    }
    const responseStartedAt = arg.responseStartedAt ?? performance.now()
    
    let currentChar:character
    let toggleSnapshot:Record<string, string>|undefined = arg.toggleSnapshot ? { ...arg.toggleSnapshot } : undefined
    let generationInfo: (MessageGenerationInfo & { runId: string }) | undefined

    const stageTimings = {
        stage1Start: 0,
        stage2Start: 0,
        stage3Start: 0,
        stage4Start: 0,
        stage1Duration: 0,
        stage2Duration: 0,
        stage3Duration: 0,
        stage4Duration: 0
    }

    let findCharCache:{[key:string]:character} = {}
    function findCharacterbyIdwithCache(id:string){
        const d = findCharCache[id]
        if(!!d){
            return d
        }
        else{
            const r = findCharacterbyId(id)
            findCharCache[id] = r
            return r
        }
    }


    async function runOwnedTrigger(mode: 'start' | 'output') {
        const loc = live()
        if (!loc.char.triggerscript?.length && !getModuleTriggers({ char: loc.char, chat: loc.chat }).length) return null
        const beforeNote = loc.chat.note
        const hashLocalLore = (lore: unknown) => lore === undefined ? 'undef' : hash64(canonMetadata(lore))
        const beforeLore = hashLocalLore(loc.chat.localLore)
        const beforeMsgHash = losslessMessagesHash(loc.chat.message)
        const result = await runTrigger(loc.char, mode, { chat: loc.chat, toggleSnapshot, signal: abortSignal })
        const current = live().chat
        if (!result) return null
        // A trigger runs on a private copy. Its history edit can be committed only
        // against the version it read. Independent local or rebased edits survive.
        if (losslessMessagesHash(result.chat.message) !== beforeMsgHash) {
            if (losslessMessagesHash(current.message) !== beforeMsgHash) throw new SendSuperseded()
            current.message = normalizeChat(result.chat).message
        }
        if (result.chat.note !== beforeNote && current.note === beforeNote) current.note = result.chat.note
        if (hashLocalLore(result.chat.localLore) !== beforeLore && hashLocalLore(current.localLore) === beforeLore) current.localLore = result.chat.localLore
        return { ...result, chat: current }
    }

    function runCurrentChatFunction(chat:Chat){
        for (let i = 0; i < chat.message.length; i++) {
            const v = chat.message[i]
            const parsed = risuChatParser(v.data, {db: settings, chara: currentChar, chat, toggleSnapshot, runVar: true})
            if (parsed !== v.data) {
                v.data = parsed
            }
        }
        return chat
    }

    function reformatContent(data:string){
        if(chatProcessIndex === -1){
            return data.trim()
        }
        return data.trim()
    }

    function throwError(error:string){
        live()
        if(!settings.inlayErrorResponse){
            alertError(error)
            return
        }

        try{
            const messages = live().chat.message
            const last = outputMessageId ? messages[outputIndex()] : undefined
            const suffix = `\n\`\`\`risuerror\n${error}\n\`\`\``

            if(last?.role === 'char'){
                last.data += suffix
                return
            }

            const m:Message = {
                role: 'char',
                data: `\`\`\`risuerror\n${error}\n\`\`\``,
                time: Date.now(),
            }
            if(currentChar?.chaId){
                m.saying = currentChar.chaId
            }
            if(generationInfo){
                m.generationInfo = generationInfo
            }
            messages.push(m)
            return
        }
        catch(e){
            console.error(e)
            alertError(error)
            return
        }
    }

    const targetChatSlot = live().chat
    const lastPendingUserMsg = targetChatSlot.message?.at(-1)
    const pendingUserMsgId = lastPendingUserMsg?.role === 'user' ? (lastPendingUserMsg.chatId ??= v4()) : undefined
    if (!arg.preview && !arg.previewPrompt) registerPendingSend(realChatId, generationId, live().char.chaId, pendingUserMsgId)
    DBState.db.statics.messages += 1
    let nowChatroom = live().char
    nowChatroom.lastInteraction = Date.now()
    if (!toggleSnapshot) {
        const snap = snapshotToggleValues(DBState.db)
        const shown = DBState.db.characters[get(selectedCharID)]
        const isShown = shown?.chaId === nowChatroom.chaId && shown?.chats?.[shown.chatPage]?.id === targetChatSlot.id
        if (!DBState.db.disableToggleBinding && targetChatSlot.savedToggleValues && !isShown) {
            const keys = getToggleKeys(settings, nowChatroom, targetChatSlot)
            const clear = targetChatSlot.savedToggleUnsetKeys ? new Set(targetChatSlot.savedToggleUnsetKeys) : null
            for (const key of keys) {
                const val = targetChatSlot.savedToggleValues[key]
                if (val === undefined) {
                    if (!clear || clear.has(key)) delete snap[key]
                    continue
                }
                snap[key] = val
            }
            for (const [key, val] of Object.entries(targetChatSlot.savedToggleValues)) {
                if (!keys.includes(key)) {
                    snap[key] = val
                }
            }
        }
        toggleSnapshot = snap
    }
    onDatabaseRebased(genKey, () => {
        const loc = resolveChatTarget(run.target)
        if (!loc || loc.chat._placeholder) { run.controller.abort(); return }
        nowChatroom = currentChar = loc.char
    })
    const liveMessages = live().chat.message
    for (let i = 0; i < liveMessages.length; i++) {
        if (liveMessages[i].chatId == null) {
            liveMessages[i].chatId = v4()
        }
    }
    
    let promptInfo: MessagePresetInfo = {}
    let initialPresetNameForPromptInfo = null
    let initialPromptTogglesForPromptInfo: {
        key: string,
        value: string,
    }[] = []
    if(settings.promptInfoInsideChat){
        initialPresetNameForPromptInfo = settings.botPresets[settings.botPresetsId]?.name ?? ''
        initialPromptTogglesForPromptInfo = parseToggleSyntax(settings.customPromptTemplateToggle + getModuleToggles({ char: nowChatroom, chat: targetChatSlot }))
            .flatMap(toggle => {
                const raw = toggleSnapshot[`toggle_${toggle.key}`]
                if (toggle.type === 'select' || toggle.type === 'text') {
                    return [{ key: toggle.value, value: toggle.options[raw] }];
                }
                if (raw === '1') {
                    return [{ key: toggle.value, value: 'ON' }];
                }
                return [];
            })

        promptInfo = {
            promptName: initialPresetNameForPromptInfo,
            promptToggles: initialPromptTogglesForPromptInfo,
        }
    }

    // The classic model the main request goes to (a slot-pinned legacy model
    // included); the global db.aiModel when the main slot is a ModelPreset, as
    // before. Drives the classic prompt-shaping checks below.
    const mainModel = resolveClassicModelId(live().chat, 'model', undefined, settings) ?? settings.aiModel
    let caculatedChatTokens = 0
    if(mainModel.startsWith('gpt')){
        caculatedChatTokens += 5
    }
    else{
        caculatedChatTokens += 3
    }

    currentChar = nowChatroom

    // Everything below runs the synchronous parser (messages, prompt, lorebook,
    // triggers). Asset-list CBS in any of those sources needs its manifests
    // loaded first — same rule as the display path (#82).
    await hydrateAssetListsForCbs(currentChar, promptCbsSources(currentChar, live().chat, settings))

    let chatAdditonalTokens = arg.chatAdditonalTokens ?? caculatedChatTokens
    const tokenizer = new ChatTokenizer(chatAdditonalTokens, mainModel.startsWith('gpt') ? 'noName' : 'name', mainModel)
    let currentChat = runCurrentChatFunction(live().chat)
    let maxContextTokens = settings.maxContext
    // Output-token reservation for the context budget. Defaults to the legacy
    // global db.maxResponse (the "[채팅 봇]" max response size), overridden below
    // when this chat is bound to a ModelPreset.
    let maxResponseTokens = settings.maxResponse
    let presetVisionCapable = false
    // Where maxContextTokens came from, for the token-limit errors below:
    // users cannot otherwise tell a registry context-window cap from their
    // own settings.
    let maxContextSource = 'global max context setting'
    // When this chat is bound to a ModelPreset, use the preset's own input
    // budget (preset.maxContext, default 65000) instead of the global
    // db.maxContext — clamped to the model's context window when known.
    // Without this, a small global maxContext blocks large-context presets.
    {
        const mainBinding = resolveChatModelBinding(currentChat, 'model', undefined, settings)
        if (mainBinding.kind === 'modelPreset') {
            const contextBudget = resolveModelPresetContextBudget(
                mainBinding.preset,
                mainBinding.preset.profileSnapshot.limits?.contextWindowTokens,
            )
            maxContextTokens = contextBudget.maxContextTokens
            maxContextSource = contextBudget.source
            // Reserve output tokens from the preset's own max-output setting
            // rather than db.maxResponse — the legacy global value can be a
            // stray figure (e.g. 65535 carried over from an imported prompt
            // preset) that would eat the whole context window and make even the
            // first message fail with a false "too much token" error.
            const presetOut = resolvePresetMaxOutputTokens(mainBinding.preset)
            if (presetOut !== undefined) maxResponseTokens = presetOut
            presetVisionCapable = presetSupportsVision(mainBinding.preset)
        }
    }

    setGenerationStage(genKey, 1, generationId)
    stageTimings.stage1Start = Date.now()
    let unformated = {
        'main':([] as OpenAIChat[]),
        'jailbreak':([] as OpenAIChat[]),
        'chats':([] as OpenAIChat[]),
        'lorebook':([] as OpenAIChat[]),
        'globalNote':([] as OpenAIChat[]),
        'authorNote':([] as OpenAIChat[]),
        'lastChat':([] as OpenAIChat[]),
        'description':([] as OpenAIChat[]),
        'postEverything':([] as OpenAIChat[]),
        'personaPrompt':([] as OpenAIChat[])
    }

    let promptTemplate = safeStructuredClone(settings.promptTemplate)
    const usingPromptTemplate = !!promptTemplate
    if(promptTemplate){
        let hasPostEverything = false
        for(const card of promptTemplate){
            if(card.type === 'postEverything'){
                hasPostEverything = true
                break
            }
        }

        if(!hasPostEverything){
            promptTemplate.push({
                type: 'postEverything'
            })
        }
    }
    if(currentChar.utilityBot && (!(usingPromptTemplate && settings.promptSettings.utilOverride))){
        promptTemplate = [
            {
              "type": "plain",
              "text": "",
              "role": "system",
              "type2": "main"
            },
            {
              "type": "description",
            },
            {
              "type": "lorebook",
            },
            {
              "type": "chat",
              "rangeStart": 0,
              "rangeEnd": "end"
            },
            {
              "type": "plain",
              "text": "",
              "role": "system",
              "type2": "globalNote"
            },
            {
                'type': "postEverything"
            }
        ]
    }

    if((!currentChar.utilityBot) && (!promptTemplate)){
        const mainp = currentChar.systemPrompt?.replaceAll('{{original}}', settings.mainPrompt) || settings.mainPrompt


        function formatPrompt(data:string){
            if(!data.startsWith('@@')){
                data = "@@system\n" + data
            }
            const parts = data.split(/@@@?(user|assistant|system)\n/);
  
            // Initialize empty array for the chat objects
            const chatObjects: OpenAIChat[] = [];
            
            // Loop through the parts array two elements at a time
            for (let i = 1; i < parts.length; i += 2) {
              const role = parts[i] as 'user' | 'assistant' | 'system';
              const content = parts[i + 1]?.trim() || '';
              chatObjects.push({ role, content });
            }

            return chatObjects;
        }

        unformated.main.push(...formatPrompt(risuChatParser(mainp + ((settings.additionalPrompt === '' || (!settings.promptPreprocess)) ? '' : `\n${settings.additionalPrompt}`), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})))
    
        if(settings.jailbreakToggle){
            unformated.jailbreak.push(...formatPrompt(risuChatParser(settings.jailbreak, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})))
        }
    
        unformated.globalNote.push(...formatPrompt(risuChatParser(currentChar.replaceGlobalNote?.replaceAll('{{original}}', settings.globalNote) || settings.globalNote, {db: settings, chara:currentChar, chat: currentChat, toggleSnapshot})))
    }

    let baseDescriptionPrompt:OpenAIChat|null = null
    let beforeDescriptionPrompts:OpenAIChat[] = []
    let afterDescriptionPrompts:OpenAIChat[] = []

    if(currentChat.note){
        unformated.authorNote.push({
            role: 'system',
            content: risuChatParser(currentChat.note, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }
    else if(getAuthorNoteDefaultText(settings) !== ''){
        unformated.authorNote.push({
            role: 'system',
            content: risuChatParser(getAuthorNoteDefaultText(settings), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }

    if(settings.chainOfThought && (!(usingPromptTemplate && settings.promptSettings.customChainOfThought))){
        unformated.postEverything.push({
            role: 'system',
            content: `<instruction> - before respond everything, Think step by step as a ai assistant how would you respond inside <Thoughts> xml tag. this must be less than 5 paragraphs.</instruction>`
        })
    }

    {
        let description = risuChatParser((settings.promptPreprocess ? settings.descriptionPrefix: '') + currentChar.desc, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})

        const additionalInfo = await additionalInformations(currentChar, currentChat, toggleSnapshot)

        if(additionalInfo){
            description += '\n\n' + risuChatParser(additionalInfo, {db: settings, chara:currentChar, chat: currentChat, toggleSnapshot})
        }

        if(currentChar.personality){
            description += risuChatParser("\n\nDescription of {{char}}: " + currentChar.personality, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        }

        if(currentChar.scenario){
            description += risuChatParser("\n\nCircumstances and context of the dialogue: " + currentChar.scenario, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        }

        baseDescriptionPrompt = {
            role: 'system',
            content: description
        }
        unformated.description.push(baseDescriptionPrompt)

    }

    const lorepmt = await loadLoreBookV3Prompt({ char: currentChar, chat: currentChat, toggleSnapshot })

    const positionRegex = /{{position::(.+?)}}/g
    const replaceposition = (text:string):{text:string, replaced:boolean} => {
        let replaced = false
        const result = text.replace(positionRegex, (match, p1) => {
            replaced = true
            const posMatch = 'pt_' + p1
            const matchingPrompts: string[] = []
            for (const v of lorepmt.actives) {
                if (v.pos === posMatch) {
                    matchingPrompts.push(v.prompt)
                }
            }
            return matchingPrompts.join('\n')
        })
        return {text: result, replaced}
    }

    // maxDepth controls how many levels of nesting are resolved. Currently set to 5, adjust if needed.
    const resolvePosition = (text:string, maxDepth:number = 5) => {
        let result = text
        for(let i=0; i<maxDepth;i++) {
            const r = replaceposition(result)
            result = r.text
            if(!r.replaced) break
        }
        result = result.replace(positionRegex, '')
        return result
    }

    const normalActives = lorepmt.actives.filter(v => {
        return v.pos === '' && v.inject === null
    })
    console.log(normalActives)

    for(const lorebook of normalActives){
        unformated.lorebook.push({
            role: lorebook.role,
            content: risuChatParser(resolvePosition(lorebook.prompt), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }

    const descActives = lorepmt.actives.filter(v => {
        return v.pos === 'after_desc' || v.pos === 'before_desc' || v.pos === 'personality' || v.pos === 'scenario'
    })

    for(const lorebook of descActives){
        const c = {
            role: lorebook.role,
            content: risuChatParser(resolvePosition(lorebook.prompt), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        }
        if(lorebook.pos === 'before_desc'){
            beforeDescriptionPrompts.unshift(c)
            unformated.description.unshift(c)
        }
        else{
            afterDescriptionPrompts.push(c)
            unformated.description.push(c)
        }
    }

    const personaPromptText = getPersonaPrompt(currentChat)
    if(personaPromptText){
        unformated.personaPrompt.push({
            role: 'system',
            content: risuChatParser(personaPromptText, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }
    
    if(currentChar.inlayViewScreen){
        if(currentChar.viewScreen === 'emotion'){
            unformated.postEverything.push({
                role: 'system',
                content: currentChar.newGenData.emotionInstructions.replaceAll('{{slot}}', currentChar.emotionImages.map((v) => v[0]).join(', '))
            })
        }
        if(currentChar.viewScreen === 'imggen'){
            unformated.postEverything.push({
                role: 'system',
                content: currentChar.newGenData.instructions
            })
        }
    }

    const postEverythingLorebooks = lorepmt.actives.filter(v => {
        return v.pos === 'depth' && v.depth === 0 && v.role !== 'assistant'
    })
    for(const lorebook of postEverythingLorebooks){
        unformated.postEverything.push({
            role: lorebook.role,
            content: risuChatParser(resolvePosition(lorebook.prompt), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }

    //Since assistant needs to be prefill, we need to add assistant lorebooks after user/system lorebooks
    const postEverythingAssistantLorebooks = lorepmt.actives.filter(v => {
        return v.pos === 'depth' && v.depth === 0 && v.role === 'assistant'
    })

    const injectionLorebooks = lorepmt.actives.filter(v => {
        return v.inject && !v.inject.lore
    })

    const injectionLorePosSet = new Set<string>()
    for(const lorebook of injectionLorebooks){
        injectionLorePosSet.add(lorebook.inject.location)
    }
    
    for(const lorebook of postEverythingAssistantLorebooks){
        unformated.postEverything.push({
            role: lorebook.role,
            content: risuChatParser(resolvePosition(lorebook.prompt), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }

    //await tokenize currernt
    let currentTokens = maxResponseTokens
    let supaMemoryCardUsed = false
    
    //for unexpected error
    currentTokens += 50
    
    const positionParser = (text:string, loc:string) => {
        console.log(injectionLorePosSet)
        if(injectionLorePosSet.has(loc)){
            const matchings = injectionLorebooks.filter(v => {
                return v.inject.location === loc
            })
            for(const lore of matchings){
                switch(lore.inject.operation){
                    case 'append':{
                        text += ' ' + lore.prompt
                        break
                    }
                    case 'prepend':{
                        text = lore.prompt + ' ' + text
                        break
                    }
                    case 'replace':{
                        text = text.replace(lore.inject.param, lore.prompt)
                        break
                    }
                }
            }
        }

        return resolvePosition(text)
    }

    let hasCachePoint = false
    const convertPromptRole = {
        "system": "system",
        "user": "user",
        "bot": "assistant",
    } as const

    function applyPromptBlockRole(chats:OpenAIChat[], role?: 'user'|'bot'|'system'){
        console.log("Applying ", chats, role)
        if(!role){
            return
        }
        for(const chat of chats){
            chat.role = convertPromptRole[role]
        }
    }

    function getDescriptionPrompts(role?: 'user'|'bot'|'system'){
        const pmt = [
            ...safeStructuredClone(beforeDescriptionPrompts),
            ...(baseDescriptionPrompt ? [safeStructuredClone(baseDescriptionPrompt)] : []),
            ...safeStructuredClone(afterDescriptionPrompts)
        ]
        if(baseDescriptionPrompt){
            applyPromptBlockRole([pmt[beforeDescriptionPrompts.length]], role)
        }
        return pmt
    }

    if(promptTemplate){
        const template = promptTemplate

        async function tokenizeChatArray(chats:OpenAIChat[]){
            for(const chat of chats){
                const tokens = await tokenizer.tokenizeChat(chat)
                currentTokens += tokens
            }
        }

        for(const card of template){
            switch(card.type){
                case 'persona':{
                    let pmt = safeStructuredClone(unformated.personaPrompt)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(positionParser(card.innerFormat,card.type), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content)
                        }
                    }

                    await tokenizeChatArray(pmt)
                    break
                }
                case 'description':{
                    let pmt = getDescriptionPrompts(card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(positionParser(card.innerFormat,card.type), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content)
                        }
                    }

                    await tokenizeChatArray(pmt)
                    break
                }
                case 'authornote':{
                    let pmt = safeStructuredClone(unformated.authorNote)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(positionParser(card.innerFormat,card.type), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content || card.defaultText || '')
                        }
                    }

                    await tokenizeChatArray(pmt)
                    break
                }
                case 'lorebook':{
                    await tokenizeChatArray(unformated.lorebook)
                    break
                }
                case 'postEverything':{
                    await tokenizeChatArray(unformated.postEverything)
                    if(usingPromptTemplate && settings.promptSettings.postEndInnerFormat){
                        await tokenizeChatArray([{
                            role: 'system',
                            content: settings.promptSettings.postEndInnerFormat
                        }])
                    }
                    break
                }
                case 'plain':
                case 'jailbreak':
                case 'cot':{
                    if((!settings.jailbreakToggle) && (card.type === 'jailbreak')){
                        continue
                    }
                    if((!settings.chainOfThought) && (card.type === 'cot')){
                        continue
                    }

                    const posType = card.type === 'plain' ? card.type2 : card.type
                    let content = positionParser(card.text, posType)

                    if(card.type2 === 'globalNote'){
                        if(currentChar.replaceGlobalNote){
                            content = positionParser(currentChar.replaceGlobalNote, posType).replaceAll('{{original}}', content)
                        }
                        
                        if(currentChar.prebuiltAssetCommand && !card.text.includes('{{//@customimageinstruction}}')){
                            content += prebuiltAssetCommand
                        }
                        content = (risuChatParser(content, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: card.role}))
                    }
                    else if(card.type2 === 'main'){
                        content = (risuChatParser(content, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: card.role}))
                    }
                    else{
                        content = risuChatParser(content, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: card.role})
                    }

                    const prompt:OpenAIChat ={
                        role: convertPromptRole[card.role],
                        content: content
                    }

                    await tokenizeChatArray([prompt])
                    break
                }
                case 'chatML':{
                    let prompts = parseChatML(card.text)
                    await tokenizeChatArray(prompts)
                    break
                }
                case 'chat':{
                    let start = card.rangeStart
                    let end = (card.rangeEnd === 'end') ? unformated.chats.length : card.rangeEnd
                    if(start === -1000){
                        start = 0
                        end = unformated.chats.length
                    }
                    if(start < 0){
                        start = unformated.chats.length + start
                        if(start < 0){
                            start = 0
                        }
                    }
                    if(end < 0){
                        end = unformated.chats.length + end
                        if(end < 0){
                            end = 0
                        }
                    }
                    
                    if(start >= end){
                        break
                    }
                    let chats = unformated.chats.slice(start, end)

                    if(usingPromptTemplate && settings.promptSettings.sendChatAsSystem && (!card.chatAsOriginalOnSystem)){
                        chats = systemizeChat(chats)
                    }
                    await tokenizeChatArray(chats)
                    break
                }
                case 'memory':{
                    supaMemoryCardUsed = true
                    break
                }
                case 'cache':{
                    hasCachePoint = true
                    break
                }
            }
        }
    }
    else{
        for(const key in unformated){
            const chats = unformated[key] as OpenAIChat[]
            for(const chat of chats){
                currentTokens += await tokenizer.tokenizeChat(chat)
            }
        }
    }
    
    const examples = exampleMessage(currentChar, getUserName(currentChat))
    let chatTokens: number[] = []

    for(const example of examples){
        const tok = await tokenizer.tokenizeChat(example)
        chatTokens.push(tok)
        currentTokens += tok
    }

    let chats:OpenAIChat[] = examples

    if(!mainModel.startsWith('novelai') && !settings?.promptSettings?.trimStartNewChat){
        const newChatMsg: OpenAIChat = {
            role: 'system',
            content: '[Start a new chat]',
            memo: "NewChat"
        }
        chats.push(newChatMsg)
        chatTokens.push(await tokenizer.tokenizeChat(newChatMsg))
    }

    
    let msReseted = false
    const makeMs = (currentChat:Chat) => {
        let mss:Message[] = []
        msReseted = false
        for(let i=currentChat.message.length -1;i>=0;i--){
            const d = currentChat.message[i]
            if(d.disabled === true){
                continue
            }
            if(d.disabled === 'allBefore'){
                msReseted = true
                break
            }
            mss.push(d)
        }
        mss.reverse()
        return mss
    }

    let ms:Message[] = makeMs(currentChat)

    if(!msReseted && !currentChat.firstMessageDisabled){
        const firstMsg = currentChat.fmIndex === -1 ? nowChatroom.firstMessage : nowChatroom.alternateGreetings[currentChat.fmIndex]

        const chat:OpenAIChat = {
            role: 'assistant',
            content: await (processScript(nowChatroom,
                risuChatParser(firstMsg, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}),
            'editprocess', undefined, { chat: currentChat, toggleSnapshot }))
        }

        if(usingPromptTemplate && settings.promptSettings.sendName){
            chat.content = `${currentChar.name}: ${chat.content}`
            chat.attr = ['nameAdded']
        }
        chats.push(chat)
        const firstMsgTokens = await tokenizer.tokenizeChat(chat)
        chatTokens.push(firstMsgTokens)
        currentTokens += firstMsgTokens
    }
    
    if(import.meta.env.DEV && ms.length <= 50){
        console.log('Prepared messages for token calculation:', ms)
    }

    const triggerResult = await runOwnedTrigger('start')
    if(triggerResult){
        currentChat = triggerResult.chat
        ms = makeMs(currentChat)
        currentTokens += triggerResult.tokens
        if(triggerResult.stopSending){
            return false
        }
    }
    if(arg.continue && !arg.preview && !arg.previewPrompt){
        const reply = currentChat.message.at(-1)
        if(reply?.role !== 'char') return false
        outputMessageId = reply.chatId ??= v4()
        beforeContinuation = reply.data
        continuationSource = { text: reply.data, swipeId: reply.swipeId }
    }

    const formatAndTokenizeMessage = async (msg: Message, index: number): Promise<{ chat: OpenAIChat; tokens: number }> => {
        let formatedChat = (await processScriptFull(nowChatroom,risuChatParser(msg.data, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: msg.role}), 'editprocess', index, {
            chatRole: msg.role,
        }, { chat: currentChat, toggleSnapshot, signal: abortSignal })).data
        let name = ''
        if(msg.role === 'char'){
            if(msg.saying){
                name = `${findCharacterbyIdwithCache(msg.saying).name}`
            }
            else{
                name = `${currentChar.name}`
            }
        }
        else if(msg.role === 'user'){
            name = `${getUserName(currentChat)}`
        }
        if(!msg.chatId){
            msg.chatId = v4()
        }
        let inlays:string[] = []
        if(msg.role === 'char'){
            formatedChat = formatedChat.replace(/{{(inlay|inlayed|inlayeddata)::(.+?)}}/g, (
                match: string,
                p1: string,
                p2: string
            ) => {
                if(p2 && p1 === 'inlayeddata'){
                    inlays.push(p2)
                }
                return ''
            })
        }
        else{
            const inlayMatch = formatedChat.match(/{{(inlay|inlayed|inlayeddata)::(.+?)}}/g)
            if(inlayMatch){
                for(const inlay of inlayMatch){
                    inlays.push(inlay)
                }
            }
        }

        let multimodal:MultiModal[] = []
        const modelinfo = getModelInfo(mainModel)
        if(inlays.length > 0){
            for(const inlay of inlays){
                const inlayName = inlay.replace('{{inlayed::', '').replace('{{inlay::', '').replace('}}', '').replace('{{inlayeddata::', '')
                const inlayData = await getInlayAsset(inlayName)
                if(inlayData?.type === 'image'){
                    if(modelinfo.flags.includes(LLMFlags.hasImageInput) || presetVisionCapable){
                        multimodal.push({
                            type: 'image',
                            base64: inlayData.data,
                            width: inlayData.width,
                            height: inlayData.height
                        })
                    }
                    else{
                        const captionResult = await runImageEmbedding(inlayData.data) 
                        formatedChat += `[${captionResult[0].generated_text}]`
                    }
                }
                if(inlayData?.type === 'video' || inlayData?.type === 'audio'){
                    if(multimodal.length === 0){
                        multimodal.push({
                            type: inlayData.type,
                            base64: inlayData.data
                        })
                    }
                }
                if(inlayData?.type === 'signature'){
                    multimodal.push({
                        type: 'signature',
                        base64: inlayData.data
                    })
                }
                formatedChat = formatedChat.replace(inlay, '')
            }
        }

        let attr:string[] = []
        let role:'user'|'assistant'|'system' = msg.role === 'user' ? 'user' : 'assistant'

        if(usingPromptTemplate && settings.promptSettings.sendName){
            const form = settings.groupTemplate || `<{{char}}\'s Message>\n{{slot}}\n</{{char}}\'s Message>`
            formatedChat = risuChatParser(form, {db: settings, chara: currentChar.name, chat: currentChat, toggleSnapshot}).replace('{{slot}}', formatedChat)
        }
        let thoughts:string[] = []
        const maxThoughtDepth = settings.promptSettings?.maxThoughtTagDepth ?? -1
        formatedChat = formatedChat.replace(/<Thoughts>(.+)<\/Thoughts>/gms, (match, p1) => {
            if(maxThoughtDepth === -1 || (maxThoughtDepth - ms.length) <= index){
                thoughts.push(p1)
            }
            return ''
        })

        const assetPromises:Promise<void>[] = []
        formatedChat = formatedChat.replace(/\{\{asset_?prompt::(.+?)\}\}/gmsiu, (match, p1) => {
            const moduleAssets = getModuleAssets({ char: currentChar, chat: currentChat })
            const assets = (currentChar.additionalAssets ?? []).concat(moduleAssets)
            const asset = assets.find(v => {
                return v[0] === p1
            })
            if(asset){
                assetPromises.push((async () => {
                    const assetDataBuf = await readImage(asset[1])
                    multimodal.push({
                        type: "image",
                        base64: `data:image/png;base64,${Buffer.from(assetDataBuf).toString('base64')}`
                    })
                })())
            }
            else {
                const moduleManifests = getModules({ char: currentChar, chat: currentChat })
                    .map((module) => module?.assetManifest)
                    .filter((manifest) => !!manifest)
                if (moduleManifests.length > 0 || currentChar.additionalAssetManifest || p1 === 'icon') {
                    assetPromises.push((async () => {
                        // The legacy array path above matches asset_prompt names
                        // exactly; keep the manifest path at the same strictness.
                        const resolved = await resolvePrioritizedAssetManifestNames(
                            currentChar.additionalAssetManifest,
                            moduleManifests,
                            [p1],
                            { fuzzy: false },
                        )
                        const path = resolved[p1.toLocaleLowerCase()]?.path
                        const source = path || (p1 === 'icon' ? currentChar.image ?? '' : '')
                        if (!source) return
                        const assetDataBuf = await readImage(source)
                        multimodal.push({
                            type: "image",
                            base64: `data:image/png;base64,${Buffer.from(assetDataBuf).toString('base64')}`
                        })
                    })())
                }
            }
            return ''          
        })
        await Promise.all(assetPromises)

        const chat:OpenAIChat = {
            role: role,
            content: formatedChat,
            memo: msg.chatId,
            attr: attr,
            multimodals: multimodal,
            thoughts: thoughts
        }
        if(chat.multimodals.length === 0){
            delete chat.multimodals
        }
        const tokens = await tokenizer.tokenizeChat(chat)
        return { chat, tokens }
    }

    const depthPrompts = lorepmt.actives.filter(v => {
        return (v.pos === 'depth' && v.depth > 0) || v.pos === 'reverse_depth'
    })

    const tokenizeDepthPrompts = async () => {
        let tokens = 0
        for(const depthPrompt of depthPrompts){
            const chat:OpenAIChat = {
                role: depthPrompt.role,
                content: risuChatParser(resolvePosition(depthPrompt.prompt), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
            }
            tokens += await tokenizer.tokenizeChat(chat)
        }
        return tokens
    }

    const activeHypaV3Preset = getActiveHypaV3Preset(settings, nowChatroom, currentChat)
    const editProcessScripts = (settings.presetRegex ?? [])
        .concat(nowChatroom.customscript ?? [])
        .concat(getModuleRegexScripts({ char: nowChatroom, chat: currentChat }))
    const allTriggers = (nowChatroom.triggerscript ?? [])
        .concat(getModuleTriggers({ char: nowChatroom, chat: currentChat }))
    const canBuildReverseWindow = canUseReversePromptWindow({
        hasHypaV3: Boolean(activeHypaV3Preset),
        promptTemplate,
        pluginEditProcessCount: pluginV2.editprocess.size,
        triggers: allTriggers,
        editProcessScripts,
        messageCount: ms.length,
    })

    if(canBuildReverseWindow){
        currentTokens += await tokenizeDepthPrompts()
        const selected = await selectSlidingChatWindow({
            messages: ms,
            prefixChats: chats,
            prefixChatTokens: chatTokens,
            initialCurrentTokens: currentTokens,
            maxContextTokens,
            reverseWindow: true,
            formatAndTokenize: formatAndTokenizeMessage,
        })
        stageTimings.stage1Duration = Date.now() - stageTimings.stage1Start
        chats = selected.chats
        chatTokens = selected.chatTokens
        currentTokens = selected.currentTokens
        if(selected.overflow){
            throwError(language.errors.toomuchtoken + "\n\nRequired Tokens: " + currentTokens + " / Max Context: " + maxContextTokens + " / Reserved Output: " + maxResponseTokens + "\nMax context source: " + maxContextSource)
            return false
        }
    }
    else{
        for(let index = 0; index < ms.length; index++){
            const { chat, tokens } = await formatAndTokenizeMessage(ms[index], index)
            chats.push(chat)
            chatTokens.push(tokens)
            currentTokens += tokens
        }
        currentTokens += await tokenizeDepthPrompts()

        if(activeHypaV3Preset){
            stageTimings.stage1Duration = Date.now() - stageTimings.stage1Start
            setGenerationStage(genKey, 2, generationId)
            stageTimings.stage2Start = Date.now()
            console.log("Current chat's hypaV3 Data: ", currentChat.hypaV3Data)
            const sp = await hypaMemoryV3(chats, currentTokens, maxContextTokens, currentChat, nowChatroom, tokenizer, { signal: abortSignal, toggleSnapshot, settings })
            if(sp.error){
                // Save new summary
                if (sp.memory) {
                    currentChat = live().chat
                    currentChat.hypaV3Data = sp.memory
                }
                console.log(sp)
                throwError(sp.error + "\n\nMax context source: " + maxContextSource)
                return false
            }
            chats = sp.chats
            currentTokens = sp.currentTokens
            currentChat = live().chat
            currentChat.hypaV3Data = sp.memory ?? currentChat.hypaV3Data

            currentChat = live().chat;
            console.log("[Expected to be updated] chat's HypaV3Data: ", currentChat.hypaV3Data)
            stageTimings.stage2Duration = Date.now() - stageTimings.stage2Start
            setGenerationStage(genKey, 1, generationId)
        }
        else{
            stageTimings.stage1Duration = Date.now() - stageTimings.stage1Start
            const trimmed = trimChatsToTokenBudget(chats, chatTokens, currentTokens, maxContextTokens)
            chats = trimmed.chats
            chatTokens = trimmed.chatTokens
            currentTokens = trimmed.currentTokens
            if(trimmed.overflow){
                // Spell out the budget: most reports of this error are a stray
                // max-response (e.g. 65535 from an imported prompt preset) or
                // a max-context far below the prompt, which the user can fix.
                throwError(language.errors.toomuchtoken + "\n\nRequired Tokens: " + currentTokens + " / Max Context: " + maxContextTokens + " / Reserved Output: " + maxResponseTokens + "\nMax context source: " + maxContextSource)

                return false
            }
        }
    }

    let biases:[string,number][] = settings.bias.concat(currentChar.bias).map((v) => {
        return [risuChatParser(v[0].replaceAll("\\n","\n").replaceAll("\\r","\r").replaceAll("\\\\","\\"), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}),v[1]]
    })

    let memories:OpenAIChat[] = []



    if(!promptTemplate){
        unformated.lastChat.push(chats[chats.length - 1])
        chats.splice(chats.length - 1, 1)
    }

    unformated.chats = chats.map((v) => {
        if(v.memo !== 'supaMemory' && v.memo !== 'hypaMemory'){
            v.removable = true
        }
        else if(supaMemoryCardUsed){
            memories.push(v)
            return {
                role: 'system',
                content: '',
            } as OpenAIChat
        }
        else{
            v.content = `<Previous Conversation>${v.content}</Previous Conversation>`
        }
        return v
    }).filter((v) => {
        return v.content.trim() !== '' || (v.multimodals && v.multimodals.length > 0)
    })

    for(const depthPrompt of depthPrompts){
        const chat:OpenAIChat = {
            role: depthPrompt.role,
            content: risuChatParser(resolvePosition(depthPrompt.prompt), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        }
        const depth = depthPrompt.pos === 'depth' ? (depthPrompt.depth) : (unformated.chats.length - depthPrompt.depth)
        unformated.chats.splice(depth,0,chat)
    }

    if(triggerResult){
        if(triggerResult.additonalSysPrompt.promptend){
            unformated.postEverything.push({
                role: 'system',
                content: triggerResult.additonalSysPrompt.promptend
            })
        }
        if(triggerResult.additonalSysPrompt.historyend){
            unformated.lastChat.push({
                role: 'system',
                content: triggerResult.additonalSysPrompt.historyend
            })
        }
        if(triggerResult.additonalSysPrompt.start){
            unformated.lastChat.unshift({
                role: 'system',
                content: triggerResult.additonalSysPrompt.start
            })
        }
    }

    
    //make into one

    let formated:OpenAIChat[] = []
    const formatOrder = safeStructuredClone(settings.formatingOrder)
    if(formatOrder){
        formatOrder.push('postEverything')
    }

    //continue chat model
    if(arg.continue && (mainModel.startsWith('claude') || mainModel.startsWith('gpt') || mainModel.startsWith('openrouter') || mainModel.startsWith('reverse_proxy'))){
        unformated.postEverything.push({
            role: 'system',
            content: '[Continue the last response]'
        })
    }

    function pushPrompts(cha:OpenAIChat[]){
        for(const chat of cha){
            if(!chat.content.trim() && !(chat.multimodals && chat.multimodals.length > 0)){
                continue
            }
            if(!(mainModel.startsWith('gpt') || mainModel.startsWith('claude') || mainModel === 'openrouter' || mainModel === 'reverse_proxy')){
                formated.push(chat)
                continue
            }
            if(chat.role === 'system'){
                const endf = formated.at(-1)
                if(endf && endf.role === 'system' && endf.memo === chat.memo && endf.name === chat.name){
                    formated[formated.length - 1].content += '\n\n' + chat.content
                }
                else{
                    formated.push(chat)
                }
                formated.at(-1).content += ''
            }
            else{
                formated.push(chat)
            }
        }
    }

    let promptBodyformatedForChatStore: OpenAIChat[] = []
    function pushPromptInfoBody(role: "function" | "system" | "user" | "assistant", fmt: string, promptBody: OpenAIChat[]) {
        if(!fmt.trim()){
            return
        }
        promptBody.push({
            role: role,
            content: risuChatParser(fmt, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}),
        })
    }

    if(promptTemplate){
        const template = promptTemplate

        for(const card of template){
            switch(card.type){
                case 'persona':{
                    let pmt = safeStructuredClone(unformated.personaPrompt)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(positionParser(card.innerFormat,card.type), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content)

                            if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'description':{
                    let pmt = getDescriptionPrompts(card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(positionParser(card.innerFormat,card.type), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content)
                            
                            if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'authornote':{
                    let pmt = safeStructuredClone(unformated.authorNote)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(positionParser(card.innerFormat,card.type), {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content || card.defaultText || '')
                            
                            if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'lorebook':{
                    pushPrompts(unformated.lorebook)
                    break
                }
                case 'postEverything':{
                    pushPrompts(unformated.postEverything)
                    if(usingPromptTemplate && settings.promptSettings.postEndInnerFormat){
                        pushPrompts([{
                            role: 'system',
                            content: settings.promptSettings.postEndInnerFormat
                        }])
                    }
                    break
                }
                case 'plain':
                case 'jailbreak':
                case 'cot':{
                    if((!settings.jailbreakToggle) && (card.type === 'jailbreak')){
                        continue
                    }
                    if((!settings.chainOfThought) && (card.type === 'cot')){
                        continue
                    }

                    const posType = card.type === 'plain' ? card.type2 : card.type
                    let content = positionParser(card.text, posType)

                    if(card.type2 === 'globalNote'){
                        if(currentChar.replaceGlobalNote){
                            content = positionParser(currentChar.replaceGlobalNote, posType).replaceAll('{{original}}', content)
                        }
                        if(currentChar.prebuiltAssetCommand && !card.text.includes('{{//@customimageinstruction}}')){
                            content += prebuiltAssetCommand
                        }
                        content = (risuChatParser(content, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: card.role}))
                    }
                    else if(card.type2 === 'main'){
                        content = (risuChatParser(content, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: card.role}))
                    }
                    else{
                        content = risuChatParser(content, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot, role: card.role})
                    }

                    const prompt:OpenAIChat ={
                        role: convertPromptRole[card.role],
                        content: content
                    }

                    if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat && card.type2 !== 'globalNote'){
                        pushPromptInfoBody(prompt.role, prompt.content, promptBodyformatedForChatStore)
                    }

                    pushPrompts([prompt])
                    break
                }
                case 'chatML':{
                    let prompts = parseChatML(card.text)
                    pushPrompts(prompts)
                    break
                }
                case 'chat':{
                    let start = card.rangeStart
                    let end = (card.rangeEnd === 'end') ? unformated.chats.length : card.rangeEnd
                    if(start === -1000){
                        start = 0
                        end = unformated.chats.length
                    }
                    if(start < 0){
                        start = unformated.chats.length + start
                        if(start < 0){
                            start = 0
                        }
                    }
                    if(end < 0){
                        end = unformated.chats.length + end
                        if(end < 0){
                            end = 0
                        }
                    }
                    
                    if(start >= end){
                        break
                    }

                    let chats = unformated.chats.slice(start, end)
                    if(usingPromptTemplate && settings.promptSettings.sendChatAsSystem && (!card.chatAsOriginalOnSystem)){
                        chats = systemizeChat(chats)
                    }
                    pushPrompts(chats)

                    if(settings.automaticCachePoint && !hasCachePoint){
                        let pointer = formated.length - 1
                        let depthRemaining = 3
                        while(pointer >= 0){
                            if(depthRemaining === 0){
                                break
                            }
                            if(formated[pointer].role === 'user'){
                                formated[pointer].cachePoint = true
                                depthRemaining--
                            }
                            pointer--
                        }
                    }
                    break
                }
                case 'memory':{
                    let pmt = safeStructuredClone(memories)
                    applyPromptBlockRole(pmt, card.role2)
                    if(card.innerFormat && pmt.length > 0){
                        for(let i=0;i<pmt.length;i++){
                            pmt[i].content = risuChatParser(card.innerFormat, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot}).replace('{{slot}}', pmt[i].content)

                            if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat){
                                pushPromptInfoBody(pmt[i].role, card.innerFormat, promptBodyformatedForChatStore)
                            }
                        }
                    }

                    pushPrompts(pmt)
                    break
                }
                case 'cache':{
                    let pointer = formated.length - 1
                    let depthRemaining = card.depth
                    while(pointer >= 0){
                        if(depthRemaining === 0){
                            break
                        }
                        if(formated[pointer].role === card.role || card.role === 'all'){
                            formated[pointer].cachePoint = true
                            depthRemaining--
                        }
                        pointer--
                    }
                    break
                }
            }
        }
    }
    else{
        for(let i=0;i<formatOrder.length;i++){
            const cha = unformated[formatOrder[i]]
            pushPrompts(cha)
        }
    }


    formated = formated.map((v) => {
        v.content = v.content.trim()
        return v
    })

    if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat){
        promptBodyformatedForChatStore = promptBodyformatedForChatStore.map((v) => {
            v.content = v.content.trim()
            return v
        })
    }


    if(currentChar.depth_prompt && currentChar.depth_prompt.prompt && currentChar.depth_prompt.prompt.length > 0){
        //depth_prompt
        const depthPrompt = currentChar.depth_prompt
        formated.splice(formated.length - depthPrompt.depth, 0, {
            role: 'system',
            content: risuChatParser(depthPrompt.prompt, {db: settings, chara: currentChar, chat: currentChat, toggleSnapshot})
        })
    }

    formated = await runLuaEditTrigger(currentChar, 'editRequest', formated, undefined, currentChat, toggleSnapshot, abortSignal)

    if(settings.promptInfoInsideChat && settings.promptTextInfoInsideChat){
        promptBodyformatedForChatStore = await runLuaEditTrigger(currentChar, 'editRequest', promptBodyformatedForChatStore, undefined, currentChat, toggleSnapshot, abortSignal)
        promptInfo.promptText = promptBodyformatedForChatStore
    }

    //token rechecking
    let inputTokens = 0
    const formatedTokens = new Array<number>(formated.length)

    for(let i = 0; i < formated.length; i++){
        const tok = await tokenizer.tokenizeChat(formated[i])
        formatedTokens[i] = tok
        inputTokens += tok
    }

    if(inputTokens > maxContextTokens){
        let pointer = 0
        while(inputTokens > maxContextTokens){
            if(pointer >= formated.length){
                throwError(language.errors.toomuchtoken + "\n\nAt token rechecking. Required Tokens: " + inputTokens + " / Max Context: " + maxContextTokens + " / Reserved Output: " + maxResponseTokens + "\nMax context source: " + maxContextSource)
                return false
            }
            if(formated[pointer].removable){
                inputTokens -= formatedTokens[pointer]
                formated[pointer].content = ''
            }
            pointer++
        }
        formated = formated.filter((v) => {
            return v.content !== ''  || (v.multimodals && v.multimodals.length > 0)
        })
    }

    //estimate tokens
    let outputTokens = maxResponseTokens
    if(inputTokens + outputTokens > maxContextTokens){
        outputTokens = maxContextTokens - inputTokens
    }
    // generationId minted at the top of sendChat (registered in the
    // generation-state map alongside the real chat id).
    live()
    const generationModel = getGenerationModelString(undefined, currentChat)

    generationInfo = {
        model: generationModel,
        generationId: generationId,
        runId: run.runId,
        inputTokens: inputTokens,
        outputTokens: outputTokens,
        maxContext: maxContextTokens,
        stageTiming: {
            stage1: stageTimings.stage1Duration,
            stage2: stageTimings.stage2Duration,
            stage3: 0,
            stage4: 0
        }
    }

    if(continuationSource){
        outputIndex()
        generationInfo.continuationPrefix = beforeContinuation
    }

    setGenerationStage(genKey, 3, generationId)
    stageTimings.stage3Start = Date.now()
    live()
    if(arg.preview){
        if (arg.previewOut) arg.previewOut.formated = formated
        else previewFormated = formated
        return true
    }

    // Stopped while an earlier stage was still running (possibly force-released
    // by stopGeneration): do not fire the main request for a dead send.
    // (Cast keeps TS from narrowing the post-request check below to `false`.)
    if((abortSignal as AbortSignal).aborted){
        return false
    }

    const trackGeneratedReply = !arg.continue && isNodeServer && DBState.db.nodeOnlyServerSideRequests === true
    const req = await requestChatData({
        formated: formated,
        biasString: biases,
        currentChar: currentChar,
        currentChat: live().chat,
        useStreaming: true,
        isGroupChat: false,
        bias: {},
        continue: arg.continue,
        chatId: generationId,
        realChatId: realChatId,
        imageResponse: settings.outputImageModal,
        previewBody: arg.previewPrompt,
        escape: nowChatroom.type === 'character' && nowChatroom.escapeOutput,
        rememberToolUsage: settings.rememberToolUsage,
        generationInfo,
        runId: run.runId, toggleSnapshot, settings,
        saveChatBeforeContinuationJob: arg.continue && !arg.previewPrompt ? async () => {
            const reply = live().chat.message[outputIndex()]
            if (!reply || reply.data !== beforeContinuation) return false
            // The journal needs the target before new text can replace its attribution.
            setPendingContinuation(reply, { generationId, prefix: beforeContinuation })
            trackChatForSave(sendChaId, realChatId)
            const saved = await flushSaves({ persistOnDisk: true })
            const current = live().chat.message[outputIndex()]
            continuationHasJournal = saved && !!findPendingContinuation(current, generationId)
            return continuationHasJournal
        } : undefined,
        saveChatBeforeClassicJob: !arg.beforeClaim && !arg.continue ? async () => {
            // Recovery inserts the reply into the stored chat after a tab closes.
            live()
            trackChatForSave(sendChaId, realChatId)
            const saved = await flushSaves({ persistOnDisk: true })
            live()
            return saved
        } : undefined,
        deferClaim: claim => {
            const replyId = arg.continue ? outputMessageId : undefined
            if (!replyId) {
                run.claims.push(claim)
                return
            }
            run.claims.push(async () => {
                await claim()
                const chat = resolveChatTarget(run.target)?.chat
                const reply = chat?.message.find(message => message.chatId === replyId)
                if (reply && removePendingContinuation(reply, generationId)) saveSendTargetIfHidden(run.target)
            })
        },
    }, 'model', abortSignal)
    if(continuationSource) outputIndex()
    else live()

    console.log(req)
    if(req.model){
        // Preset requests carry a user-facing label; the wire model id then
        // moves to generationInfo.modelId so both survive on the message.
        generationInfo.model = req.modelLabel ?? getGenerationModelString(req.model, currentChat)
        if(req.modelLabel) generationInfo.modelId = req.model
        console.log(generationInfo.model, req.model)
    }

    if(arg.previewPrompt && req.type === 'success'){
        if (arg.previewOut) arg.previewOut.body = req.result
        else previewBody = req.result
        return true
    }

    let result = ''
    let emoChanged = false
    let resendChat = false
    
    if(abortSignal.aborted === true){
        return false
    }
    if(req.type === 'fail'){
        throwError(req.result)
        return false
    }
    else if(req.type === 'streaming'){
        const reader = req.result.getReader()
        let msgIndex = live().chat.message.length
        let prefix = ''
        if(arg.continue){
            msgIndex = outputIndex()
            const outputMessage = live().chat.message[msgIndex]
            prefix = outputMessage.data
        }
        else{
            live().chat.message.push({
                role: 'char',
                data: "",
                saying: currentChar.chaId,
                time: Date.now(),
                generationInfo,
                generatedReplyFingerprint: trackGeneratedReply ? replyFingerprint({ role: 'char', data: '' }) : undefined,
                promptInfo,
                chatId: generationId,
            })
        }
        outputMessageId = live().chat.message[msgIndex]?.chatId
        const performanceMode: StreamingDisplayOptimizationMode = settings.streamingDisplayOptimizationMode ?? 'balanced'
        live().chat.isStreaming = true
        live().chat.activeStreamingDisplayOptimizationMode = performanceMode
        live().char.reloadKeys += 1
        let lastResponseChunk:{[key:string]:string} = {}
        let streamAborted:boolean = abortSignal.aborted
        let receivedStreamingResult = false
        const deferStreamingPostProcessing = performanceMode === 'strong'
        const coalesceStreamingDisplay = performanceMode === 'balanced' || performanceMode === 'strong'
        const streamingDisplayFlushDelay = 125
        let pendingStreamingResult: string | null = null
        let streamingFlushTimer: ReturnType<typeof setTimeout> | null = null
        let streamingFlushFrame: number | null = null
        let streamingFlushPromise: Promise<void> | null = null
        let streamingFlushQueued = false
        let streamingFlushError: unknown = null
        const writeStreamResult = (data: string) => {
            const reply = live(true).chat.message[outputIndex(true)]
            reply.data = data
            if(trackGeneratedReply) reply.generatedReplyFingerprint = replyFingerprint(reply)
            if(continuationSource) continuationSource.text = data
            if(arg.continue && data !== beforeContinuation){
                reply.generationInfo = generationInfo
                markPendingContinuationApplied(reply, generationId)
            }
        }
        const clearStreamingFlushSchedule = () => {
            if(streamingFlushTimer !== null){
                clearTimeout(streamingFlushTimer)
                streamingFlushTimer = null
            }
            if(streamingFlushFrame !== null){
                cancelAnimationFrame(streamingFlushFrame)
                streamingFlushFrame = null
            }
        }
        const flushStreamingDisplay = async () => {
            clearStreamingFlushSchedule()
            if(streamingFlushPromise){
                streamingFlushQueued = true
                return streamingFlushPromise
            }
            streamingFlushPromise = (async () => {
                do {
                    streamingFlushQueued = false
                    const nextResult = pendingStreamingResult
                    pendingStreamingResult = null
                    if(nextResult === null){
                        continue
                    }
                    if(deferStreamingPostProcessing){
                        writeStreamResult(reformatContent(prefix + nextResult))
                        live(true).char.reloadKeys += 1
                        continue
                    }
                    let result2 = await processScriptFull(nowChatroom, reformatContent(prefix + nextResult), 'editoutput', outputIndex(true), undefined, { chat: live(true).chat, toggleSnapshot, signal: abortSignal, messageId: outputMessageId })
                    writeStreamResult(result2.data)
                    emoChanged = result2.emoChanged
                    live(true).char.reloadKeys += 1
                } while(streamingFlushQueued || pendingStreamingResult !== null)
            })().finally(() => {
                streamingFlushPromise = null
            })
            return streamingFlushPromise
        }
        const scheduleStreamingDisplayFlush = () => {
            if(streamingFlushTimer !== null || streamingFlushFrame !== null){
                return
            }
            streamingFlushTimer = setTimeout(() => {
                streamingFlushTimer = null
                streamingFlushFrame = requestAnimationFrame(() => {
                    streamingFlushFrame = null
                    void flushStreamingDisplay().catch((error) => {
                        streamingFlushError ??= error
                        void reader.cancel().catch(() => {})
                    })
                })
            }, streamingDisplayFlushDelay)
        }
        const abortReader = () => {
            streamAborted = true
            void reader.cancel().catch(() => {})
        }
        abortSignal.addEventListener('abort', abortReader, { once: true })
        try {
            while(streamAborted === false){
                let readed: ReadableStreamReadResult<{ [key: string]: string }>
                try {
                    readed = await reader.read()
                }
                catch(error){
                    if(abortSignal.aborted || streamAborted){
                        streamAborted = true
                        break
                    }
                    throw error
                }
                if(readed.value){
                    lastResponseChunk = readed.value
                    const firstChunkKey = Object.keys(lastResponseChunk)[0]
                    let nextResult = lastResponseChunk[firstChunkKey] ?? ''
                    if(settings.removeIncompleteResponse){
                        nextResult = trimUntilPunctuation(nextResult)
                    }
                    if(!arg.continue || nextResult.trim()){
                        receivedStreamingResult = true
                        result = nextResult
                        if(coalesceStreamingDisplay){
                            pendingStreamingResult = result
                            scheduleStreamingDisplayFlush()
                        }
                        else{
                            let result2 = await processScriptFull(nowChatroom, reformatContent(prefix + result), 'editoutput', outputIndex(true), undefined, { chat: live(true).chat, toggleSnapshot, signal: abortSignal, messageId: outputMessageId })
                            writeStreamResult(result2.data)
                            emoChanged = result2.emoChanged
                            live(true).char.reloadKeys += 1
                        }
                    }
                }
                if(readed.done){
                    break
                }
            }
        }
        finally {
            abortSignal.removeEventListener('abort', abortReader)
            try {
                if(coalesceStreamingDisplay){
                    try {
                        await flushStreamingDisplay()
                    }
                    catch(error){
                        streamingFlushError ??= error
                    }
                }
                if(streamingFlushError !== null){
                    throw streamingFlushError
                }
                // A user Stop still post-processes the partial reply as before;
                // only skip when the target message no longer exists (the
                // character was deactivated elsewhere during a rebase).
                if(deferStreamingPostProcessing && receivedStreamingResult && live(true).chat.message[outputIndex(true)]){
                    let result2 = await processScriptFull(nowChatroom, reformatContent(prefix + result), 'editoutput', outputIndex(true), undefined, { chat: live(true).chat, toggleSnapshot, signal: abortSignal, messageId: outputMessageId })
                    writeStreamResult(result2.data)
                    emoChanged = result2.emoChanged
                }
            }
            finally {
                const target = resolveChatTarget(run.target)
                if (owned() && target && !target.chat._placeholder) {
                    if (arg.continue && outputMessageId) {
                        const reply = target.chat.message.find(message => message.chatId === outputMessageId)
                        if (reply) syncSelectedSwipe(reply)
                    }
                    target.chat.isStreaming = false
                    target.chat.activeStreamingDisplayOptimizationMode = undefined
                    target.char.reloadKeys += 1
                }
                void reader.cancel().catch(() => {})
            }
        }

        if(streamAborted || abortSignal.aborted){
            return false
        }
        if(continuationSource) outputIndex()
        if(arg.continue && !receivedStreamingResult) return await finishEmptyContinuation()

        continuationSource = undefined
        runCurrentChatFunction(live().chat)
        currentChat = live().chat
        const triggerResult = await runOwnedTrigger('output')
        if(triggerResult && triggerResult.sendAIprompt){
            resendChat = true
        }
        currentChat = live().chat
        const inlayMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
        const outputMessage = currentChat.message[inlayMessageIndex]
        if(outputMessage){
            const inlayr = runInlayScreen(currentChar, outputMessage.data, run.target)
            const swipeId = outputMessage.swipeId
            outputMessage.data = inlayr.text
            if(inlayr.promise){
                const t = await inlayr.promise
                currentChat = live().chat
                const asyncInlayMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
                if(asyncInlayMessageIndex !== -1){
                    const reply = currentChat.message[asyncInlayMessageIndex]
                    if(!arg.continue || (reply.data === inlayr.text && reply.swipeId === swipeId)) reply.data = t
                }
            }
        }
        currentChat = live().chat
        if (currentChat.message[outputIndex()].data !== beforeContinuation) run.messageId = outputMessageId
        const listenerMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
        await runChatOutputListeners(currentChar, currentChat, live().charIdx, live().chatIdx, listenerMessageIndex)
        if(settings.ttsAutoSpeech && !abortSignal.aborted){
            await sayTTS(currentChar, result, live().chat, toggleSnapshot, abortSignal)
        }
    }
    else{
        const msgs = (req.type === 'success') ? [['char',req.result]] as const 
                    : (req.type === 'multiline') ? req.result
                    : []
        if(arg.continue && !msgs[0]?.[1]?.trim()) return await finishEmptyContinuation()
        let mrerolls:string[] = []
        let outputMessageIndex = -1
        for(let i=0;i<msgs.length;i++){
            let msg = msgs[i]
            let mess = msg[1]
            let msgIndex = live().chat.message.length
            let result2 = await processScriptFull(nowChatroom, reformatContent(mess), 'editoutput', msgIndex, undefined, { chat: live().chat, toggleSnapshot, signal: abortSignal, messageId: outputMessageId })
            if(i === 0 && arg.continue){
                msgIndex = outputIndex()
                let beforeChat = live().chat.message[msgIndex]
                result2 = await processScriptFull(nowChatroom, reformatContent(beforeChat.data + mess), 'editoutput', msgIndex, undefined, { chat: live().chat, toggleSnapshot, signal: abortSignal, messageId: outputMessageId })
            }
            live()
            if(settings.removeIncompleteResponse){
                result2.data = trimUntilPunctuation(result2.data)
            }
            result = result2.data
            const inlayResult = runInlayScreen(currentChar, result, run.target)
            result = inlayResult.text
            emoChanged = result2.emoChanged
            if(i === 0 && arg.continue){
                // In place, keeping the original chatId — see the continue restamp note.
                writeContinuedMessage(live().chat.message, outputIndex(), {
                    role: 'char',
                    data: result,
                    saying: currentChar.chaId,
                    time: Date.now(),
                    generationInfo,
                    promptInfo,
                }, generationId)
                if(continuationSource) continuationSource.text = result
                if(inlayResult.promise){
                    const p = await inlayResult.promise
                    live().chat.message[outputIndex()].data = p
                    if(continuationSource) continuationSource.text = p
                }
                outputMessageIndex = outputIndex()
                if (result !== beforeContinuation) run.messageId = outputMessageId
            }
            else if(i===0){
                live().chat.message.push({
                    role: msg[0],
                    data: result,
                    saying: currentChar.chaId,
                    time: Date.now(),
                    generationInfo,
                    generatedReplyFingerprint: trackGeneratedReply ? replyFingerprint({ role: msg[0], data: result }) : undefined,
                    promptInfo,
                    chatId: generationId,
                })
                run.messageId = outputMessageId = generationId
                if(inlayResult.promise){
                    const p = await inlayResult.promise
                    live().chat.message[outputIndex()].data = p
                }
                mrerolls.push(result)
                outputMessageIndex = outputIndex()
            }
            else{
                mrerolls.push(result)
            }
            live().char.reloadKeys += 1
            if(settings.ttsAutoSpeech && !abortSignal.aborted){
                await sayTTS(currentChar, result, live().chat, toggleSnapshot, abortSignal)
            }
        }

        if(continuationSource) outputIndex()
        continuationSource = undefined
        runCurrentChatFunction(live().chat)
        currentChat = live().chat

        const triggerResult = await runOwnedTrigger('output')
        if(triggerResult && triggerResult.sendAIprompt){
            resendChat = true
        }
        currentChat = live().chat
        if(outputMessageId){
            outputMessageIndex = findMessageIndexByChatId(currentChat, outputMessageId)
            await runChatOutputListeners(currentChar, currentChat, live().charIdx, live().chatIdx, outputMessageIndex)
        }
    }

    let needsAutoContinue = false
    const resultTokens = await tokenize(result) + (arg.usedContinueTokens || 0)
    if(settings.autoContinueMinTokens > 0 && resultTokens < settings.autoContinueMinTokens){
        needsAutoContinue = true
    }

    if(settings.autoContinueChat && (!isLastCharPunctuation(result))){
        //if result doesn't end with punctuation or special characters, auto continue
        needsAutoContinue = true
    }

    if(needsAutoContinue){
        return await nextLeg({
            responseStartedAt,
            chatAdditonalTokens: arg.chatAdditonalTokens,
            continue: true,
            signal: abortSignal,
            usedContinueTokens: resultTokens,
            targetChaId: sendChaId,
            targetChatId: sendChatId,
            toggleSnapshot,
        })
    }

    const igp = risuChatParser(settings.igpPrompt ?? "", {
        chara: currentChar,
        chat: live().chat,
        toggleSnapshot,
    })

    // Stop can land while the output triggers above were still running.
    if(igp && !abortSignal.aborted){
        const igpFormated = parseChatML(igp)
        const rq = await requestChatData({
            formated: igpFormated,
            bias: {},
            currentChar,
            currentChat: live().chat, toggleSnapshot, settings,
        },'emotion', abortSignal)

        if(!abortSignal.aborted && rq.type === 'success' && typeof rq.result === 'string'){
            const msgs = live().chat.message
            if(outputIndex() >= 0){
                msgs[outputIndex()].data += rq.result
            }
        }
    }

    stageTimings.stage3Duration = Date.now() - stageTimings.stage3Start

    if(generationInfo.stageTiming) {
        generationInfo.stageTiming.stage3 = stageTimings.stage3Duration
    }
    setGenerationStage(genKey, 4, generationId)
    stageTimings.stage4Start = Date.now()

    if(resendChat){
        stageTimings.stage4Duration = Date.now() - stageTimings.stage4Start
        
        if(generationInfo.stageTiming) {
            generationInfo.stageTiming.stage1 = stageTimings.stage1Duration
            generationInfo.stageTiming.stage2 = stageTimings.stage2Duration
            generationInfo.stageTiming.stage3 = stageTimings.stage3Duration
            generationInfo.stageTiming.stage4 = stageTimings.stage4Duration
        }
        
        const lastMessageIndex = outputIndex()
        if(lastMessageIndex >= 0 && live().chat.message[lastMessageIndex].generationInfo) {
            live().chat.message[lastMessageIndex].generationInfo = generationInfo
        }
        
        return await nextLeg({
            responseStartedAt,
            signal: abortSignal,
            targetChaId: sendChaId,
            targetChatId: sendChatId,
            toggleSnapshot,
        })
    }

    if(settings.notification){
        void (async () => {
            let termuxNotified = false

            if(!termuxNotifyUnavailable){
                try {
                    const elapsedMs = performance.now() - responseStartedAt
                    const response = await fetch('/api/termux-notify', {
                        method: 'POST',
                        headers: {
                            'Content-Type': 'application/json',
                            'risu-auth': await forageStorage.createAuth()
                        },
                        body: JSON.stringify({
                            elapsedMs,
                            character: currentChar?.name ?? ''
                        })
                    })

                    if(response.status === 403 || response.status === 503){
                        termuxNotifyUnavailable = true
                    }
                    termuxNotified = response.ok
                } catch {}
            }

            if(termuxNotified){
                return
            }

            try {
                const permission = await Notification.requestPermission()
                if(permission === 'granted'){
                    const noti = new Notification('Risuai', {
                        body: result
                    })
                    noti.onclick = () => {
                        window.focus()
                        void openChatTarget(run.target)
                    }
                }
            } catch (error) {

            }
        })()
    }

    if(req.special){
        if(req.special.emotion){
            const currentEmotion = currentChar.emotionImages

            for(const emo of currentEmotion){
                if(emo[0] === req.special.emotion){
                    const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                    live()
                    appendEmotion(sendChaId, emos)
                    emoChanged = true
                    break
                }
            }
        }
    }

    if(!currentChar.inlayViewScreen){
        if(currentChar.viewScreen === 'emotion' && (!emoChanged) && (abortSignal.aborted === false)){

            let currentEmotion = currentChar.emotionImages
            let emotionList = currentEmotion.map((a) => {
                return a[0]
            })
            const tempEmotion = (get(CharEmotion)[sendChaId] ?? []).slice(-4)

            if(settings.emotionProcesser === 'embedding'){
                const hypaProcesser = new HypaProcesser()
                await hypaProcesser.addText(emotionList.map((v) => 'emotion:' + v))
                let searched = (await hypaProcesser.similaritySearchScored(result)).map((v) => {
                    v[0] = v[0].replace("emotion:",'')
                    return v
                })

                //give panaltys
                for(let i =0;i<tempEmotion.length;i++){
                    const emo = tempEmotion[i]
                    //give panalty index
                    const index = searched.findIndex((v) => {
                        return v[0] === emo[0]
                    })

                    const modifier = ((5 - ((tempEmotion.length - (i + 1))))) / 200

                    if(index !== -1){
                        searched[index][1] -= modifier
                    }
                }

                //make a sorted array by score
                const emoresult = searched.sort((a,b) => {
                    return b[1] - a[1]
                }).map((v) => {
                    return v[0]
                })

                for(const emo of currentEmotion){
                    if(emo[0] === emoresult[0]){
                        const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                        live()
                        appendEmotion(sendChaId, emos)
                        break
                    }
                }

                

                return true
            }

            function shuffleArray(array:string[]) {
                for (let i = array.length - 1; i > 0; i--) {
                    const j = Math.floor(Math.random() * (i + 1));
                    [array[i], array[j]] = [array[j], array[i]];
                }
                return array
            }

            let emobias:{[key:number]:number} = {}

            for(const emo of emotionList){
                const tokens = await tokenizeNum(emo)
                for(const token of tokens){
                    emobias[token] = 10
                }
            }

            for(let i =0;i<tempEmotion.length;i++){
                const emo = tempEmotion[i]

                const tokens = await tokenizeNum(emo[0])
                const modifier = 20 - ((tempEmotion.length - (i + 1)) * (20/4))

                for(const token of tokens){
                    emobias[token] -= modifier
                    if(emobias[token] < -100){
                        emobias[token] = -100
                    }
                }
            }        

            const promptbody:OpenAIChat[] = [
                {
                    role:'system',
                    content: `${settings.emotionPrompt2 || "From the list below, choose a word that best represents a character's outfit description, action, or emotion in their dialogue. Prioritize selecting words related to outfit first, then action, and lastly emotion. Print out the chosen word."}\n\n list: ${shuffleArray(emotionList).join(', ')} \noutput only one word.`
                },
                {
                    role: 'user',
                    content: `"Good morning, Master! Is there anything I can do for you today?"`
                },
                {
                    role: 'assistant',
                    content: 'happy'
                },
                {
                    role: 'user',
                    content: result
                },
            ]

            const rq = await requestChatData({
                formated: promptbody,
                bias: emobias,
                currentChar: currentChar,
                currentChat: live().chat, toggleSnapshot, settings,
                maxTokens: 30,
            }, 'emotion', abortSignal)

            if(rq.type === 'fail'){
                if(abortSignal.aborted){
                    return true
                }
                throwError(rq.result)
                return true
            }
            if(rq.type === 'streaming' || rq.type === 'multiline'){
                if(abortSignal.aborted){
                    return true
                }
                throwError('Unexpected response type')
                return true
            }
            else{
                emotionList = currentEmotion.map((a) => {
                    return a[0]
                })
                try {
                    const emotion:string = rq.result.replace(/ |\n/g,'').trim().toLocaleLowerCase()
                    let emotionSelected = false
                    for(const emo of currentEmotion){
                        if(emo[0] === emotion){
                            const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                            live()
                            appendEmotion(sendChaId, emos)
                            emotionSelected = true
                            break
                        }
                    }
                    if(!emotionSelected){
                        for(const emo of currentEmotion){
                            if(emotion.includes(emo[0])){
                                const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                                live()
                                appendEmotion(sendChaId, emos)
                                emotionSelected = true
                                break
                            }
                        }
                    }
                    if(!emotionSelected && emotionList.includes('neutral')){
                        const emo = currentEmotion[emotionList.indexOf('neutral')]
                        const emos:[string, string,number] = [emo[0], emo[1], Date.now()]
                        live()
                        appendEmotion(sendChaId, emos)
                        emotionSelected = true
                    }
                } catch (error) {
                    throwError(language.errors.httpError + `${error}`)
                    return true
                }
            }
            
            return true


        }
        else if(currentChar.viewScreen === 'imggen'){
            const msgs = live().chat.message
            let msgStr = ''
            for(let i = (msgs.length - 1);i>=0;i--){
                if(msgs[i].role === 'char'){
                    msgStr = `character: ${msgs[i].data.replace(/\n/g, ' ')} \n` + msgStr
                }
                else{
                    msgStr = `user: ${msgs[i].data.replace(/\n/g, ' ')} \n` + msgStr
                    break
                }
            }


            await stableDiff(currentChar, msgStr, live().chat, toggleSnapshot, abortSignal)
        }
    }

    stageTimings.stage4Duration = Date.now() - stageTimings.stage4Start
    
    if(generationInfo.stageTiming) {
        generationInfo.stageTiming.stage1 = stageTimings.stage1Duration
        generationInfo.stageTiming.stage2 = stageTimings.stage2Duration
        generationInfo.stageTiming.stage3 = stageTimings.stage3Duration
        generationInfo.stageTiming.stage4 = stageTimings.stage4Duration
    }
    
    const lastMessageIndex = outputIndex()
    if(lastMessageIndex >= 0 && live().chat.message[lastMessageIndex].generationInfo) {
        live().chat.message[lastMessageIndex].generationInfo = generationInfo
    }

    return true
}

export function appendEmotion(chaId: string, entry: [string, string, number]) {
    CharEmotion.update(m => ({ ...m, [chaId]: [...(m[chaId] ?? []).slice(-4), entry] }))
}

function systemizeChat(chat:OpenAIChat[]){
    for(let i=0;i<chat.length;i++){
        if(chat[i].role === 'user' || chat[i].role === 'assistant'){
            const attr = chat[i].attr ?? []
            if(chat[i].name?.startsWith('example_')){
                chat[i].content = chat[i].name + ': ' + chat[i].content
            }
            else if(!attr.includes('nameAdded')){
                chat[i].content = chat[i].role + ': ' + chat[i].content
            }
            chat[i].role = 'system'
            delete chat[i].memo
            delete chat[i].name
        }
    }
    return chat
}
