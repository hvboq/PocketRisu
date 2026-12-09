import { acquireCharacterMaintenance, releaseCharacterMaintenance, isCharacterInMaintenance, notifyDatabaseRebased } from './process/generationState'
import { forgetCharacter } from './status/replyActivity'
import { forgetCharacterConflicts } from './status/chatSyncConflict'
import { forgetCharacterDrafts } from 'src/lib/ChatScreens/composerDraft.svelte'
import { resolveChatTarget, type ChatTarget } from './process/sendTarget'
import { get, writable } from "svelte/store";
import { saveImage, setDatabase, type character, type Chat, defaultSdDataFunc, type loreBook, getDatabase, getCharacterByIndex, setCharacterByIndex, getCurrentChat, loadTogglesFromChat, normalizeChat, newChatModelDefaults } from "./storage/database.svelte";
import { ensureChatHydrated, fetchChatFromServer } from "./storage/chatStorage";
import { preserveChatStubMetadata } from "./storage/chatBodyDigest";
import { alertAddCharacter, alertConfirm, alertError, alertSelect, alertStore, alertWait, notifySuccess, notifyInfo, notifyError, notifyWarning } from "./alert";
import { archiveCharacter, findArchivedStub } from "./characterArchive";
import { claimLoadingOverlay, chatDeselected, alertStore as activeAlert } from "./stores.svelte";
import { language } from "../lang";
import { checkNullish, findCharacterbyId, findCharacterIndexbyId, getUserName, selectMultipleFile, selectSingleFile } from "./util";
import { v4 as uuidv4, v4 } from 'uuid';
import { getImageType } from "./media";
import { MobileGUIStack, OpenRealmStore, selectedCharID } from "./stores.svelte";
import { AppendableBuffer, changeChatTo, checkCharOrder, downloadFile, flushSaves, getFileSrc, requestImmediateSave, requiresFullEncoderReload, trackCharacterForSave } from "./globalApi.svelte";
import { isNodeServer } from "./platform";
import { updateInlayScreen } from "./process/inlayScreen";
import { parseMarkdownSafe } from "./parser/parser.svelte";
import { translateHTML } from "./translator/translator";
import { importCharacter } from "./characterCards";
import { importCharacterPackage } from "./characterPackage";
import { protonImportDialogOpen } from "./proton/protonImport";
import { PngChunk } from "./pngChunk";

export function createNewCharacter() {
    let db = getDatabase()
    db.characters.push(createBlankChar())
    checkCharOrder()
    return db.characters.length - 1
}

export async function getCharImage(loc:string, type:'plain'|'css'|'contain'|'lgcss') {
    const db = getDatabase()
    
    // Return placeholder when hideAllImages is enabled
    if(db.hideAllImages){
        if(type === 'plain'){
            return '/none.webp'
        }
        return ''  // For CSS types, return empty to show default ? icon
    }
    
    if(!loc || loc === ''){
        if(type ==='css'){
            return ''
        }
        return null
    }
    const filesrc = await getFileSrc(loc)
    if(type === 'plain'){
        return filesrc
    }
    else if(type ==='css'){
        return `background: url("${filesrc}");background-size: cover;`
    }
    else if(type === 'lgcss'){
        return `background: url("${filesrc}");background-size: cover;height: 10.66rem;`

    }

    else{
        return `background: url("${filesrc}");background-size: contain;background-repeat: no-repeat;background-position: center;`
    }
}

