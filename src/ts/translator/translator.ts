import { get } from "svelte/store"
import { parseChatML } from "../parser/chatML";
import { getDatabase, type Chat, type character, type customscript } from "../storage/database.svelte"
import {
    defaultTranslatorPrompt,
    getCurrentTranslatorPresetFromState,
    type TranslatorPreset,
} from "./presets";
import { globalFetch } from "../globalApi.svelte"
import { notifyError } from "../alert"
import { requestChatData } from "../process/request/request"
import { classicModelIdFor, resolveChatModelBinding } from "../process/request/modelPresetBinding"
import { modelPresetCacheKey } from "../preset/adapter/wireInvariants"
import { doingChat, type OpenAIChat } from "../process/index.svelte"
import { isCharacterGenerating } from "../process/generationState"
import { applyMarkdownToNode, risuChatParser, type simpleCharacterArgument } from "../parser/parser.svelte"
import { selectedCharID } from "../stores.svelte"
import { clearPersistentPrefix, getPersistentItemVersion, listPersistentKeys, makeHashedStorageKey, readPersistentJson, writePersistentJson, writePersistentJsonIfVersion } from "../storage/persistentKv"
import { v4 } from "uuid"
import { getModuleRegexScripts } from "../process/modules"
import { getNodetextToSentence, sleep } from "../util"
import { processScriptFull } from "../process/scripts"
import { playNotificationSound } from '../notificationSound'

const translationCache = new Map<string, string>()

let bergamotTranslate: (text: string, from: string, to: string, html?: boolean) => Promise<string>|null = null

const llmTranslateCache = new Map<string, string>()
const llmTranslateCachePrefix = 'cache/llm-translate/'

type LLMCacheActivity = {
    requests: number
    pendingWrite?: Promise<void>
    lastManualWrite?: Promise<void>
}
const llmCacheActivities = new Map<string, LLMCacheActivity>()
let llmCacheEpoch = 0
let llmCacheClear: Promise<void> | undefined

function getLLMCacheActivity(key: string): LLMCacheActivity {
    const existing = llmCacheActivities.get(key)
    if (existing) return existing
    const activity = { requests: 0 }
    llmCacheActivities.set(key, activity)
    return activity
}

function releaseLLMCacheActivity(key: string, activity: LLMCacheActivity) {
    if (!activity.requests && !activity.pendingWrite) llmCacheActivities.delete(key)
}

function queueLLMCacheWrite<T>(key: string, activity: LLMCacheActivity, write: () => Promise<T>) {
    const ready = llmCacheClear
        ? Promise.all([activity.pendingWrite, llmCacheClear.catch(() => {})])
        : Promise.resolve(activity.pendingWrite)
    const result = ready.then(write)
    const settled = result.then(() => {}, () => {})
    activity.pendingWrite = settled
    void settled.then(() => {
        if (activity.pendingWrite !== settled) return
        activity.pendingWrite = undefined
        releaseLLMCacheActivity(key, activity)
    })
    return result
}

// An empty translation (a blocked or blank reply) is not a translation: it
// changes nothing in the cache (an empty regenerate keeps the translation that
// was there), and stored empty entries (from before this check, or a
// translation edited to nothing) are skipped. When no translation is cached,
// it is remembered for this session only, so the next view does not ask (and
// bill) again; a reload or a regenerate does.
const llmEmptyReplies = new Set<string>()

function isUsableTranslation(value: string | null | undefined): value is string {
    return typeof value === 'string' && value.trim() !== ''
}

async function readRawLLMCache(key: string): Promise<string | null> {
    const cached = llmTranslateCache.get(key)
    if (isUsableTranslation(cached)) {
        return cached
    }
    const persisted = await getPersistentLLMCache(key)
    return isUsableTranslation(persisted) ? persisted : null
}

async function getPersistentLLMCache(text: string): Promise<string | null> {
    const epoch = llmCacheEpoch
    const before = llmTranslateCache.get(text)
    if (llmCacheClear) await llmCacheClear.catch(() => {})
    if (epoch !== llmCacheEpoch) return null
    const storageKey = await makeHashedStorageKey(llmTranslateCachePrefix, text)
    const payload = await readPersistentJson<{ key: string, value: string }>(storageKey)
    if (epoch !== llmCacheEpoch) return null
    const current = llmTranslateCache.get(text)
    if (current !== before) return current ?? null
    if (!payload || payload.key !== text) {
        llmTranslateCache.delete(text)
        return null
    }
    llmTranslateCache.set(text, payload.value)
    return payload.value
}

async function setPersistentLLMCache(text: string, value: string, version?: string) {
    const storageKey = await makeHashedStorageKey(llmTranslateCachePrefix, text)
    const payload = {
        key: text,
        value,
        revision: v4(),
    }
    if (version) return writePersistentJsonIfVersion(storageKey, payload, version)
    await writePersistentJson(storageKey, payload)
    return true
}

