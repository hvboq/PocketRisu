import { get } from "svelte/store";
import { getChatVarOf, setChatVarOf } from '../parser/chatVar.svelte';
import {selectedCharID} from '../stores.svelte'
import { type Chat, type Message, type character, type loreBook } from "../storage/database.svelte";
import { DBState } from '../stores.svelte';
import { tokenize } from "../tokenizer";
import { risuChatParser } from "../parser/parser.svelte";
import { findCharacterbyId, pickHashRand, selectSingleFile } from "../util";
import { alertError, notifySuccess } from "../alert";
import { language } from "../../lang";
import { downloadFile } from "../globalApi.svelte";
import { getModuleLorebooks } from "./modules";
import { CCardLib } from "@risuai/ccardlib";
import { v4 } from "uuid";

export function addLorebook(type:number) {
    const selectedID = get(selectedCharID)
    // -1 = settings-page global lorebook; it must not touch characters[selectedID]
    // (selectedID can be -1 on the settings screen).
    if(type === -1){
        const globalData = DBState.db.loreBook[DBState.db.loreBookPage].data
        globalData.push({
            key: '',
            comment: `New Lore ${globalData.length + 1}`,
            content: '',
            mode: 'normal',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false
        })
        return
    }
    if(type === 0){
        DBState.db.characters[selectedID].globalLore.push({
            key: '',
            comment: `New Lore ${DBState.db.characters[selectedID].globalLore.length + 1}`,
            content: '',
            mode: 'normal',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false
        })
    }
    else{
        const page = DBState.db.characters[selectedID].chatPage
        DBState.db.characters[selectedID].chats[page].localLore.push({
            key: '',
            comment: `New Lore ${DBState.db.characters[selectedID].chats[page].localLore.length + 1}`,
            content: '',
            mode: 'normal',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false
        })
    }
}

export function addLorebookFolder(type:number) {
    const selectedID = get(selectedCharID)
    const id = v4()
    // -1 = settings-page global lorebook (see addLorebook).
    if(type === -1){
        DBState.db.loreBook[DBState.db.loreBookPage].data.push({
            key: '\uf000folder:' + id,
            comment: `New Folder`,
            content: '',
            mode: 'folder',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false,
        })
        return
    }
    if(type === 0){
        DBState.db.characters[selectedID].globalLore.push({
            key: '\uf000folder:' + id,
            comment: `New Folder`,
            content: '',
            mode: 'folder',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false,
        })
    }
    else{
        const page = DBState.db.characters[selectedID].chatPage
        DBState.db.characters[selectedID].chats[page].localLore.push({
            key: '\uf000folder:' + id,
            comment: `New Folder`,
            content: '',
            mode: 'folder',
            insertorder: 100,
            alwaysActive: false,
            secondkey: "",
            selective: false,
        })
    }
}

