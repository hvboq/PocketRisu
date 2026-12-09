import * as fflate from 'fflate'
import { v4 } from 'uuid'
import { alertConfirm, alertError, alertStore, alertWait, notifySuccess, notifyWarning } from './alert'
import { exportCharacterCard, importCharacterProcess } from './characterCards'
import { AppendableBuffer, LocalWriter, readImage, flushSaves, trackCharacterForSave, VirtualWriter } from './globalApi.svelte'
import { language } from 'src/lang'
import { type character, getDatabase, setDatabase, saveImage, normalizeChat } from './storage/database.svelte'
import type { Chat, Database, RisuPersona } from './storage/database.svelte'
import { fetchChatFromServer } from './storage/chatStorage'
import { selectSingleFile } from './util'
import { createBlankChar } from './characters'
import { CharXWriter } from './process/processzip'
import { checkCharOrder } from './globalApi.svelte'
import { getInlayAsset, setInlayAsset, getInlayInfosBatch, listInlayKeys, type InlayAsset } from './process/files/inlays'
import { getInlayMeta, type InlayAssetMeta } from './process/files/inlayMeta'
import { isNodeServer } from './platform'
import { PngChunk } from './pngChunk'
import { reencodeImage } from './process/files/inlays'

// ── Types ──

interface PackageManifest {
    type: 'risuCharacterPackage'
    version: 1
    createdAt: string
    character: {
        name: string
        file: string
        isEmpty?: boolean
    }
    chats?: {
        count: number
        file: string
    }
    personas?: {
        name: string
        originalId: string
        file: string
        icon?: string
        note?: string
        largePortrait?: boolean
    }[]
    inlays?: {
        count: number
        metaFile?: string
        files: string[]
    }
}

interface InlayMetaEntry {
    name: string
    ext: string
    type: string
    width?: number
    height?: number
    createdAt?: number
    updatedAt?: number
    charId?: string
    chatId?: string
}

// ── Helpers ──

const INLAY_REF_REGEX = /\{\{(?:inlay|inlayed|inlayeddata)::(.+?)\}\}/g

export function scanCharacterInlayIds(char: character): Set<string> {
    const ids = new Set<string>()
    if (!Array.isArray(char?.chats)) return ids
    for (const chat of char.chats) {
        if (!Array.isArray(chat?.message)) continue
        for (const msg of chat.message) {
            if (typeof msg?.data !== 'string') continue
            const regex = new RegExp(INLAY_REF_REGEX.source, 'g')
            let m: RegExpExecArray | null
            while ((m = regex.exec(msg.data)) !== null) {
                ids.add(m[1])
            }
        }
    }
    return ids
}

export function getCharacterBoundPersonas(char: character): { persona: typeof db.personas[0], id: string }[] {
    const db = getDatabase()
    const seenIds = new Set<string>()
    const result: { persona: typeof db.personas[0], id: string }[] = []
    if (!Array.isArray(char?.chats)) return result
    for (const chat of char.chats) {
        if (!chat.bindedPersona) continue
        if (seenIds.has(chat.bindedPersona)) continue
        seenIds.add(chat.bindedPersona)
        const persona = db.personas.find(p => p.id === chat.bindedPersona)
        if (persona) {
            result.push({ persona, id: chat.bindedPersona })
        }
    }
    return result
}