let waitTrans = 0

export function getCurrentTranslatorPreset(): TranslatorPreset {
    return getCurrentTranslatorPresetFromState(getDatabase())
}

export type TranslationContext = { char?: character, chat?: Chat, toggleSnapshot?: Record<string, string>, signal?: AbortSignal, throwOnFailure?: boolean, regenerate?: boolean }

function currentTranslationContext(charId?: string): TranslationContext {
    const db = getDatabase()
    const char = charId ? db.characters.find(c => c?.chaId === charId) : db.characters[get(selectedCharID)]
    return { char, chat: char?.chats?.[char.chatPage] }
}

function translationModelKey(chat?: Chat) {
    const db = getDatabase()
    const binding = resolveChatModelBinding(chat, 'translate', undefined, db)
    if (binding.kind === 'classic') return [binding.kind, classicModelIdFor(binding, 'translate', db)]
    if (binding.kind === 'block') return [binding.kind, binding.reason]
    return [binding.kind, ...modelPresetCacheKey(binding.preset)]
}

function translationScope(context: TranslationContext, from: string, to: string, note?: string) {
    const chat = context.chat ?? context.char?.chats?.[context.char.chatPage]
    const preset = getCurrentTranslatorPreset()
    return [context.char?.chaId, chat?.id, from, to, note ?? context.char?.translatorNote,
        preset.prompt, preset.maxResponse, translationModelKey(chat)]
}

function translationKey(text: string, context: TranslationContext, from: string, to: string, note?: string) {
    return JSON.stringify([...translationScope(context, from, to, note), text])
}

function getTranslationSettings() {
    const db = getDatabase()
    return {
        translatorType: db.translatorType,
        deeplOptions: { ...db.deeplOptions },
        deeplXOptions: { ...db.deeplXOptions },
        useExperimentalGoogleTranslator: db.useExperimentalGoogleTranslator,
        noWaitForTranslate: db.noWaitForTranslate,
    }
}

function translationCacheKey(settings: ReturnType<typeof getTranslationSettings>, from: string, to: string, text: string) {
    const { translatorType } = settings
    const provider = translatorType === 'deeplX' ? settings.deeplXOptions.url
        : translatorType === 'deepl' ? settings.deeplOptions.freeApi
        : translatorType === 'bergamot' ? null
        : settings.useExperimentalGoogleTranslator
    return JSON.stringify([translatorType, provider, from, to, text])
}

export async function translate(text:string, reverse:boolean, context = currentTranslationContext()) {
    const db = getDatabase()
    const language = db.translator
    const modelLanguage = db.aiModel?.startsWith('novellist') ? 'ja' : 'en'
    const configuredSource = db.translatorType === 'google' || db.translatorType === 'none'
        ? (db.translatorInputLanguage || 'auto')
        : modelLanguage
    const originalLanguage = reverse && configuredSource === 'auto' ? modelLanguage : configuredSource
    if (!context.regenerate && db.translatorType !== 'llm') {
        const settings = getTranslationSettings()
        const key = translationCacheKey(settings, reverse ? language : originalLanguage, reverse ? originalLanguage : language, text)
        const cached = translationCache.get(key)
        if (cached !== undefined) return cached
    }

    return runTranslator(text, reverse, language, originalLanguage, context)
}

export async function runTranslator(text: string, reverse: boolean, translatedLanguage: string, originalLanguage: string, exarg?: TranslationContext & {translatorNote?: string}) {
    const settings = getTranslationSettings()
    const arg = {
        ...(exarg?.char ? { chat: exarg.char.chats?.[exarg.char.chatPage] } : currentTranslationContext()), ...exarg,
        from: reverse ? translatedLanguage : originalLanguage,

        to: reverse ? originalLanguage : translatedLanguage,

        host: 'translate.googleapis.com',

        translatorNote: exarg?.translatorNote
    }
    const chunks: [string, boolean][] = []
    for (const line of text.split(/\r\n?|\n/)) {
        const previous = chunks.at(-1)
        if (!line.trim() || line.startsWith('{{img') || line.startsWith('{{raw')
            || line.startsWith('{{video') || (line.startsWith('{{audio') && line.endsWith('}}'))) {
            chunks.push([line, false])
        } else if (previous?.[1]) {
            previous[0] += '\n' + line
        } else {
            chunks.push([line, true])
        }
    }

    let fullResult:string[] = []

    for(const chunk of chunks){
        if(arg.signal?.aborted){
            return text
        }
        if(chunk[1]){
            let result: string
            try {
                result = await translateMain(chunk[0].trim(), arg, settings)
            } catch (error) {
                if (arg.signal?.aborted) return text
                throw error
            }
            if(arg.signal?.aborted){
                return text
            }

            if (arg.throwOnFailure && !isUsableTranslation(result)) {
                throw new Error('The translator returned no text')
            }
            if(result.startsWith('ERR::')){
                if (arg.throwOnFailure) throw new Error(result)
                notifyError(result)
                return text
            }


            fullResult.push(result.trim())
        }
        else{
            fullResult.push(chunk[0])
        }
    }

    const result = fullResult.join("\n").trim()

    if (settings.translatorType !== 'llm' && isUsableTranslation(result)) {
        const key = translationCacheKey(settings, arg.from, arg.to, text)
        const inverseKey = translationCacheKey(settings, arg.to, arg.from, result)
        if (arg.regenerate || !translationCache.has(key)) translationCache.set(key, result)
        if (arg.from !== 'auto' && !translationCache.has(inverseKey)) translationCache.set(inverseKey, text)
    }

    return result

}