export async function loadLoreBookV3Prompt(target?: {
    char?: character
    chat?: Chat
    toggleSnapshot?: Record<string, string>
}){
    const selectedID = get(selectedCharID)
    const char = target?.char ?? DBState.db.characters[selectedID]
    const page = char.chatPage
    const chatObj = target?.chat ?? char.chats[page]
    const characterLore = char.globalLore ?? []
    const chatLore = chatObj.localLore ?? []
    const moduleLorebook = getModuleLorebooks({ char, chat: chatObj })
    const fullLore = safeStructuredClone(characterLore.concat(chatLore).concat(moduleLorebook))
    const currentChat = chatObj.message
    const loreDepth = char.loreSettings?.scanDepth ?? DBState.db.loreBookDepth
    const loreToken = char.loreSettings?.tokenBudget ?? DBState.db.loreBookToken
    const fullWordMatchingSetting = char.loreSettings?.fullWordMatching ?? false
    const chatLength = currentChat.length + 1 //includes first message
    const recursiveScanning = char.loreSettings?.recursiveScanning ?? true
    let recursivePrompt:{
        prompt: string,
        source: string,
        data: string
    }[] = []
    let matchLog:{
        prompt: string,
        source: string
        activated: string
    }[] = []

    interface NormalizedScanEntry {
        role: 'user' | 'char' | null
        fixedSource?: string
        promptRaw: string
        dataRaw: string
        promptLowerClean: string
        dataLowerClean: string
        dataNoSpaces: string
        wordSet: Set<string> | null
    }

    const cleanLower = (text: string) =>
        text.toLocaleLowerCase().replace(/\{\{\/\/(.+?)\}\}/g, '').replace(/\{\{comment:(.+?)\}\}/g, '')

    const findCharNameCache = new Map<string, string | null>()
    const normalizedMessages: (NormalizedScanEntry | undefined)[] = new Array(currentChat.length)
    const normalizedRecursive: NormalizedScanEntry[] = []

    const normalizeMessageEntry = (msg: Message): NormalizedScanEntry => {
        const isUser = msg.role === 'user'
        let promptRaw: string
        if (isUser) {
            promptRaw = `\x01{{${DBState.db.username}}}:` + msg.data + '\x01'
        } else {
            let sayingName: string | null = null
            if (msg.name == null && msg.saying) {
                if (findCharNameCache.has(msg.saying)) {
                    sayingName = findCharNameCache.get(msg.saying)!
                } else {
                    sayingName = findCharacterbyId(msg.saying)?.name ?? null
                    findCharNameCache.set(msg.saying, sayingName)
                }
            }
            promptRaw = `\x01{{${msg.name ?? sayingName ?? char.name}}}:` + msg.data + '\x01'
        }
        const dataRaw = msg.data
        const promptLowerClean = cleanLower(promptRaw)
        const dataLowerClean = cleanLower(dataRaw)
        return {
            role: isUser ? 'user' : 'char',
            promptRaw,
            dataRaw,
            promptLowerClean,
            dataLowerClean,
            dataNoSpaces: dataLowerClean.replace(/ /g, ''),
            wordSet: null,
        }
    }

    const getNormalizedMessageEntry = (messages: Message[], absIdx: number): NormalizedScanEntry => {
        if (messages === currentChat) {
            let entry = normalizedMessages[absIdx]
            if (!entry) {
                entry = normalizeMessageEntry(messages[absIdx])
                normalizedMessages[absIdx] = entry
            }
            return entry
        }
        return normalizeMessageEntry(messages[absIdx])
    }

    const buildNormalizedRecursiveEntry = (source: string, content: string): NormalizedScanEntry => {
        const lowerClean = cleanLower(content)
        return {
            role: null,
            fixedSource: 'lorebook ' + source,
            promptRaw: content,
            dataRaw: content,
            promptLowerClean: lowerClean,
            dataLowerClean: lowerClean,
            dataNoSpaces: lowerClean.replace(/ /g, ''),
            wordSet: null,
        }
    }

    const searchMatch = (messages:Message[],arg:{
        keys:string[],
        searchDepth:number,
        regex:boolean
        fullWordMatching:boolean
        all?:boolean
        dontSearchWhenRecursive: boolean
    }) => {
        const rawStart = messages.length - arg.searchDepth
        const sliceStart = Number.isNaN(rawStart)
            ? 0
            : rawStart < 0
                ? Math.max(messages.length + rawStart, 0)
                : Math.min(rawStart, messages.length)
        const newKeys: string[] = []
        for (const key of arg.keys) {
            const trimmed = key.trim()
            if (trimmed.length > 0) {
                newKeys.push(trimmed)
            }
        }
        arg.keys = newKeys

        if(arg.regex){
            const regexes: { regex: RegExp, source: string }[] = []
            for(const regexString of newKeys){
                const parsed = regexString.match(/^\/([\s\S]*)\/([dgimsuvy]*)$/)
                if(!parsed){
                    return false
                }
                const [, pattern, flags] = parsed

                try {
                    regexes.push({
                        regex: new RegExp(pattern, flags),
                        source: regexString
                    })
                } catch (error) {
                    return false
                }
            }
            for(let absIdx = sliceStart; absIdx < messages.length; absIdx++){
                const entry = getNormalizedMessageEntry(messages, absIdx)
                for(const {regex, source} of regexes){
                    regex.lastIndex = 0
                    if(regex.test(entry.dataRaw)){
                        matchLog.push({
                            prompt: entry.promptRaw,
                            source: `message ${absIdx - sliceStart} by ${entry.role}`,
                            activated: source
                        })
                        return true
                    }
                }
            }
            if(!arg.dontSearchWhenRecursive){
                for(let rIdx = 0; rIdx < normalizedRecursive.length; rIdx++){
                    const entry = normalizedRecursive[rIdx]
                    for(const {regex, source} of regexes){
                        regex.lastIndex = 0
                        if(regex.test(entry.dataRaw)){
                            matchLog.push({
                                prompt: entry.promptRaw,
                                source: entry.fixedSource!,
                                activated: source
                            })
                            return true
                        }
                    }
                }
            }
            return false
        }

        const allMode = arg.all ?? false
        let allModeMatched = true

        if(arg.fullWordMatching){
            const lowerKeys = newKeys.map((key) => key.toLocaleLowerCase())
            const scanFullWord = (entry: NormalizedScanEntry, getSource: () => string): boolean => {
                const wordSet = (entry.wordSet ??= new Set(entry.dataLowerClean.split(' ')))
                for(let k = 0; k < newKeys.length; k++){
                    if(wordSet.has(lowerKeys[k])){
                        matchLog.push({
                            prompt: entry.promptLowerClean,
                            source: getSource(),
                            activated: newKeys[k]
                        })
                        if(!allMode){
                            return true
                        }
                    }
                    else if(allMode){
                        allModeMatched = false
                    }
                }
                return false
            }

            for(let absIdx = sliceStart; absIdx < messages.length; absIdx++){
                const entry = getNormalizedMessageEntry(messages, absIdx)
                const relIdx = absIdx - sliceStart
                if(scanFullWord(entry, () => `message ${relIdx} by ${entry.role}`)){
                    return true
                }
            }
            if(!arg.dontSearchWhenRecursive){
                for(let rIdx = 0; rIdx < normalizedRecursive.length; rIdx++){
                    const entry = normalizedRecursive[rIdx]
                    if(scanFullWord(entry, () => entry.fixedSource!)){
                        return true
                    }
                }
            }
        }
        else{
            const realKeys = newKeys.map((key) => key.toLocaleLowerCase().replace(/ /g, ''))
            const scanPartial = (entry: NormalizedScanEntry, getSource: () => string): boolean => {
                const mText = entry.dataNoSpaces
                for(let k = 0; k < newKeys.length; k++){
                    if(mText.includes(realKeys[k])){
                        matchLog.push({
                            prompt: entry.promptLowerClean,
                            source: getSource(),
                            activated: newKeys[k]
                        })
                        if(!allMode){
                            return true
                        }
                    }
                    else if(allMode){
                        allModeMatched = false
                    }
                }
                return false
            }

            for(let absIdx = sliceStart; absIdx < messages.length; absIdx++){
                const entry = getNormalizedMessageEntry(messages, absIdx)
                const relIdx = absIdx - sliceStart
                if(scanPartial(entry, () => `message ${relIdx} by ${entry.role}`)){
                    return true
                }
            }
            if(!arg.dontSearchWhenRecursive){
                for(let rIdx = 0; rIdx < normalizedRecursive.length; rIdx++){
                    const entry = normalizedRecursive[rIdx]
                    if(scanPartial(entry, () => entry.fixedSource!)){
                        return true
                    }
                }
            }
        }
        if(allMode && allModeMatched){
            return true
        }
        return false
    
    }

    let matching = true
    let actives:{
        depth:number,
        pos:string,
        prompt:string
        role:'system'|'user'|'assistant'
        order:number
        tokens:number
        priority:number
        source:string
        inject:{
            operation:'append'|'prepend'|'replace',
            location:string,
            param:string
            lore:boolean
        }|null
    }[] = []
    let activatedIndexes = new Set<number>()
    let disabledUIPrompts:string[] = []
    let matchTimes = 0
    while(matching){
        matching = false
        for(let i=0;i<fullLore.length;i++){
            if(activatedIndexes.has(i)){
                continue
            }
            if(!fullLore[i].alwaysActive && !fullLore[i].key){
                continue
            }
            let activated = true
            let pos = ''
            let inject:{
                operation:'append'|'prepend'|'replace',
                location:string,
                param:string
                lore:boolean
            } = null
            let depth = 0
            let scanDepth = loreDepth
            let order = fullLore[i].insertorder
            let priority = fullLore[i].insertorder
            let forceState:string = 'none'
            let role:'system'|'user'|'assistant' = 'system'
            let searchQueries:{
                keys:string[],
                negative:boolean,
                all?:boolean
            }[] = []
            let fullWordMatching = fullWordMatchingSetting
            let dontSearchWhenRecursive = false
            let keepActivateAfterMatch = false
            let dontActivateAfterMatch = false
            
            if(fullLore[i].mode === 'child'){
                activated = false
                for(let j=0;j<i;j++){
                    if(fullLore[j].id === fullLore[i].id){
                        if(!activatedIndexes.has(j)){
                            fullLore[i].comment = fullLore[j].comment
                            fullLore[i].content = fullLore[j].content
                            fullLore[i].alwaysActive = true
                            activated = true
                        }
                        break
                    }
                }
            }
            let itemRecursive:'global'|true|false = 'global'
            const content = CCardLib.decorator.parse(fullLore[i].content, (name, arg) => {
                switch(name){
                    case 'end':{
                        pos = 'depth'
                        depth = 0
                        return
                    }
                    case 'activate_only_after':{
                        const int = parseInt(arg[0])
                        if(Number.isNaN(int)){
                            return false
                        }
                        if(chatLength < int){
                            activated = false
                        }
                        return
                    }
                    case 'activate_only_every': {
                        const int = parseInt(arg[0])
                        if(Number.isNaN(int)){
                            return false
                        }
                        if(chatLength % int !== 0){
                            activated = false
                        }
                        return
                    }
                    case 'keep_activate_after_match':{
                        const vara = getChatVarOf(chatObj, '__internal_ka_' + (fullLore[i].id ?? pickHashRand(5555,fullLore[i].content).toString()), char.defaultVariables)
                        if(vara === 'true'){
                            forceState = 'activate'
                        }
                        else{
                            keepActivateAfterMatch = true
                        }
                        return false
                    }
                    case 'dont_activate_after_match': {
                        const vara = getChatVarOf(chatObj, '__internal_da_' + (fullLore[i].id ?? pickHashRand(5555,fullLore[i].content).toString()), char.defaultVariables)
                        if(vara === 'true'){
                            forceState = 'deactivate'
                        }
                        else{
                            dontActivateAfterMatch = true
                        }
                        return false
                    }
                    case 'depth':
                    case 'reverse_depth':{
                        const int = parseInt(arg[0])
                        if(Number.isNaN(int)){
                            return false
                        }
                        depth = int
                        pos = name === 'depth' ? 'depth' : 'reverse_depth'
                        return
                    }
                    case 'instruct_depth':
                    case 'reverse_instruct_depth':
                    case 'instruct_scan_depth':{
                        //the instruct mode does not exists in risu
                        return false
                    }
                    case 'role':{
                        if(arg[0] === 'user' || arg[0] === 'assistant' || arg[0] === 'system'){
                            role = arg[0]
                            return
                        }
                        return false
                    }
                    case 'scan_depth':{
                        scanDepth = parseInt(arg[0])
                        return
                    }
                    case 'is_greeting':{
                        const int = parseInt(arg[0])
                        if(Number.isNaN(int)){
                            return false
                        }
                        if(((chatObj.fmIndex ?? -1) + 1) !== int){
                            activated = false
                        }
                        return
                    }
                    case 'position':{
                        if(arg[0].startsWith('pt_') || ["after_desc", "before_desc", "personality", "scenario"].includes(arg[0])){
                            pos = arg[0]
                            return
                        }
                        return false
                    }
                    case 'inject_lore':{
                        inject ??= {
                            operation: 'append',
                            location: '',
                            param: '',
                            lore: true
                        }
                        inject.location = arg.join(' ')
                        inject.lore = true
                        return
                    }
                    case 'inject_at':{
                        inject??= {
                            operation: 'append',
                            location: '',
                            param: '',
                            lore: false
                        }
                        inject.location = arg.join(' ')
                        inject.lore = false
                        return
                    }
                    case 'inject_replace':{
                        inject??= {
                            operation: 'replace',
                            location: '',
                            param: '',
                            lore: false
                        }
                        inject.operation = 'replace'
                        inject.param = arg.join(' ')
                        return
                    }
                    case 'inject_prepend':{
                        inject??= {
                            operation: 'prepend',
                            location: '',
                            param: '',
                            lore: false
                        }
                        inject.operation = 'prepend'
                        inject.param = arg.join(' ')
                        return
                    }
                    case 'ignore_on_max_context':{
                        priority = -1000
                        return
                    }
                    case 'additional_keys':{
                        searchQueries.push({
                            keys: arg,
                            negative: false
                        })
                        return
                    }
                    case 'exclude_keys':{
                        searchQueries.push({
                            keys: arg,
                            negative: true
                        })
                        return
                    }
                    case 'exclude_keys_all':{
                        searchQueries.push({
                            keys: arg,
                            negative: true,
                            all: true
                        })
                        return
                    }
                    case 'match_full_word':{
                        fullWordMatching = true
                        return
                    }
                    case 'match_partial_word':{
                        fullWordMatching = false
                        return
                    }
                    case 'is_user_icon':{
                        //TODO
                        return false
                    }
                    case 'activate':{
                        forceState = 'activate'
                        return
                    }
                    case 'dont_activate':{
                        forceState = 'deactivate'
                        return
                    }
                    case 'disable_ui_prompt':{
                        if(['post_history_instructions','system_prompt'].includes(arg[0])){
                            disabledUIPrompts.push(arg[0])
                            return
                        }
                        return false
                    }
                    case 'probability':{
                        if(Math.random() * 100 > parseInt(arg[0])){
                            activated = false
                        }
                        return
                    }
                    case 'priority':{
                        priority = parseInt(arg[0])
                        return
                    }
                    //We can already do it with search depth, but its more readable and performant this way
                    case 'unrecursive':{
                        itemRecursive = false
                        return
                    }
                    case 'recursive':{
                        itemRecursive = true
                        return
                    }
                    case 'no_recursive_search':{
                        dontSearchWhenRecursive = true
                        return
                    }
                    default:{
                        return false
                    }
                }
            })
            

            if(!activated || forceState !== 'none' || fullLore[i].alwaysActive){
                //if the lore is not activated or force activated, skip the search
            }
            else{
                searchQueries.push({
                    keys: fullLore[i].key.split(','),
                    negative: false
                })

                if(fullLore[i].secondkey && fullLore[i].selective){
                    searchQueries.push({
                        keys: fullLore[i].secondkey.split(','),
                        negative: false
                    })
                }
    
                for(const query of searchQueries){
                    const result = searchMatch(currentChat, {
                        keys: query.keys,
                        searchDepth: scanDepth,
                        regex: fullLore[i].useRegex,
                        fullWordMatching: fullWordMatching,
                        all: query.all,
                        dontSearchWhenRecursive: dontSearchWhenRecursive
                    })
                    if(query.negative){
                        if(result){
                            activated = false
                            break
                        }
                    }
                    else{
                        if(!result){
                            activated = false
                            break
                        }
                    }
                }
            }

            if(forceState === 'activate'){
                activated = true
            }
            else if(forceState === 'deactivate'){
                activated = false
            }

            if(activated){
                actives.push({
                    depth: depth,
                    pos: pos,
                    prompt: content,
                    role: role,
                    order: order,
                    // Count tokens against the CBS-evaluated text (e.g. {{#if}}, {{getglobalvar}})
                    // so cutoff reflects what actually reaches the context, not the unevaluated source.
                    // runVar is left false (matching the output path in index.svelte.ts), so this
                    // evaluation has no side effects like setvar.
                    tokens: await tokenize(risuChatParser(content, {chara: char, chat: chatObj, toggleSnapshot: target?.toggleSnapshot})),
                    priority: priority,
                    source: fullLore[i].comment || `lorebook ${i}`,
                    inject: inject ?? null
                })
                activatedIndexes.add(i)

                if(keepActivateAfterMatch){
                    setChatVarOf(chatObj, '__internal_ka_' + (fullLore[i].id ?? pickHashRand(5555,fullLore[i].content).toString()), 'true')
                }
                if(dontActivateAfterMatch){
                    setChatVarOf(chatObj, '__internal_da_' + (fullLore[i].id ?? pickHashRand(5555,fullLore[i].content).toString()), 'true')
                }


                let recursive = recursiveScanning
                if(itemRecursive !== 'global'){
                    recursive = itemRecursive
                }

                if(recursive){
                    matching = true
                    const recSource = fullLore[i].comment || `lorebook ${i}`
                    recursivePrompt.push({
                        prompt: content,
                        data: content,
                        source: recSource,
                    })
                    normalizedRecursive.push(buildNormalizedRecursiveEntry(recSource, content))
                }
            }
        }
    }

    const activesSorted = actives.sort((a,b) => {
        return b.priority - a.priority
    })

    let usedTokens = 0

    const activesFiltered = activesSorted.filter((act) => {
        if(usedTokens + act.tokens <= loreToken){
            usedTokens += act.tokens
            return true
        }
        return false
    })

    let activesResorted = activesFiltered.sort((a,b) => {
        return b.order - a.order
    })


    const loreinjectionLores = activesResorted.filter((act) => {
        return act?.inject?.lore
    })

    activesResorted = activesResorted.filter((act) => {
        return !act?.inject?.lore
    })

    //I know this will make token count wrong, but performance is more important here

    console.log('loreinjectionLores', loreinjectionLores)
    for(const lore of loreinjectionLores){
        const foundLoreIndex = activesResorted.findIndex((l) => {
            return l.source === lore.inject.location
        })
        if(foundLoreIndex !== -1){
            const foundLore = activesResorted[foundLoreIndex]
            switch(lore.inject.operation){
                case 'append':{
                    foundLore.prompt += ' ' + lore.prompt
                    break
                }
                case 'prepend':{
                    foundLore.prompt = lore.prompt + ' ' + foundLore.prompt
                    break
                }
                case 'replace':{
                    foundLore.prompt = foundLore.prompt.replace(lore.inject.param, lore.prompt)
                    break
                }
            }
        }
    }

    return {
        actives: activesResorted.reverse(),
        matchLog: matchLog,
    }

}