function sanitizeFilename(name: string): string {
    return name.replace(/[<>:"/\\|?*\x00-\x1F]/g, '_').replace(/[. ]+$/, '') || 'unnamed'
}

async function buildPersonaPng(persona: { name: string, personaPrompt: string, icon: string, note?: string }): Promise<Uint8Array> {
    let img: Uint8Array
    if (!persona.icon) {
        const canvas = document.createElement('canvas')
        canvas.width = 256
        canvas.height = 256
        const ctx = canvas.getContext('2d')
        if (ctx) {
            ctx.fillStyle = 'rgb(100, 116, 139)'
            ctx.fillRect(0, 0, 256, 256)
        }
        const dataUrl = canvas.toDataURL('image/png')
        const base64 = dataUrl.split(',')[1]
        img = new Uint8Array(Buffer.from(base64, 'base64'))
    } else {
        img = await readImage(persona.icon)
    }

    const card = {
        name: persona.name,
        personaPrompt: persona.personaPrompt,
        note: persona.note,
    }

    img = (await PngChunk.write(await reencodeImage(img), {
        "persona": Buffer.from(JSON.stringify(card)).toString('base64')
    })) as Uint8Array

    return img
}

function base64ToUint8Array(base64: string): Uint8Array {
    const raw = base64.includes(',') ? base64.split(',')[1] : base64
    return new Uint8Array(Buffer.from(raw, 'base64'))
}

// ── Shared import logic ──

async function parseAndValidatePackage(file: { name: string, data: Uint8Array }): Promise<{
    unzipped: fflate.Unzipped
    manifest: PackageManifest
    preparedChats: PreparedPackageChats | null
    preparedPersonas: PreparedPackagePersona[]
    preparedInlays: PreparedPackageInlays
} | null> {
    alertWait(language.characterPackageProgressReading)

    const unzipped = await new Promise<fflate.Unzipped>((resolve, reject) => {
        fflate.unzip(file.data, (err, data) => {
            if (err) reject(err)
            else resolve(data)
        })
    })

    const manifestBytes = unzipped['manifest.json']
    if (!manifestBytes) {
        alertError(language.characterPackageInvalidZip)
        return null
    }
    const manifest: PackageManifest = JSON.parse(new TextDecoder().decode(manifestBytes))
    if (manifest.type !== 'risuCharacterPackage' || manifest.version !== 1) {
        alertError(language.characterPackageInvalidZip)
        return null
    }

    return {
        unzipped,
        manifest,
        preparedChats: preparePackageChats(manifest, unzipped),
        preparedInlays: preparePackageInlays(manifest.inlays, unzipped),
        preparedPersonas: await preparePackagePersonas(manifest, unzipped),
    }
}

function buildImportSummary(manifest: PackageManifest): string {
    let summary = `${language.characterPackageImportSummary}\n\n`
    if (manifest.character.isEmpty) {
        summary += `• ${language.characterPackageCharacter}: (${language.characterPackageEmpty})\n`
    } else {
        summary += `• ${language.characterPackageCharacter}: ${manifest.character.name}\n`
    }
    if (manifest.chats) {
        summary += `• ${language.characterPackageChats}: ${manifest.chats.count}${language.characterPackageChatCount}\n`
    }
    if (manifest.personas && manifest.personas.length > 0) {
        summary += `• ${language.characterPackagePersona}: ${manifest.personas.map(p => p.name).join(', ')}\n`
    }
    if (manifest.inlays) {
        summary += `• ${language.characterPackageInlays}: ${manifest.inlays.count}${language.characterPackageInlayCount}\n`
    }
    return summary
}

type ProgressFn = (msg: string, subPct?: number) => void

type PreparedPackagePersona = {
    entry: NonNullable<PackageManifest['personas']>[number]
    pngBytes: Uint8Array
    card: { name: string, personaPrompt: string, note?: string }
}

async function preparePackagePersonas(manifest: PackageManifest, unzipped: fflate.Unzipped): Promise<PreparedPackagePersona[]> {
    if (!manifest.personas) return []
    const invalidPersona = new Error(language.characterPackageInvalidPersona)
    if (!Array.isArray(manifest.personas)) throw invalidPersona

    const prepared: PreparedPackagePersona[] = []
    for (const entry of manifest.personas) {
        if (typeof entry?.file !== 'string' || typeof entry.originalId !== 'string' || !entry.originalId) throw invalidPersona
        const pngBytes = unzipped[entry.file]
        if (!pngBytes) throw invalidPersona

        let card: PreparedPackagePersona['card'] | undefined
        try {
            for await (const chunk of PngChunk.readGenerator(pngBytes)) {
                if (chunk && !(chunk instanceof AppendableBuffer) && chunk.key === 'persona') {
                    card = JSON.parse(Buffer.from(chunk.value, 'base64').toString('utf-8'))
                    break
                }
            }
        } catch {
            throw invalidPersona
        }
        if (typeof card?.name !== 'string' || typeof card.personaPrompt !== 'string') throw invalidPersona
        prepared.push({ entry, pngBytes, card })
    }
    return prepared
}

async function commitPackageWithPersonas(
    prepared: PreparedPackagePersona[],
    progress: ProgressFn,
    commit: (db: Database, personaIds: ReadonlyMap<string, string>, newPersonas: RisuPersona[]) => Promise<void>
): Promise<void> {
    if (prepared.length > 0) progress(language.characterPackageProgressImportPersona)
    const savedIcons = new Map<PreparedPackagePersona, string>()

    // Image writes can yield to a database rebase. Apply the package only to the latest database.
    for (;;) {
        const db = getDatabase()
        const personaIds = new Map<string, string>()
        const newPersonas: RisuPersona[] = []
        const unsaved: PreparedPackagePersona[] = []
        for (const persona of prepared) {
            const { entry, card } = persona
            const existing = db.personas.find(p =>
                p.id === entry.originalId
                && p.name === card.name
                && p.personaPrompt === card.personaPrompt
                && (p.note ?? '') === (card.note ?? '')
                && (p.largePortrait ?? false) === (entry.largePortrait ?? false)
                && p.icon === (entry.icon ?? '')
            )
            if (existing) {
                personaIds.set(entry.originalId, entry.originalId)
                continue
            }

            const icon = savedIcons.get(persona)
            if (icon === undefined) {
                unsaved.push(persona)
                continue
            }

            const id = v4()
            newPersonas.push({
                name: card.name,
                icon,
                personaPrompt: card.personaPrompt,
                note: card.note,
                largePortrait: entry.largePortrait === true,
                id,
            })
            personaIds.set(entry.originalId, id)
        }

        if (unsaved.length === 0) {
            return commit(db, personaIds, newPersonas)
        }
        for (const persona of unsaved) {
            savedIcons.set(persona, await saveImage(await reencodeImage(persona.pngBytes)))
        }
    }
}

type PreparedPackageChats = {
    chats: Chat[]
    folders: character['chatFolders']
    chatIds: Map<string, string>
}

function preparePackageChats(manifest: PackageManifest, unzipped: fflate.Unzipped): PreparedPackageChats | null {
    if (!manifest.chats) return null
    const invalidChats = new Error(language.characterPackageInvalidChats)
    const chatsBytes = unzipped[manifest.chats.file]
    if (!chatsBytes) throw invalidChats

    let chatsJson
    try {
        chatsJson = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(chatsBytes))
    } catch {
        throw invalidChats
    }

    const chats: Chat[] = chatsJson?.data
    if (
        chatsJson?.type !== 'risuAllChats' || chatsJson.ver !== 2 ||
        !Array.isArray(chats) || chats.length !== manifest.chats.count ||
        chats.some(chat => !Array.isArray(chat?.message) || chat.message.some(message => typeof message?.data !== 'string'))
    ) {
        throw invalidChats
    }

    const chatIds = new Map<string, string>()
    for (const chat of chats) {
        const sourceId = chat.id
        chat.id = v4()
        if (sourceId) chatIds.set(sourceId, chat.id)
    }
    return { chats, chatIds, folders: Array.isArray(chatsJson.folders) ? chatsJson.folders : undefined }
}

function importChatsToCharacter(
    prepared: PreparedPackageChats | null,
    targetChar: character,
    personaIds: ReadonlyMap<string, string>,
    progress: ProgressFn,
    mode: 'replace' | 'append' = 'replace'
): void {
    if (!prepared) return

    progress(language.characterPackageProgressImportChats)
    const { chats: importedChats, folders: importedFolders } = prepared
    for (const chat of importedChats) {
        if (chat.bindedPersona) {
            chat.bindedPersona = personaIds.get(chat.bindedPersona) ?? chat.bindedPersona
        }
    }

    if (mode === 'append') {
        // Remap folder IDs that collide with existing ones
        if (importedFolders) {
            const existingFolders = targetChar.chatFolders ?? []
            const folderIdMap: Record<string, string> = {}
            for (const folder of importedFolders) {
                if (existingFolders.some(f => f.id === folder.id)) {
                    const newId = v4()
                    folderIdMap[folder.id] = newId
                    folder.id = newId
                } else {
                    folderIdMap[folder.id] = folder.id
                }
            }
            for (const chat of importedChats) {
                if (chat.folderId && folderIdMap[chat.folderId]) {
                    chat.folderId = folderIdMap[chat.folderId]
                }
            }
            targetChar.chatFolders = [...importedFolders, ...existingFolders]
        }
        const previousChatPage = targetChar.chatPage
        const nextChatPage = targetChar.chats[previousChatPage] ? previousChatPage + importedChats.length : 0
        targetChar.chats.unshift(...importedChats.map(chat => normalizeChat(chat)))
        targetChar.chatPage = nextChatPage
    } else {
        targetChar.chats = importedChats.map(chat => normalizeChat(chat))
        if (importedFolders) {
            targetChar.chatFolders = importedFolders
        }
        targetChar.chatPage = 0
    }
}

type PreparedPackageInlays = {
    files: { path: string, bytes: Uint8Array }[]
    metaMap: Record<string, InlayMetaEntry>
}

function preparePackageInlays(inlays: PackageManifest['inlays'], unzipped: fflate.Unzipped): PreparedPackageInlays {
    if (!inlays) return { files: [], metaMap: {} }
    const invalidInlays = new Error(language.characterPackageInvalidInlays)
    if (!Array.isArray(inlays.files) || inlays.files.length !== inlays.count) throw invalidInlays

    const files = inlays.files.map(path => {
        const bytes = typeof path === 'string' && path && unzipped[path]
        if (!bytes || bytes.byteLength === 0) throw invalidInlays
        return { path, bytes }
    })

    let metaMap: Record<string, InlayMetaEntry> = {}
    const metaBytes = inlays.metaFile && unzipped[inlays.metaFile]
    if (metaBytes) {
        try {
            metaMap = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(metaBytes))
        } catch {
            throw invalidInlays
        }
        if (!metaMap || typeof metaMap !== 'object' || Array.isArray(metaMap)) throw invalidInlays
    }
    return { files, metaMap }
}