async function translateMain(
    text: string,
    arg: TranslationContext & {from: string, to: string, host: string, translatorNote?: string},
    db: ReturnType<typeof getTranslationSettings>,
) {
    if(db.translatorType === 'llm'){
        const tr = arg.to || 'en'
        return translateLLM(text, { ...arg, to: tr })
    }
    if(db.translatorType === 'deepl'){
        const body = {
            text: [text],
            target_lang: arg.to.toLocaleUpperCase(),
        }
        let url = db.deeplOptions.freeApi ? "https://api-free.deepl.com/v2/translate" : "https://api.deepl.com/v2/translate"
        const f = await globalFetch(url, {
            headers: {
                "Authorization": "DeepL-Auth-Key " + db.deeplOptions.key,
                "Content-Type": "application/json"
            },
            body: body,
            abortSignal: arg.signal,
            logCategory: 'translate',
            logSource: 'translate',
        })

        if(!f.ok){
            return 'ERR::DeepL API Error' + (await f.data)
        }
        return f.data.translations[0].text

    }
    if(db.translatorType === 'deeplX'){
        if(!db.noWaitForTranslate){
            if(waitTrans - Date.now() > 0){
                const waitTime = waitTrans - Date.now()
                waitTrans = Date.now() + 3000
                await sleep(waitTime)
                if (arg.signal?.aborted) return text
            }
        }

        let url = db.deeplXOptions.url ?? 'http://localhost:1188'

        if(url.endsWith('/')){
            url = url.slice(0, -1)
        }

        if(!url.endsWith('/translate')){
            url += '/translate'
        }

        let headers = { "Content-Type": "application/json" }

        const body = {text: text, target_lang: arg.to.toLocaleUpperCase(), source_lang: arg.from.toLocaleUpperCase()}

    
        if(db.deeplXOptions.token.trim() !== '') { headers["Authorization"] = "Bearer " + db.deeplXOptions.token}
        
        //Since the DeepLX API is non-CORS restricted, we can use the plain fetch function
        const f = await globalFetch(url, {
            method: "POST", headers, body, plainFetchForce: true, abortSignal: arg.signal,
            logCategory: 'translate', logSource: 'translate',
        })

        if(!f.ok){ return 'ERR::DeepLX API Error' + (await f.data) }

        return f.data.data;
    }
    if(db.translatorType == "bergamot") {
        if(!bergamotTranslate){
            const bergamotTranslator = await import('./bergamotTranslator')
            bergamotTranslate = bergamotTranslator.bergamotTranslate
        }

        if (arg.signal?.aborted) return text
        return bergamotTranslate(text, arg.from, arg.to, false);
    }
    if(db.useExperimentalGoogleTranslator){

        const hqAvailable = true

        if(hqAvailable){
            try {
                const ua = navigator.userAgent
                const d = await globalFetch(`https://translate.google.com/m?tl=${arg.to}&sl=${arg.from}&q=${encodeURIComponent(text)}`, {
                    headers: {
                        "User-Agent": ua,
                        "Accept": "*/*",
                    },
                    method: "GET",
                    abortSignal: arg.signal,
                    logCategory: 'translate',
                    logSource: 'translate',
                })
                const parser = new DOMParser()
                const dom = parser.parseFromString(d.data, 'text/html')
                const result = dom.querySelector('.result-container')?.textContent?.trim()
                if(result){
                    return result
                }
            } catch (error) {
                
            }
        }
    }


    if (arg.signal?.aborted) return text
    const params = new URLSearchParams({ client: 'gtx', dt: 't', sl: arg.from, tl: arg.to, q: text })
    const url = `https://${arg.host}/translate_a/single?${params}`



    const f = await fetch(url, {
        method: "GET",
        signal: arg.signal,
    })

    if (!f.ok && (arg.regenerate || arg.throwOnFailure)) return `ERR::Google translation failed (${f.status})`
    const res = await f.json()

    

    if(typeof(res) === 'string'){

        return res as unknown as string

    }

    if((!res?.[0]) || res[0].length === 0){
        if (arg.regenerate || arg.throwOnFailure) return 'ERR::Google translation returned no text'
        return text
    }

    const result = (res[0].map((s) => s[0]).filter(Boolean).join('') as string).replace(/\* ([^*]+)\*/g, '*$1*').replace(/\*([^*]+) \*/g, '*$1*');
    return result
}