export async function importLoreBook(mode:'global'|'local'|'sglobal'){
    const selectedID = get(selectedCharID)
    // Capture the import target as object references before the file dialog
    // opens. The dialog can stay open indefinitely while the user switches
    // character/chat/page, so the target is re-validated by identity after the
    // await instead of trusting indexes captured beforehand. ($state proxies
    // are cached per object, so identity comparisons against re-reads hold.)
    const character = mode === 'sglobal' ? null : DBState.db.characters[selectedID]
    const chat = mode === 'local' ? character?.chats[character.chatPage] : null
    const globalPage = mode === 'sglobal' ? DBState.db.loreBook[DBState.db.loreBookPage] : null

    if(mode === 'sglobal' ? !globalPage : !character){
        return
    }
    if(mode === 'local' && !chat){
        return
    }

    const lorebook = (await selectSingleFile(['json', 'lorebook']))?.data
    if(!lorebook){
        return
    }

    try {
        const targetStillExists =
            mode === 'sglobal' ? DBState.db.loreBook.includes(globalPage) :
            mode === 'global' ? DBState.db.characters.includes(character) :
            DBState.db.characters.includes(character) && character.chats.includes(chat)
        if(!targetStillExists){
            alertError('The import target was removed while the file dialog was open. Please try again.')
            return
        }
        const lore =
            mode === 'sglobal' ? globalPage.data :
            mode === 'global' ? character.globalLore :
            (chat.localLore ??= [])

        const importedlore = JSON.parse(Buffer.from(lorebook).toString('utf-8'))
        if(importedlore.type === 'risu' && importedlore.data){
            const datas:loreBook[] = importedlore.data
            for(const data of datas){
                lore.push(data)
            }
        }
        else if(importedlore.entries){
            const entries:{[key:string]:CCLorebook} = importedlore.entries
            lore.push(...convertExternalLorebook(entries))
        }
    } catch (error) {
        alertError(error)
    }
}