async function getExistingPackageInlayIds(prepared: PreparedPackageInlays): Promise<Set<string>> {
    return new Set(prepared.files.length ? await listInlayKeys() : [])
}

async function importInlays(
    { files, metaMap }: PreparedPackageInlays,
    targetCharId: string,
    existingInlayIds: Set<string>,
    chatIds: ReadonlyMap<string, string> | undefined,
    importStep: number,
    importTotalSteps: number,
    progressLabel: string
): Promise<void> {
    let processed = 0
    let skipped = 0
    for (const { path: filePath, bytes: fileBytes } of files) {
        processed++

        const fileName = filePath.split('/').pop() || ''
        const lastDot = fileName.lastIndexOf('.')
        const id = lastDot > 0 ? fileName.substring(0, lastDot) : fileName
        const ext = lastDot > 0 ? fileName.substring(lastDot + 1) : 'png'

        if (existingInlayIds.has(id)) {
            skipped++
            continue
        }

        alertStore.set({
            type: 'progress',
            msg: `${progressLabel} (${importStep}/${importTotalSteps})\n${language.characterPackageProgressImportInlays} (${processed - skipped}/${files.length - skipped})`,
            submsg: String(((importStep - 1 + (processed - skipped) / (files.length - skipped || 1)) / importTotalSteps * 100).toFixed(0))
        })

        const meta = metaMap[id]
        const blob = new Blob([fileBytes.buffer as ArrayBuffer], { type: `image/${ext}` })
        const now = Date.now()

        const created = await setInlayAsset(id, {
            data: blob,
            ext: meta?.ext || ext,
            name: meta?.name || id,
            type: (meta?.type as InlayAsset['type']) || 'image',
            width: meta?.width,
            height: meta?.height,
        }, undefined, {
            createOnly: true,
            metadata: {
                createdAt: meta?.createdAt || now,
                updatedAt: meta?.updatedAt || now,
                charId: targetCharId,
                chatId: meta?.chatId ? chatIds?.get(meta.chatId) : undefined,
            },
        })
        existingInlayIds.add(id)
        if (!created) skipped++
    }
}