export async function translateVox(text: string, context?: TranslationContext) {
    return runTranslator(text, true, 'en', 'ja', context)
}

export function isExpTranslator(){
    const db = getDatabase()
    return db.translatorType === 'llm' || db.translatorType === 'deepl' || db.translatorType === 'deeplX'
}

export async function translateHTML(html: string, reverse:boolean, charArg:simpleCharacterArgument|string = '', chatID:number, regenerate = false, target?: TranslationContext): Promise<string> {
    if(!html){
        return html
    }
    const context = { ...(target ?? currentTranslationContext(typeof charArg === 'string' ? charArg : charArg.chaId)), regenerate }
    let alwaysExistChar: character | simpleCharacterArgument;
    if(charArg !== ''){
        if(typeof(charArg) === 'string'){
            alwaysExistChar = context.char
        }
        else{
            alwaysExistChar=charArg
        }
    } else {
        alwaysExistChar = {
            type: 'simple',
            customscript: [],
            virtualscript: null,
            emotionImages: [],
            chaId: 'simple'
        }
    }
    let db = getDatabase()
    const targetCharId = context.char?.chaId
        || (charArg && typeof charArg === 'object' && 'chaId' in charArg ? charArg.chaId : (typeof charArg === 'string' ? charArg : ''))
    let DoingChat = targetCharId ? isCharacterGenerating(targetCharId) : get(doingChat)
    if(DoingChat){
        if(isExpTranslator()){
            if(!(db.translatorType === 'llm' && await getLLMCache(html, false, context) !== null)){
                if (context.throwOnFailure) throw new Error('Translation is unavailable while a reply is generating')
                return html
            }
        }
    }
    if(db.translatorType === 'llm'){
        const tr = db.translator || 'en'
        const from = db.translatorInputLanguage
        let translated = false
        const r = await translateLLM(html, {...context, to: tr, from: from, onCacheState: (cached) => { translated = !cached }})
        if (context.throwOnFailure && html.trim() && !isUsableTranslation(r)) {
            throw new Error('The translator returned no text')
        }
        if(translated && db.playMessageOnTranslateEnd){
            playNotificationSound(db.translateSound, db.translateSoundVolume)
        }

        return applyEdittransRegex(r, charArg, alwaysExistChar, chatID, context)
    }
    if(db.translatorType == "bergamot" && db.htmlTranslation) {
        const from = db.aiModel.startsWith('novellist') ? 'ja' : 'en'
        const to = db.translator || 'en'

        if(!bergamotTranslate){
            const bergamotTranslator = await import('./bergamotTranslator')
            bergamotTranslate = bergamotTranslator.bergamotTranslate
        }
 
        return applyEdittransRegex(await bergamotTranslate(html, from, to, true), charArg, alwaysExistChar, chatID, context)
    }
    const dom = new DOMParser().parseFromString(html, 'text/html');
    console.log(html)

    let promises: Promise<void>[] = [];
    const batchDisplayTranslation = db.translatorType === 'deeplX'
    const separator = '\n■\n'
    let batch: { node: Node, source: string, reprocessDisplayScript: boolean }[] = []
    let batchLength = 0

    async function flushTranslationBatch() {
        const nodes = batch
        batch = []
        batchLength = 0
        if (!nodes.length || context.signal?.aborted) return

        const sources = nodes.map(({ source }) => source)
        const parts = sources.length > 1 && sources.every(source => !source.includes('■'))
            ? (await translate(sources.join(separator), reverse, context)).split('■')
            : []
        const usableBatch = parts.length === nodes.length && parts.every(isUsableTranslation)

        for (const [index, { node, source, reprocessDisplayScript }] of nodes.entries()) {
            if (context.signal?.aborted) return
            const translated = usableBatch ? parts[index] : await translate(source, reverse, context)
            if (context.signal?.aborted) return
            const leading = source.match(/^\s*/)[0]
            const trailing = source.match(/\s*$/)[0]
            await applyNodeTranslation(node, leading + translated.trim() + trailing, reprocessDisplayScript)
        }
    }

    async function translateNodeText(node: Node, reprocessDisplayScript = false) {
        const source = node.textContent
        if (!source?.trim()) return

        if (batchDisplayTranslation) {
            if (batchLength + source.length >= 5000) await flushTranslationBatch()
            batchLength += (batch.length ? separator.length : 0) + source.length
            batch.push({ node, source, reprocessDisplayScript })
            return
        }

        const translated = await Promise.all(source.split(/\n\n+/g).map(chunk => translate(chunk, reverse, context)))
        await applyNodeTranslation(node, translated.join('\n\n'), reprocessDisplayScript)
    }

    async function applyNodeTranslation(node: Node, translated: string, reprocessDisplayScript: boolean) {
        if (!reprocessDisplayScript) {
            node.textContent = translated
            return
        }
        const { data: processedTranslated } = await processScriptFull(
            context.char ?? alwaysExistChar,
            translated,
            'editdisplay',
            chatID,
            {},
            { chat: context.chat, toggleSnapshot: context.toggleSnapshot, signal: context.signal },
        )
        if (translated === processedTranslated) {
            node.textContent = translated
            applyMarkdownToNode(node)
            return
        }
        const newNode = dom.createElement(node.nodeType === Node.TEXT_NODE ? 'span' : node.nodeName)
        newNode.innerHTML = processedTranslated
        node.parentNode.replaceChild(newNode, node)
        applyMarkdownToNode(newNode)
    }

    // Recursive function to translate all text nodes
    async function translateNode(node: Node, parent?: Node): Promise<void> {
        if (node.nodeType === Node.TEXT_NODE) {
            // Translate the text content of the node
            if(node.textContent && parent){
                const parentName = parent.nodeName.toLowerCase();
                if(parentName === 'script' || parentName === 'style'){
                    return
                }
                if (batchDisplayTranslation) {
                    await translateNodeText(node)
                    return
                }
                if(promises.length > 10){
                    await Promise.all(promises)
                    promises = []
                }
                promises.push(translateNodeText(node))
            }
        } else if(node.nodeType === Node.ELEMENT_NODE) {
            // Translate child nodes
            //skip if it's a script or style tag
            if(node.nodeName.toLowerCase() === 'script' || node.nodeName.toLowerCase() === 'style'){
                return
            }
            // combineTranslation feature
            if (
                db.combineTranslation &&
                node.nodeName.toLowerCase() === "p" &&
                node instanceof HTMLElement
            ) {
                const children = Array.from(node.childNodes);
                const blacklist = ["img", "iframe", "script", "style", "div", "button", "audio", "video"];
                const hasBlacklistChild = children.some((child) =>
                    blacklist.includes(child.nodeName.toLowerCase())
                );
                if (!hasBlacklistChild && (node as Element)?.getAttribute('translate') !== 'no'){
                    const text = getNodetextToSentence(node);
                    const sentences = text.split("\n");
                    if (sentences.length > 1) {
                        // Multiple sentences seperated by <br> tags
                        // reconstruct the p tag
                        node.innerHTML = "";
                        for (const sentence of sentences) {
                            const newNode = dom.createElement("span");
                            newNode.textContent = sentence;
                            node.appendChild(newNode);
                            await translateNodeText(newNode, true);
                            node.appendChild(dom.createElement("br"));
                        }
                    } else {
                        // Single sentence
                        node.innerHTML = sentences[0];
                        await translateNodeText(node, true);
                    }
                    return;
                }
            }

            for (const child of Array.from(node.childNodes)) {
                if(node.nodeType === Node.ELEMENT_NODE && (node as Element)?.getAttribute('translate') === 'no'){
                    continue
                }
                await translateNode(child, node);
            }
        }
    }
    

    // Start translation from the body element
    await translateNode(dom.body);

    await flushTranslationBatch()

    await Promise.all(promises)
    // Serialize the DOM back to HTML
    const serializer = new XMLSerializer();
    let translatedHTML = serializer.serializeToString(dom);
    // Remove the outer <html|body|head> tags
    translatedHTML = translatedHTML.replace(/<\/?(html|body|head)[^>]*>/g, '');

    translatedHTML = applyEdittransRegex(translatedHTML, charArg, alwaysExistChar, chatID, context);

    // console.log(html)
    // console.log(translatedHTML)
    // Return the translated HTML, excluding the outer <body> tags if needed
    return translatedHTML
}