export interface CCLorebook{
    key:string[]
    comment:string
    content:string
    order:number
    constant:boolean,
    name:string,
    keywords:string[],
    priority:number
    entry:string
    secondary_keys:string[]
    selective:boolean
    forceActivation:boolean
    keys:string[]
    displayName:string
    text:string
    contextConfig?: {
        budgetPriority:number
        prefix:string
        suffix:string
    }
}

export function convertExternalLorebook(entries:{[key:string]:CCLorebook}){
    let lore:loreBook[] = []
    for(const key in entries){
        const currentLore = entries[key]
        lore.push({
            key: currentLore.key ? currentLore.key.join(', ') :
                currentLore.keys ? currentLore.keys.join(', ') :
                currentLore.keywords ? currentLore.keywords.join(', ') : '',
            insertorder: currentLore.order ?? currentLore.priority ?? currentLore?.contextConfig?.budgetPriority ?? 0,
            comment: currentLore.comment || currentLore.name || currentLore.displayName || '',
            content: currentLore.content || currentLore.entry || currentLore.text || '',
            mode: "normal",
            alwaysActive: currentLore.constant ?? currentLore.forceActivation ?? false,
            secondkey: currentLore.secondary_keys ? currentLore.secondary_keys.join(', ') : "",
            selective: currentLore.selective ?? false
        })
    }
    return lore
}

export async function exportLoreBook(mode:'global'|'local'|'sglobal'){
    try {
        const selectedID = get(selectedCharID)
        // sglobal reads the global lorebook page — it must not touch
        // characters[selectedID] (selectedID can be -1, and chats[-1] crashes).
        const lore =
            mode === 'sglobal' ? DBState.db.loreBook[DBState.db.loreBookPage].data :
            mode === 'global' ? DBState.db.characters[selectedID].globalLore :
            DBState.db.characters[selectedID].chats[DBState.db.characters[selectedID].chatPage].localLore
        const stringl = Buffer.from(JSON.stringify({
            type: 'risu',
            ver: 1,
            data: lore
        }), 'utf-8')

        await downloadFile(`lorebook_export.json`, stringl)

        notifySuccess(language.successExport)
    } catch (error) {
        alertError(error)
    }
}