// ── Export ──

export async function exportCharacterPackage(
    charIndex: number,
    options: {
        includeCharacter: boolean
        includeChats: boolean
        includePersona: boolean
        includeInlays: boolean
    }
): Promise<void> {
    let localWriter: LocalWriter | undefined
    try {
        const db = getDatabase({ snapshot: true })
        const char = safeStructuredClone(db.characters[charIndex]) as character
        if (!char) {
            alertError('Character not found')
            return
        }

        const charName = sanitizeFilename(char.name || 'character')

        if (options.includeChats || options.includeInlays || options.includePersona) {
            for (let i = 0; i < char.chats.length; i++) {
                const chat = char.chats[i]
                if (chat._placeholder && chat.id) {
                    const full = await fetchChatFromServer(char.chaId, i, chat.id)
                    if (full) {
                        char.chats[i] = full as Chat
                    } else {
                        alertError(`Chat data missing for "${char.name}" / "${chat.name}". Export aborted to prevent data loss.`)
                        return
                    }
                }
            }
        }

        // Confirm
        let summary = `${language.characterPackage}\n\n`
        if (options.includeCharacter) {
            summary += `• ${language.characterPackageCharacter}: ${char.name}\n`
        } else {
            summary += `• ${language.characterPackageCharacter}: (${language.characterPackageEmpty})\n`
        }
        if (options.includeChats) {
            summary += `• ${language.characterPackageChats}: ${char.chats.length}${language.characterPackageChatCount}\n`
        }
        const boundPersonas = options.includePersona ? getCharacterBoundPersonas(char) : []
        if (options.includePersona && boundPersonas.length > 0) {
            summary += `• ${language.characterPackagePersona}: ${boundPersonas.map(p => p.persona.name).join(', ')}\n`
        }
        const inlayIds = options.includeInlays ? scanCharacterInlayIds(char) : new Set<string>()
        if (options.includeInlays && inlayIds.size > 0) {
            summary += `• ${language.characterPackageInlays}: ${inlayIds.size}${language.characterPackageInlayCount}\n`
        }

        const confirmed = await alertConfirm(summary)
        if (!confirmed) return

        // Count total steps for progress
        const totalSteps =
            (options.includeCharacter ? 1 : 0)
            + (options.includeChats && char.chats.length > 0 ? 1 : 0)
            + (options.includePersona && boundPersonas.length > 0 ? 1 : 0)
            + (options.includeInlays && inlayIds.size > 0 ? 1 : 0)
            + 1 /* finalize */
        let currentStep = 0
        const progress = (msg: string) => {
            currentStep++
            alertStore.set({
                type: 'progress',
                msg: `${language.characterPackageExport} (${currentStep}/${totalSteps})\n${msg}`,
                submsg: String(((currentStep - 1) / totalSteps * 100).toFixed(0))
            })
        }

        // 2. Open outer package ZIP via streaming
        localWriter = new LocalWriter()
        await localWriter.init(`${charName}_package`, ['zip'])
        const zipWriter = new CharXWriter(localWriter)

        const manifest: PackageManifest = {
            type: 'risuCharacterPackage',
            version: 1,
            createdAt: new Date().toISOString(),
            character: { name: char.name, file: '', isEmpty: !options.includeCharacter },
        }

        // 1. Build and write charx (only if character included)
        if (options.includeCharacter) {
            progress(language.characterPackageProgressCharacter)
            const virtualWriter = new VirtualWriter()
            const charClone = safeStructuredClone(char) as character
            charClone.image = charClone.image || ''
            if (!charClone.image) {
                const res = await fetch('/none.webp')
                const data = new Uint8Array(await res.arrayBuffer())
                const { saveAsset } = await import('./globalApi.svelte')
                charClone.image = await saveAsset(data)
            }
            await exportCharacterCard(charClone, 'charx', {
                writer: virtualWriter,
                spec: 'v3',
                onProgress: (msg, pct) => {
                    alertStore.set({
                        type: 'progress',
                        msg: `${language.characterPackageExport} (${currentStep}/${totalSteps})\n${msg}`,
                        submsg: String(((currentStep - 1 + pct / 100) / totalSteps * 100).toFixed(0))
                    })
                }
            })
            const charxPath = `character/${charName}.charx`
            await zipWriter.write(charxPath, virtualWriter.buf.buffer)
            manifest.character.file = charxPath
        }

        // 4. Write chats
        if (options.includeChats && char.chats.length > 0) {
            progress(language.characterPackageProgressChats)
            const chatsData = JSON.stringify({
                type: 'risuAllChats',
                ver: 2,
                data: char.chats,
                folders: char.chatFolders ?? []
            }, null, 2)
            const chatsPath = 'chats/chats.json'
            await zipWriter.write(chatsPath, chatsData, 6)
            manifest.chats = { count: char.chats.length, file: chatsPath }
        }

        // 5. Write personas
        if (options.includePersona && boundPersonas.length > 0) {
            progress(language.characterPackageProgressPersona)
            manifest.personas = []
            const usedNames = new Set<string>()
            for (const { persona, id } of boundPersonas) {
                let safeName = sanitizeFilename(persona.name || 'persona')
                let uniqueName = safeName
                let counter = 1
                while (usedNames.has(uniqueName)) {
                    uniqueName = `${safeName}_${counter++}`
                }
                usedNames.add(uniqueName)

                const pngBytes = await buildPersonaPng(persona)
                const personaPath = `persona/${uniqueName}.png`
                await zipWriter.write(personaPath, pngBytes)
                manifest.personas.push({
                    name: persona.name,
                    originalId: id,
                    file: personaPath,
                    icon: persona.icon,
                    note: persona.note,
                    largePortrait: persona.largePortrait,
                })
            }
        }

        // 6. Write inlays
        if (options.includeInlays && inlayIds.size > 0) {
            const ids = [...inlayIds]
            const metaMap: Record<string, InlayMetaEntry> = {}
            const inlayFiles: string[] = []
            let processed = 0

            const [infos, metas] = await Promise.all([
                getInlayInfosBatch(ids),
                Promise.all(ids.map(async id => [id, await getInlayMeta(id)] as const)).then(
                    entries => Object.fromEntries(entries.filter(([, v]) => v !== null)) as Record<string, InlayAssetMeta>
                )
            ])

            for (const id of ids) {
                processed++
                alertStore.set({
                    type: 'progress',
                    msg: `${language.characterPackageExport} (${currentStep + 1}/${totalSteps})\n${language.characterPackageProgressInlays} (${processed}/${ids.length})`,
                    submsg: String(((currentStep + processed / ids.length) / totalSteps * 100).toFixed(0))
                })

                const asset = await getInlayAsset(id)
                const imageData = asset ? base64ToUint8Array(asset.data as string) : null
                if (!asset || !imageData?.byteLength) {
                    throw new Error(language.characterPackageInlayReadFailed.replace('{id}', id))
                }

                const ext = asset.ext || 'png'
                const filePath = `inlays/${id}.${ext}`
                await zipWriter.write(filePath, imageData)
                inlayFiles.push(filePath)

                const info = infos[id]
                const meta = metas[id]
                metaMap[id] = {
                    name: asset.name || id,
                    ext,
                    type: asset.type || 'image',
                    width: asset.width ?? info?.width,
                    height: asset.height ?? info?.height,
                    createdAt: meta?.createdAt,
                    updatedAt: meta?.updatedAt,
                    charId: meta?.charId,
                    chatId: meta?.chatId,
                }
            }
            currentStep++

            if (inlayFiles.length > 0) {
                const metaPath = 'inlays/meta.json'
                await zipWriter.write(metaPath, JSON.stringify(metaMap, null, 2), 6)
                manifest.inlays = { count: inlayFiles.length, metaFile: metaPath, files: inlayFiles }
            }
        }

        // 7. Write manifest (last)
        progress(language.characterPackageProgressFinalizing)
        await zipWriter.write('manifest.json', JSON.stringify(manifest, null, 2), 6)
        await zipWriter.end()

        notifySuccess(language.characterPackageExportSuccess)
    } catch (error) {
        await localWriter?.abort().catch(() => {})
        alertError(error)
    }
}