export async function selectCharImg(charIndex:number) {
    const selected = await selectSingleFile(['png', 'webp', 'gif', 'jpg', 'jpeg'])
    if(!selected){
        return
    }
    const img = selected.data
    let db = getDatabase()

    const type = getImageType(img)

    try {
        if(type === 'PNG'){
            const gen = PngChunk.readGenerator(img)
            const allowedChunk = [
                'parameters', 'Comment', 'Title', 'Description', 'Author', 'Software', 'Source', 'Disclaimer', 'Warning', 'Copyright',
            ]
            for await (const chunk of gen){
                if(chunk instanceof AppendableBuffer){
                    continue
                }
                if(!chunk){
                    continue
                }
                if(chunk.value.length > 20_000){
                    continue
                }
                if(allowedChunk.includes(chunk.key)){
                    console.log(chunk.key, chunk.value)
                    db.characters[charIndex].extentions ??= {}
                    db.characters[charIndex].extentions.pngExif ??= {}
                    db.characters[charIndex].extentions.pngExif[chunk.key] = chunk.value
                }
            }
            console.log(db.characters[charIndex].extentions)
        }   
    } catch (error) {
        console.error(error)
    }



    const imgp = await saveImage(img)
    dumpCharImage(charIndex)
    db.characters[charIndex].image = imgp
}

export function dumpCharImage(charIndex:number) {
    let db = getDatabase()
    const char = db.characters[charIndex] as character
    if(!char.image || char.image === ''){
        return
    }
    char.ccAssets ??= []
    char.ccAssets.push({
        type: 'icon',
        name: 'iconx',
        uri: char.image,
        ext: 'png'
    })
    char.image = ''
    db.characters[charIndex] = char
}

export function changeCharImage(charIndex:number,changeIndex:number) {
    let db = getDatabase()
    const char = db.characters[charIndex] as character
    const image = char.ccAssets[changeIndex].uri
    char.ccAssets.splice(changeIndex, 1)
    dumpCharImage(charIndex)
    char.image = image
    db.characters[charIndex] = char
}


export const addingEmotion = writable(false)

export async function addCharEmotion(charId:number) {
    addingEmotion.set(true)
    const selected = await selectMultipleFile(['png', 'webp', 'gif'])
    if(!selected){
        addingEmotion.set(false)
        return
    }
    let db = getDatabase()
    for(const f of selected){
        const img = f.data
        const imgp = await saveImage(img)
        const name = f.name.replace('.png','').replace('.webp','')
        let dbChar = db.characters[charId]
        dbChar.emotionImages.push([name,imgp])
        db.characters[charId] = dbChar
    }
    addingEmotion.set(false)
}

export function rmCharEmotion(charId:number, emotionId:number) {
    let db = getDatabase()
    let dbChar = db.characters[charId]
    dbChar.emotionImages.splice(emotionId, 1)
    db.characters[charId] = dbChar
}


function escapeHtmlText(text: string): string {
    return text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
}