async function translateLLM(text:string, arg:TranslationContext & {to:string, from:string, translatorNote?:string, onCacheState?:(cached:boolean) => void}):Promise<string>{
    if (arg.signal?.aborted || !text.trim()) {
        return text
    }
    const originalText = text
    const cacheEpoch = llmCacheEpoch
    const resolveCacheKey = () => translationKey(originalText, arg, arg.from, arg.to, arg.translatorNote)
    const cacheKey = resolveCacheKey()
    if(!arg.regenerate){
        // A cached translation (stored, imported or edited) wins over the
        // session's empty-reply marker; fall back to pre-upgrade raw entries.
        const cacheMatch = await readRawLLMCache(cacheKey) ?? await readRawLLMCache(originalText)
        if (arg.signal?.aborted) return text
        if (cacheEpoch === llmCacheEpoch && cacheKey === resolveCacheKey()) {
            if (cacheMatch !== null) {
                arg.onCacheState?.(true)
                return cacheMatch
            }
            if (!arg.throwOnFailure && llmEmptyReplies.has(cacheKey)) {
                arg.onCacheState?.(true)
                return ''
            }
        }
    }
    // The cache is looked up (above) with the original text, so it must be stored
    // under the same key. `text` gets mutated below for the request; storing under
    // the mutated string made every <style>-bearing message a permanent cache miss
    // that re-billed the LLM and piled up orphan entries.
    const styleDecodeRegex = /\<risu-style\>(.+?)\<\/risu-style\>/gms
    let styleDecodes:string[] = []
    text = text.replace(styleDecodeRegex, (match, p1) => {
        styleDecodes.push(p1)
        return `<style-data style-index="${styleDecodes.length-1}"></style-data>`
    })

    const db = getDatabase()
    const currentChar = arg.char
    let translatorNote = ""
    console.log(arg.translatorNote)
    if(arg.translatorNote){
        translatorNote = arg.translatorNote
    }
    else if (currentChar?.type === "character") {
        translatorNote = currentChar.translatorNote ?? ""
    } else {
        translatorNote = ""
    }
    console.log(translatorNote)

    let formated:OpenAIChat[] = []
    const preset = getCurrentTranslatorPreset()
    let prompt = preset.prompt || defaultTranslatorPrompt
    let parsedPrompt = parseChatML(prompt.replaceAll('{{slot::from}}', arg.from).replaceAll('{{slot}}', arg.to).replaceAll('{{solt::content}}', text).replaceAll('{{slot::content}}', text).replaceAll('{{slot::tnote}}', translatorNote))
    if(parsedPrompt){
        formated = parsedPrompt
    }
    else{
        prompt = prompt.replaceAll('{{slot}}', arg.to).replaceAll('{{slot::tnote}}', translatorNote).replaceAll('{{slot::from}}', arg.from)
        formated = [
            {
                'role': 'system',
                'content': prompt
            },
            {
                'role': 'user',
                'content': text
            }
        ]
    }
    const requestKey = resolveCacheKey()
    const activity = getLLMCacheActivity(requestKey)
    const rawActivity = getLLMCacheActivity(originalText)
    const manualAtStart = activity.lastManualWrite
    const rawAtStart = rawActivity.lastManualWrite
    const hasNewerWrite = () => activity.lastManualWrite !== manualAtStart || rawActivity.lastManualWrite !== rawAtStart
    activity.requests++
    rawActivity.requests++
    try {
        let version: string | null | undefined
        try {
            const storageKey = await makeHashedStorageKey(llmTranslateCachePrefix, requestKey)
            version = await getPersistentItemVersion(storageKey)
        } catch (error) {
            console.warn('Could not read translation cache version', error)
        }
        if (arg.signal?.aborted || requestKey !== resolveCacheKey()) return text
        const rq = await requestChatData({
            formated,
            bias: {},
            useStreaming: false,
            noMultiGen: true,
            maxTokens: preset.maxResponse,
            currentChar, currentChat: arg.chat, toggleSnapshot: arg.toggleSnapshot,
        }, 'translate', arg.signal)

        if (arg.signal?.aborted) return text
        if (cacheEpoch === llmCacheEpoch && requestKey === resolveCacheKey() && hasNewerWrite()) {
            await Promise.all([activity.lastManualWrite?.catch(() => {}), rawActivity.lastManualWrite?.catch(() => {})])
            if (arg.signal?.aborted) return text
            const cached = await readRawLLMCache(requestKey)
                ?? (rawActivity.lastManualWrite !== rawAtStart ? await readRawLLMCache(originalText) : null)
            if (cached !== null || llmEmptyReplies.has(requestKey)) {
                arg.onCacheState?.(true)
                return cached ?? ''
            }
        }
        if (rq.type === 'fail') {
            if (arg.throwOnFailure) throw new Error(rq.result)
            notifyError(rq.result)
            return text
        }
        if (rq.type === 'streaming' || rq.type === 'multiline') {
            if (arg.throwOnFailure) throw new Error('Unexpected translation response type')
            notifyError('Unexpected response type')
            return text
        }
        const result = rq.result.replace(/<style-data style-index="(\d+)" ?\/?>/g, (match, p1) => {
            return styleDecodes[parseInt(p1)] ?? ''
        }).replace(/<\/style-data>/g, '')
        if (cacheEpoch === llmCacheEpoch && requestKey === resolveCacheKey() && !hasNewerWrite()) {
            if (isUsableTranslation(result)) {
                const write = queueLLMCacheWrite(requestKey, activity, async () => {
                    if (cacheEpoch !== llmCacheEpoch || hasNewerWrite()) return
                    if (version && !await setPersistentLLMCache(requestKey, result, version)) {
                        return await getPersistentLLMCache(requestKey)
                    }
                    if (cacheEpoch !== llmCacheEpoch || hasNewerWrite()) return
                    llmEmptyReplies.delete(requestKey)
                    llmTranslateCache.set(requestKey, result)
                    if (version === null) await setPersistentLLMCache(requestKey, result)
                }).catch(error => { console.warn('Could not persist generated translation', error) })
                if (version) {
                    const winner = await write
                    if (arg.signal?.aborted) return text
                    if (typeof winner === 'string') {
                        arg.onCacheState?.(true)
                        return winner
                    }
                }
            } else {
                llmEmptyReplies.add(requestKey)
            }
        }
        arg.onCacheState?.(false)
        return result
    } finally {
        activity.requests--
        rawActivity.requests--
        releaseLLMCacheActivity(requestKey, activity)
        releaseLLMCacheActivity(originalText, rawActivity)
    }
}