async function finishPackageImport(characterId?: string, addedPersonas = false) {
    if (characterId) trackCharacterForSave(characterId)
    if ((characterId || addedPersonas) && !await flushSaves({ persistOnDisk: isNodeServer })) {
        notifyWarning(language.characterPackageImportSaveUnconfirmed)
        return
    }
    notifySuccess(language.characterPackageImportSuccess)
}

// ── Import (new character) ──

export async function importCharacterPackage(): Promise<void> {
    try {
        const file = await selectSingleFile(['zip'])
        if (!file) return

        const parsed = await parseAndValidatePackage(file)
        if (!parsed) return
        const { unzipped, manifest, preparedChats, preparedPersonas, preparedInlays } = parsed

        // Warn if character is empty
        let summary = buildImportSummary(manifest)
        if (manifest.character.isEmpty) {
            summary += `\n⚠ ${language.characterPackageEmptyWarning}`
        }

        const confirmed = await alertConfirm(summary)
        if (!confirmed) return

        const existingInlayIds = await getExistingPackageInlayIds(preparedInlays)
        const progressLabel = language.characterPackageImport
        const hasInlays = preparedInlays.files.length > 0
        const importTotalSteps =
            1 /* character */
            + (manifest.personas && manifest.personas.length > 0 ? 1 : 0)
            + (manifest.chats ? 1 : 0)
            + (hasInlays ? 1 : 0)
        let importCurrentStep = 0
        const importProgress: ProgressFn = (msg) => {
            importCurrentStep++
            alertStore.set({
                type: 'progress',
                msg: `${progressLabel} (${importCurrentStep}/${importTotalSteps})\n${msg}`,
                submsg: String(((importCurrentStep - 1) / importTotalSteps * 100).toFixed(0))
            })
        }

        let newChar: character
        if (manifest.character.isEmpty || !manifest.character.file) {
            importProgress(language.characterPackageProgressImportChar)
            newChar = createBlankChar()
            newChar.name = manifest.character.name || ''
        } else {
            importProgress(language.characterPackageProgressImportChar)
            const charxBytes = unzipped[manifest.character.file]
            if (!charxBytes) {
                alertError('Character file not found in package')
                return
            }
            // Take the card itself and add it here. A declined low-level access
            // prompt or an invalid card adds nothing, yet the importer still
            // returns the last index, and a count can match a character another
            // device added meanwhile: either would hand the package's chats to
            // an existing character.
            const imported = await importCharacterProcess({
                name: manifest.character.file.split('/').pop() || 'package.charx',
                data: charxBytes,
                returnCharacter: true
            })
            if (!imported || typeof imported === 'number') {
                alertError('Failed to import character from package')
                return
            }
            newChar = imported
        }

        if (hasInlays) {
            await importInlays(preparedInlays, newChar.chaId, existingInlayIds, preparedChats?.chatIds, ++importCurrentStep, importTotalSteps, progressLabel)
        }
        await commitPackageWithPersonas(preparedPersonas, importProgress, async (db, personaIds, newPersonas) => {
            importChatsToCharacter(preparedChats, newChar, personaIds, importProgress)
            db.personas.push(...newPersonas)
            db.characters.push(newChar)
            setDatabase(db)
            checkCharOrder()
            await finishPackageImport(newChar.chaId)
        })
    } catch (error) {
        alertError(error)
    }
}