export async function exportChat(page:number, explicitTarget?: Partial<ChatTarget>){
    try {
        const startDb = getDatabase()
        const startCharIdx = get(selectedCharID)
        const startChar = startDb.characters[startCharIdx]
        const startLoc = explicitTarget?.chaId && explicitTarget?.chatId
            ? resolveChatTarget(explicitTarget, startDb)
            : (startChar?.chats?.[page]
                ? { char: startChar, chat: startChar.chats[page], charIdx: startCharIdx, chatIdx: page }
                : null)
        if (!startLoc) return
        if (!startLoc.chat._placeholder) startLoc.chat.id ??= v4()
        if (!startLoc.char.chaId || !startLoc.chat.id) return
        const target: ChatTarget = {
            chaId: startLoc.char.chaId,
            chatId: startLoc.chat.id,
        }

        const mode = await alertSelect(['Export as JSON', "Export as TXT", "Export as HTML File", "Export as HTML Embed"])
        const doTranslate = (mode === '2' || mode === '3') ? (await alertSelect([language.translateContent, language.doNotTranslate])) === '0' : false
        const anonymous = (mode === '2' || mode === '3') ? ((await alertSelect([language.includePersonaName, language.hidePersonaName])) === '1') : false
        let loc = resolveChatTarget(target, getDatabase())
        if (!loc) return
        // Ensure chat is hydrated before export
        if(loc.chat._placeholder){
            await ensureChatHydrated(loc.char.chats, loc.chatIdx, loc.char.chaId)
            loc = resolveChatTarget(target, getDatabase())
        }
        if(!loc || loc.chat._placeholder){
            alertError('Failed to load chat data. Export aborted.')
            return
        }
        const { char, chat } = loc
        const greeting = char.alternateGreetings?.[chat.fmIndex ?? -1] ?? char.firstMessage
        const date = new Date().toJSON();
        const htmlChatParse = async (v:string) => {
            v = parseMarkdownSafe(v)

            if(doTranslate){
                v = await translateHTML(v, false, '', -1, false, { char, chat })
            }

            if(anonymous){
                //case insensitive match, replace all
                const excapedName = char.name.replace(/[-\/\\^$*+\?\.()|[\]{}]/g, '\\$&')

                v = v.replace(new RegExp(`${excapedName}`, 'gi'), '×××')
            }

            return v
        }

        if(mode === '0'){
            let folders = []
            if(chat.folderId) {
                folders = char.chatFolders?.filter(f => f.id === chat.folderId)
            }
            const stringl = Buffer.from(JSON.stringify({
                type: 'risuChat',
                ver: 2,
                data: chat,
                folders: folders
            }), 'utf-8')
    
            await downloadFile(`${char.name}_${date}_chat`.replace(/[<>:"/\\|?*\.\,]/g, "") + '.json', stringl)
    
        }
        else if(mode === '2'){

            let chatContentHTML = ''

            let i = 0
            for(const v of chat.message){
                alertWait(`Translating... ${i++}/${chat.message.length}`)
                const name = v.saying ? findCharacterbyId(v.saying).name : v.role === 'char' ? char.name : anonymous ? '×××' : getUserName(chat)
                chatContentHTML += `<div class="chat">
                    <h2>${escapeHtmlText(name)}</h2>
                    <div>${await htmlChatParse(v.data)}</div>
                </div>`
            }

            const doc = `
                <!DOCTYPE html>
                <html>
                    <head>
                        <title>${escapeHtmlText(char.name)} Chat</title>
                        <style>
                            body{
                                font-family: Arial, sans-serif;
                                display: flex;
                                justify-content: center;
                            }
                            .container{
                                max-width: 800px;
                                padding: 1rem;
                                border-radius: 10px;
                                display: flex;
                                flex-direction: column;
                                gap: 1rem;
                            }
                            .chat{
                                background: #f0f0f0;
                                padding: 1rem;
                                border-radius: 10px;
                                display: flex;
                                flex-direction: column;
                            }
                            .idat{
                                display: none;
                            }
                            h2{
                                margin: 0;
                            }
                            .chat div{
                                margin-top: 0.5rem;
                                break-word: break-all;
                            }
                        </style>
                    </head>
                    <body>
                        <div class="container">
                            <div class="chat">
                                <h2>${escapeHtmlText(char.name)}</h2>
                                <div>${await htmlChatParse(greeting)}</div>
                            </div>
                            ${chatContentHTML}
                        </div>
                        <div class="idat">${
                            escapeHtmlText(JSON.stringify(chat))
                        }</div>
                    </body>
            `


            await downloadFile(`${char.name}_${date}_chat`.replace(/[<>:"/\\|?*\.\,]/g, "") + '.html', Buffer.from(doc, 'utf-8'))
        }
        else if(mode === '3'){
            //create a html table
            let chatContentHTML = ''

            let i = 0
            for(const v of chat.message){
                alertWait(`Translating... ${i++}/${chat.message.length}`)
                const name = v.saying ? findCharacterbyId(v.saying).name : v.role === 'char' ? char.name : anonymous ? '×××' : getUserName(chat)
                chatContentHTML += `<tr>
                    <td>${escapeHtmlText(name)}</td>
                    <td>${await htmlChatParse(v.data)}</td>
                </tr>`
            }

            const template = `
                <table>
                    <tr>
                        <th>Character</th>
                        <th>Message</th>
                    </tr>
                    <tr>
                        <td>${escapeHtmlText(char.name)}</td>
                        <td>${await htmlChatParse(greeting)}</td>
                    </tr>
                    ${chatContentHTML}
                </table>
                <p>Chat from PocketRisu</p>
            `

            //copy to clipboard

            const item = new ClipboardItem({
                'text/html': new Blob([template], { type: 'text/html' }),
                'text/plain': new Blob([template], { type: 'text/plain' })
            })
            await navigator.clipboard.write([item])

            notifyInfo(language.clipboardSuccess)
            return

        }
        else{
            
            let stringl = chat.message.map((v) => {
                if(v.saying){
                    return `--${findCharacterbyId(v.saying).name}\n${v.data}`
                }
                else{
                    return `--${v.role === 'char' ? char.name : getUserName(chat)}\n${v.data}`
                }
            }).join('\n\n')

            stringl = `--${char.name}\n${greeting}\n\n` + stringl

            await downloadFile(`${char.name}_${date}_chat`.replace(/[<>:"/\\|?*\.\,]/g, "") + '.txt', Buffer.from(stringl, 'utf-8'))

        }
        notifySuccess(language.successExport)
    } catch (error) {
        alertError(error)
    }
}

export async function importChat(){
    try {
        const targetCharId = getDatabase().characters[get(selectedCharID)]?.chaId
        if (!targetCharId) {
            alertError('Character not found')
            return
        }

        const extensions = ['json', 'jsonl', 'html']
        const dat = await selectSingleFile(extensions)
        if (!dat) return

        const extension = dat.name.split('.').pop()?.toLowerCase()
        if (!extension || !extensions.includes(extension)) {
            notifyError(`${language.unsupportedFileType} (.${extensions.join(', .')})`)
            return
        }

        const target = getDatabase().characters.find(character => character.chaId === targetCharId)
        if (!target) {
            alertError('Character not found')
            return
        }

        const isTargetVisible = () => getDatabase().characters[get(selectedCharID)]?.chaId === targetCharId
        const finishImport = async () => {
            trackCharacterForSave(targetCharId)
            if (await flushSaves({ persistOnDisk: isNodeServer })) {
                notifySuccess(language.successImport)
            } else {
                notifyWarning(language.chatImportSaveUnconfirmed)
            }
        }

        if(extension === 'jsonl'){
            const lines = Buffer.from(dat.data).toString('utf-8').split('\n')
            let newChat:Chat = {
                message: [],
                note: "",
                name: "Imported Chat",
                localLore: [],
                fmIndex: -1,
                id: v4(),
                ...newChatModelDefaults()
            }

            const userName = getUserName(newChat)

            for (const line of lines) {
                const text = line.trim()
                if (!text) continue

                const row: { mes?: unknown, is_user?: unknown } | null = JSON.parse(text)
                if (!row || typeof row !== 'object' || Array.isArray(row)) {
                    alertError(language.errors.noData)
                    return
                }
                if (row.mes == null || row.mes === '') continue
                if (typeof row.mes !== 'string') {
                    alertError(language.errors.noData)
                    return
                }

                newChat.message.push({
                    role: row.is_user ? 'user' : 'char',
                    data: formatTavernChat(row.mes, target.name, userName),
                })
            }

            if(newChat.message.length === 0){
                alertError(language.errors.noData)
                return
            }

            if(!target.chatFolders?.some(folder => folder.id === newChat.folderId)) {
                newChat.folderId = null
            }

            target.chats.unshift(newChat)
            if (isTargetVisible()) {
                changeChatTo(0)
            } else {
                target.chatPage = 0
            }
            await finishImport()
        }
        else if(extension === 'json'){
            const json = JSON.parse(Buffer.from(dat.data).toString('utf-8'))
            if((json.type === 'risuAllChats' || json.type === 'risuChat') && json.ver === 2){
                const folders = json.folders || []
                const chats = Array.isArray(json.data) ? json.data : [json.data]
                let folderIdMap = {}
                folders.forEach(folder => {
                    if(target.chatFolders?.some(f => f.id === folder.id)){
                        const newId = uuidv4()
                        folderIdMap[folder.id] = newId
                        folder.id = newId
                    } else {
                        folderIdMap[folder.id] = folder.id
                    }
                })
                if(target.chatFolders === undefined){
                    target.chatFolders = []
                }
                target.chatFolders.push(...folders)
                chats.forEach(chat => {
                    if(chat.folderId && folderIdMap[chat.folderId]){
                        chat.folderId = folderIdMap[chat.folderId]
                    }
                    chat.id = v4()
                })
                target.chats.unshift(...chats.map(c => normalizeChat(c)))
                await finishImport()
                return
            }
            if(json.type === 'risuAllChats' && json.ver === 1){
                const chats = json.data
                if(Array.isArray(chats) && chats.length > 0){
                    target.chats.unshift(...(chats.map((v) => {
                        // Always a fresh id, like the other chat imports: the
                        // export's ids still belong to the chats it came from,
                        // and a duplicate makes two chats share one body.
                        v.id = uuidv4()
                        if(!v.localLore){
                            v.localLore = []
                        }
                        v.fmIndex ??= -1
                        return normalizeChat(v)
                    })))
                    await finishImport()
                    return
                } else {
                    alertError(language.errors.noData)
                    return
                }
            }
            if(json.type === 'risuChat' && json.ver === 1){
                const das:Chat = json.data
                if(!(checkNullish(das.message) || checkNullish(das.note) || checkNullish(das.name) || checkNullish(das.localLore))){
                    das.fmIndex ??= -1
                    das.id = v4()
                    target.chats.unshift(normalizeChat(das))
                    await finishImport()
                    return
                }
                else{
                    alertError(language.errors.noData)
                    return   
                }
            }
            else{
                alertError(language.errors.noData)
                return
            }
        }
        else if(extension === 'html'){
            const doc = new DOMParser().parseFromString(Buffer.from(dat.data).toString('utf-8'), 'text/html')
            const embedded = doc.querySelector('.idat')?.textContent
            const chat: Chat | null = embedded ? JSON.parse(embedded) : null
            if (!chat || !Array.isArray(chat.message) || !Array.isArray(chat.localLore)
                || typeof chat.name !== 'string' || typeof chat.note !== 'string'
                || chat.message.some(message => typeof message?.data !== 'string')) {
                alertError(language.errors.noData)
                return
            }
            // Fresh id: the exported one still belongs to the original chat.
            chat.id = v4()
            target.chats.unshift(normalizeChat(chat))
            await finishImport()
        }
    } catch (error) {
        alertError(error)
    }
}

export async function exportAllChats() {
    try {
        const char = getCharacterByIndex(get(selectedCharID), { snapshot: true })
        if (!char) {
            alertError('Character not found')
            return
        }
        const date = new Date().toISOString().replace(/[:.]/g, "-")

        for (let i = 0; i < char.chats.length; i++) {
            const stub = char.chats[i]
            if (!stub?._placeholder) continue
            alertWait(`Loading chat data... (${i + 1}/${char.chats.length})`)
            const full = stub.id ? await fetchChatFromServer(char.chaId, i, stub.id) : null
            if (!full || full._placeholder) {
                alertError(`Failed to load chat data for "${stub.name}". Export aborted to prevent data loss.`)
                return
            }

            preserveChatStubMetadata(null, stub, full)
            full.isStreaming = false
            full.activeStreamingDisplayOptimizationMode = undefined
            char.chats[i] = full
        }

        const allChats = char.chats
        const allFolders = char.chatFolders
        const stringl = Buffer.from(JSON.stringify({
            type: 'risuAllChats',
            ver: 2,
            data: allChats,
            folders: allFolders
        }), 'utf-8')
        await downloadFile(`${char.name}_all_chats_${date}`.replace(/[<>:"/\\|?*.,]/g, "") + '.json', stringl)
        notifySuccess(language.successExport)
    } catch (error) {
        alertError(error)
    }
}

function formatTavernChat(chat: string, charName: string, userName: string) {
    return chat.replace(
        /(<[Uu]ser>|\{\{[Uu]ser\}\})|<[Cc]har(?:=[^<>\r\n]+)?>|\{\{[Cc]har(?:=[^{}\r\n]+)?\}\}/g,
        (_, userPlaceholder) => userPlaceholder ? userName : charName,
    )
}

export function characterFormatUpdate(indexOrCharacter:number|character, arg:{
    updateInteraction?:boolean,
} = {}){
    let cha = typeof(indexOrCharacter) === 'number' ? getCharacterByIndex(indexOrCharacter) : indexOrCharacter
    if(cha.chats.length === 0){
        cha.chats = [{
            message: [],
            note: '',
            name: 'Chat 1',
            localLore: [],
            ...newChatModelDefaults()
        }]
    }
    if(!cha.chats[cha.chatPage]){
        cha.chatPage = 0
    }
    if(!cha.chats[cha.chatPage].message){
        cha.chats[cha.chatPage].message = []
    }
    if(!cha.type){
        cha.type = 'character'
    }
    if(!cha.chaId){
        cha.chaId = uuidv4()
    }
    if(checkNullish(cha.sdData)){
        cha.sdData = defaultSdDataFunc()
    }
    if(checkNullish(cha.utilityBot)){
        cha.utilityBot = false
    }
    cha.triggerscript = cha.triggerscript ?? []
    cha.alternateGreetings = cha.alternateGreetings ?? []
    cha.exampleMessage = cha.exampleMessage ?? ''
    cha.creatorNotes = cha.creatorNotes ?? ''
    cha.systemPrompt = cha.systemPrompt ?? ''
    cha.tags = cha.tags ?? []
    cha.creator = cha.creator ?? ''
    cha.characterVersion = cha.characterVersion ?? ''
    cha.personality = cha.personality ?? ''
    cha.scenario = cha.scenario ?? ''
    cha.firstMsgIndex = cha.firstMsgIndex ?? -1
    cha.additionalData = cha.additionalData ?? {
        tag: [],
        creator: '',
        character_version: ''
    }
    cha.voicevoxConfig = cha.voicevoxConfig ?? {
        SPEED_SCALE: 1,
        PITCH_SCALE: 0,
        INTONATION_SCALE: 1,
        VOLUME_SCALE: 1
    }
    if(cha.postHistoryInstructions){
        cha.chats[cha.chatPage].note += "\n" + cha.postHistoryInstructions
        cha.chats[cha.chatPage].note = cha.chats[cha.chatPage].note.trim()
        cha.postHistoryInstructions = null
    }
    cha.additionalText ??= ''
    cha.depth_prompt ??= {
        depth: 0,
        prompt: ''
    }
    cha.hfTTS ??= {
        model: '',
        language: 'en'
    }
    cha.backgroundHTML ??= ''
    cha.backgroundCSS ??= ''
    cha.creation_date ??= Date.now()
    cha.globalLore = updateLorebooks(cha.globalLore)
    if(!cha.newGenData){
        cha = updateInlayScreen(cha)
    }
    // Migrate legacy 'none' value to '' for UI dropdown compatibility
    // Using '' because it's falsy, so `if (ttsMode)` correctly detects enabled TTS
    if (cha.ttsMode === 'none') {
        cha.ttsMode = ''
    }
    cha.ttsMode ??= ''
    if(checkNullish(cha.customscript)){
        cha.customscript = []
    }
    cha.lastInteraction = Date.now()
    if(typeof(indexOrCharacter) === 'number'){
        setCharacterByIndex(indexOrCharacter, cha)
    }
    for(let i = 0; i < cha.chats.length; i++){
        const chat = cha.chats[i]
        chat.fmIndex ??= cha.firstMsgIndex ?? -1
        if(!chat.id){
            chat.id = uuidv4()
        }
        if(!chat.localLore){
            chat.localLore = []
        }
    }
    return cha
}

export function updateLorebooks(book:loreBook[]){
    return book.map((v) => {
        v.bookVersion ??= 1
        if(v.bookVersion >= 2){
            return v
        }
        if(v.activationPercent){
            const perc = v.activationPercent
            v.activationPercent = null

            v.content = `@@probability ${perc}\n${v.content}`
        }
        v.content = v.content.replace(/@@@?end/g, '@@depth 0').replace(/\<(char|bot)\>/g, '{{char}}').replace(/\<(user)\>/g, '{{user}}')
        v.bookVersion = 2
        return v
    })

}

// SYNC: server/node/server.cjs promoteFailedColdStorageStub() mirrors these defaults.
export function createBlankChar():character{
    return {
        name: '',
        firstMessage: '',
        desc: '',
        notes: '',
        chats: [{
            message: [],
            note: '',
            name: 'Chat 1',
            localLore: [],
            // An id from the start: the save path uploads only chats that have one.
            id: v4(),
            ...newChatModelDefaults()
        }],
        chatFolders: [],
        chatPage: 0,
        emotionImages: [],
        bias: [],
        viewScreen: 'none',
        globalLore: [],
        chaId: uuidv4(),
        type: 'character',
        sdData: defaultSdDataFunc(),
        utilityBot: false,
        customscript: [],
        exampleMessage: '',
        creatorNotes:'',
        systemPrompt:'',
        postHistoryInstructions:'',
        alternateGreetings:[],
        tags:[],
        creator:"",
        characterVersion: '',
        personality:"",
        scenario:"",
        firstMsgIndex: -1,
        replaceGlobalNote: "",
        triggerscript: [{
            comment: "",
            type: "manual",
            conditions: [],
            effect: [{
                type: "v2Header",
                code: "",
                indent: 0
            }]
        }, {
            comment: "New Event",
            type: 'manual',
            conditions: [],
            effect: []
        }],
        additionalText: ''
    }
}


let navigationToken = 0

export function getChatNavigationToken() {
    return navigationToken
}

export function deselectCharacter() {
    navigationToken++
    try {
        localStorage.removeItem('risu-last-active-character')
    } catch {
        // Best effort only.
    }
    selectedCharID.set(-1)
}

export async function removeChar(identifier:string|number,name:string, type:'normal'|'permanent'|'permanentForce' = 'normal', arg:{ skipConfirm?: boolean } = {}){
    const db = getDatabase()
    const chaId = typeof identifier === 'number' ? db.characters[identifier]?.chaId : identifier
    if (!chaId) return
    // skipConfirm: bulk callers (character manager) confirm once for the whole set.
    // Moving to the trash is reversible, so it asks once; permanent deletion asks twice.
    if(type !== 'permanentForce' && !arg.skipConfirm){
        const conf = await alertConfirm((type === 'normal' ? language.moveToTrashConfirm : language.removeConfirm) + name)
        if(!conf){
            return
        }
        if(type === 'permanent'){
            const conf2 = await alertConfirm(language.removeConfirm2 + name)
            if(!conf2){
                return
            }
        }
    }
    const chars = getDatabase().characters
    const index = chars.findIndex(c => c?.chaId === chaId)
    if (index < 0) return
    if(type === 'normal'){
        // Trash = deactivate + marker: the character leaves memory and the
        // database blob like any deactivation (src/ts/characterArchive.ts).
        // Bulk callers confirmed once already; they also get one summary instead of a toast per character.
        await archiveCharacter(index, { skipConfirm: true, trash: true, silent: arg.skipConfirm })
        return
    }
    if (!acquireCharacterMaintenance(chaId, chars[index].chats.map(c => c.id))) {
        alertError('This character is busy.')
        return
    }
    try {
        const selected = chars[get(selectedCharID)]?.chaId
        chars.splice(index, 1)
        if (selected === chaId) deselectCharacter()
        else if (selected) selectedCharID.set(chars.findIndex(c => c?.chaId === selected))
        forgetCharacter(chaId)
        forgetCharacterConflicts(chaId)
        checkCharOrder()
        requiresFullEncoderReload.state = true
        notifyDatabaseRebased()
        if (await flushSaves({ persistOnDisk: isNodeServer }) &&
            !getDatabase().characters.some(c => c?.chaId === chaId) &&
            !findArchivedStub(chaId)) {
            forgetCharacterDrafts(chaId)
        }
    } finally {
        releaseCharacterMaintenance(chaId)
    }
}

export async function addCharacter(arg:{
    reseter?:()=>any,
} = {}){
    MobileGUIStack.set(100)
    const reseter = arg.reseter ?? (() => {})
    const r = await alertAddCharacter()
    if(r === 'importFromRealm'){
        deselectCharacter()
        OpenRealmStore.set(true)
        MobileGUIStack.set(0)
        return
    }
    if(r === 'importProton'){
        protonImportDialogOpen.set(true)
        MobileGUIStack.set(1)
        return
    }
    reseter();
    switch(r){
        case 'createfromScratch':
            createNewCharacter()
            break
        case 'importCharacter':
            await importCharacter()
            break
        case 'importPackage':
            await importCharacterPackage()
            break
        default:
            MobileGUIStack.set(1)
            return
    }
    let db = getDatabase()
    if(db.characters[db.characters.length-1]){
        changeChar(db.characters.length-1)
    }
    MobileGUIStack.set(1)
}

type NavigationResult = 'shown' | 'missing' | 'loadFailed' | 'superseded' | 'blocked'

export async function openChatTarget(target: ChatTarget): Promise<NavigationResult> {
    if (get(activeAlert).type !== 'none') return 'blocked'
    const loc = resolveChatTarget(target)
    if (!loc) { navigationToken++; return 'missing' }
    return changeChar(loc.charIdx, { chatId: target.chatId })
}

export async function changeChar(index: number, arg: { reseter?: () => any, chatId?: string } = {}): Promise<NavigationResult> {
    const token = ++navigationToken
    const char = getDatabase().characters[index]
    if (!char) return 'missing'
    if (isCharacterInMaintenance(char.chaId)) return 'blocked'
    if (arg.chatId !== undefined) {
        const page = char.chats.findIndex(c => c?.id === arg.chatId)
        if (page < 0) return 'missing'
        char.chatPage = page
    }
    arg.reseter?.()
    chatDeselected.set(false)
    if (arg.chatId === undefined || get(selectedCharID) !== index) characterFormatUpdate(index, { updateInteraction: true })
    selectedCharID.set(index)
    try { localStorage.setItem('risu-last-active-character', char.chaId) } catch { /* best effort */ }
    const chat = char.chats[char.chatPage]
    if (!chat) return 'missing'
    chat.id ??= uuidv4()
    const target = { chaId: char.chaId, chatId: chat.id }
    if (chat._placeholder) {
        const release = claimLoadingOverlay(language.loading ?? '', () => {
            if (token === navigationToken) {
                navigationToken++
                chatDeselected.set(true)
            }
            release()
        })
        try {
            await ensureChatHydrated(char.chats, char.chatPage, char.chaId)
        } catch (error) {
            console.error('[selectCharacter] hydration failed:', error)
        } finally { release() }
    }
    const live = resolveChatTarget(target)
    if (token !== navigationToken) return 'superseded'
    if (!live) return 'missing'
    if (get(selectedCharID) !== live.charIdx || live.char.chatPage !== live.chatIdx) return 'superseded'
    if (live.chat._placeholder) return 'loadFailed'
    loadTogglesFromChat(live.chat)
    return 'shown'
}