export function clearLLMCache(): Promise<void> {
    llmCacheEpoch++
    llmTranslateCache.clear()
    llmEmptyReplies.clear()
    // Finish writes already sent to storage before deleting the prefix.
    const writes = Array.from(llmCacheActivities.values(), activity => activity.pendingWrite)
    const clear = Promise.all([llmCacheClear?.catch(() => {}), ...writes])
        .then(() => clearPersistentPrefix(llmTranslateCachePrefix))
    llmCacheClear = clear
    void clear.finally(() => {
        if (llmCacheClear === clear) llmCacheClear = undefined
    }).catch(() => {})
    return clear
}

function visibleTranslationKey(text: string, context = currentTranslationContext()) {
    const db = getDatabase()
    return translationKey(text, context, db.translatorInputLanguage, db.translator || 'en')
}

export async function getLLMCache(text:string, resolved = false, context?: TranslationContext):Promise<string | null>{
    if (resolved) {
        return readRawLLMCache(text)
    }
    const scopedKey = visibleTranslationKey(text, context)
    return await readRawLLMCache(scopedKey) ?? readRawLLMCache(text)
}

export async function getLLMCacheForEdit(sourceText: string | Promise<string>, context = currentTranslationContext()) {
    const db = getDatabase()
    const scope = translationScope(context, db.translatorInputLanguage, db.translator || 'en')
    const text = await sourceText
    const key = JSON.stringify([...scope, text])
    const data = text ? await readRawLLMCache(key) ?? await readRawLLMCache(text) : null
    return { key, data }
}