// ── Import to existing character ──

export async function importPackageToCharacter(charIndex: number): Promise<void> {
    try {
        const targetCharId = getDatabase().characters[charIndex]?.chaId
        if (!targetCharId) {
            alertError('Character not found')
            return
        }

        const file = await selectSingleFile(['zip'])
        if (!file) return

        const parsed = await parseAndValidatePackage(file)
        if (!parsed) return
        const { manifest, preparedChats, preparedPersonas, preparedInlays } = parsed

        const selectedCharacter = getDatabase().characters.find(character => character.chaId === targetCharId)
        if (!selectedCharacter) {
            alertError('Character not found')
            return
        }

        // Warn if character names differ
        if (!manifest.character.isEmpty && manifest.character.name !== selectedCharacter.name) {
            const nameConfirmed = await alertConfirm(language.characterPackageNameMismatch)
            if (!nameConfirmed) return
        }

        // Show summary
        const summary = buildImportSummary(manifest)
        const confirmed = await alertConfirm(summary)
        if (!confirmed) return

        const existingInlayIds = await getExistingPackageInlayIds(preparedInlays)
        const currentTarget = getDatabase().characters.find(character => character.chaId === targetCharId)
        if (!currentTarget) {
            alertError('Character not found')
            return
        }

        const chatIds = new Map(preparedChats?.chatIds)
        for (const chat of currentTarget.chats) {
            if (chat.id && !chatIds.has(chat.id)) chatIds.set(chat.id, chat.id)
        }

        const progressLabel = language.characterPackageImportToChar
        const hasInlays = preparedInlays.files.length > 0
        const importTotalSteps =
            (manifest.personas && manifest.personas.length > 0 ? 1 : 0)
            + (manifest.chats ? 1 : 0)
            + (hasInlays ? 1 : 0)
        if (importTotalSteps === 0) {
            notifySuccess(language.characterPackageImportSuccess)
            return
        }
        let importCurrentStep = 0
        const importProgress: ProgressFn = (msg) => {
            importCurrentStep++
            alertStore.set({
                type: 'progress',
                msg: `${progressLabel} (${importCurrentStep}/${importTotalSteps})\n${msg}`,
                submsg: String(((importCurrentStep - 1) / importTotalSteps * 100).toFixed(0))
            })
        }

        if (hasInlays) {
            await importInlays(preparedInlays, targetCharId, existingInlayIds, chatIds, ++importCurrentStep, importTotalSteps, progressLabel)
        }
        if (!getDatabase().characters.some(character => character.chaId === targetCharId)) {
            alertError('Character not found')
            return
        }
        await commitPackageWithPersonas(preparedPersonas, importProgress, async (db, personaIds, newPersonas) => {
            const targetChar = db.characters.find(character => character.chaId === targetCharId)
            if (!targetChar) {
                alertError('Character not found')
                return
            }
            importChatsToCharacter(preparedChats, targetChar as character, personaIds, importProgress, 'append')
            db.personas.push(...newPersonas)
            setDatabase(db)
            await finishPackageImport(preparedChats ? targetCharId : undefined, newPersonas.length > 0)
        })
    } catch (error) {
        alertError(error)
    }
}