export async function searchLLMCache(partialKey:string):Promise<{key: string, value: string}[]>{
    const epoch = llmCacheEpoch
    if (llmCacheClear) await llmCacheClear.catch(() => {})
    if (epoch !== llmCacheEpoch) return []
    const results:{key: string, value: string}[] = []
    for(const [key, value] of llmTranslateCache){
        if(key.includes(partialKey)){
            results.push({key, value})
        }
    }
    const storageKeys = await listPersistentKeys(llmTranslateCachePrefix)
    if (epoch !== llmCacheEpoch) return []
    for (const storageKey of storageKeys) {
        const payload = await readPersistentJson<{ key: string, value: string }>(storageKey)
        if (epoch !== llmCacheEpoch) return []
        if (!payload || !payload.key.includes(partialKey)) {
            continue
        }
        if (results.some((entry) => entry.key === payload.key)) {
            continue
        }
        const value = llmTranslateCache.get(payload.key) ?? payload.value
        llmTranslateCache.set(payload.key, value)
        results.push({ key: payload.key, value })
    }
    return results
}

export async function setLLMCache(key:string, value:string, context?: TranslationContext):Promise<void>{
    await saveLLMCacheEdit(visibleTranslationKey(key, context), value)
}

export function saveLLMCacheEdit(key: string, value: string): Promise<void> {
    return writeLLMCacheEntry(key, value, true)
}

function writeLLMCacheEntry(key: string, value: string, edited: boolean): Promise<void> {
    const epoch = llmCacheEpoch
    const activity = getLLMCacheActivity(key)
    const save = queueLLMCacheWrite(key, activity, async () => {
        if (epoch !== llmCacheEpoch) return
        await setPersistentLLMCache(key, value)
        if (epoch !== llmCacheEpoch) return
        if (isUsableTranslation(value)) llmEmptyReplies.delete(key)
        else if (edited) llmEmptyReplies.add(key)
        llmTranslateCache.set(key, value)
    })
    activity.lastManualWrite = save
    return save
}

export async function exportLLMCacheAsJSON():Promise<Record<string, string>>{
    const epoch = llmCacheEpoch
    if (llmCacheClear) await llmCacheClear.catch(() => {})
    if (epoch !== llmCacheEpoch) return {}
    const result:Record<string, string> = {}
    for(const [key, value] of llmTranslateCache){
        result[key] = value
    }
    const storageKeys = await listPersistentKeys(llmTranslateCachePrefix)
    if (epoch !== llmCacheEpoch) return {}
    for (const storageKey of storageKeys) {
        const payload = await readPersistentJson<{ key: string, value: string }>(storageKey)
        if (epoch !== llmCacheEpoch) return {}
        if (payload && !(payload.key in result)) {
            result[payload.key] = payload.value
        }
    }
    return result
}

export async function importLLMCacheFromJSON(data:Record<string, string>):Promise<{count: number, failed: number}>{
    const epoch = llmCacheEpoch
    let count = 0
    let failed = 0
    for(const [key, value] of Object.entries(data)){
        if (epoch !== llmCacheEpoch) {
            failed++
            continue
        }
        try {
            await writeLLMCacheEntry(key, value, false)
            if (epoch === llmCacheEpoch) count++
            else failed++
        } catch {
            failed++
        }
    }
    return {count, failed}
}


interface pEdittransScript {
    script: customscript
    flag: string
    order: number
    actions: string[]
}

export function applyEdittransRegex(
      text: string,
      charArg: simpleCharacterArgument | string,
      alwaysExistChar: character | simpleCharacterArgument,
      chatID = -1, context?: TranslationContext
  ): string {
      if (charArg === '') return text

      const db = getDatabase()
      let scripts: customscript[] = []
      scripts = (db.presetRegex ?? []).concat(getModuleRegexScripts({ char: alwaysExistChar, chat: context?.chat }) ?? []).concat(alwaysExistChar?.customscript ?? [])

      const parsedScripts: pEdittransScript[] = []
      let orderChanged = false

      for (const script of scripts) {
          if (script.type !== 'edittrans') {
              continue
          }
          if (!script.in) {
              continue
          }

          let flag = 'g'
          if (script.ableFlag) {
              flag = script.flag || 'g'
          }

          let order = 0
          const actions: string[] = []

          //parse custom flags, same as processScriptFull
          flag = flag.replace(/<(.+?)>/g, (v: string, p1: string) => {
              const meta = p1.split(',').map((v) => v.trim())
              for (const m of meta) {
                  if (m.startsWith('order ')) {
                      order = parseInt(m.substring(6))
                      orderChanged = true
                  }
                  else {
                      actions.push(m)
                  }
              }

              return ''
          })

          if (actions.includes('move_top') || actions.includes('move_bottom')) {
              flag = flag.replace('g', '') //temperary fix
          }

          //remove unsupported flag
          flag = flag.trim().replace(/[^dgimsuvy]/g, '')

          //remove repeated flags
          flag = flag.split('').filter((v, i, a) => a.indexOf(v) === i).join('')

          if (flag.length === 0) {
              flag = 'u'
          }

          parsedScripts.push({ script, flag, order, actions })
      }

      if (orderChanged) {
          parsedScripts.sort((a, b) => b.order - a.order) //sort by order
      }

      for (const pscript of parsedScripts) {
          try {
              const script = pscript.script

              let input = script.in
              if (pscript.actions.includes('cbs')) {
                  input = risuChatParser(input, { chatID, chara: context?.char, chat: context?.chat, toggleSnapshot: context?.toggleSnapshot })
              }

              const reg = new RegExp(input, pscript.flag)
              const outScript = script.out.replaceAll("$n", "\n")

              if (pscript.actions.includes('move_top') || pscript.actions.includes('move_bottom')) {
                  const isGlobal = pscript.flag.includes('g')
                  const matchAll = isGlobal ? text.matchAll(reg) : [text.match(reg)]
                  text = text.replace(reg, "")
                  for (const matched of matchAll) {
                      if (matched) {
                          const inData = matched[0]
                          const out = outScript
                              .replace(/(?<!\$)\$[0-9]+/g, (v) => {
                                  const index = parseInt(v.substring(1))
                                  if (index < matched.length) {
                                      return matched[index]
                                  }
                                  return v
                              })
                              .replace(/\$\&/g, inData)
                              //kept identical to processScriptFull, where parseInt on a group name never resolves
                              .replace(/(?<!\$)\$<([^>]+)>/g, (v) => {
                                  const groupName = parseInt(v.substring(2, v.length - 1))
                                  if (matched.groups && matched.groups[groupName]) {
                                      return matched.groups[groupName]
                                  }
                                  return v
                              })
                          if (pscript.actions.includes('move_top')) {
                              text = out + '\n' + text
                          }
                          else {
                              text = text + '\n' + out
                          }
                      }
                  }
              }
              else {
                  text = text.replace(reg, outScript)
              }
          } catch (error) {
              console.error(error)
          }
      }
      return text
  }
