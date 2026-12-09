import type { Database } from './database.svelte'
import type { toSaveType } from './risuSave'
import { computeClientChatBodyDigest } from './chatBodyDigest'

/**
 * Merge the server's latest database with the changes this client still
 * tracks, for the full-write conflict path: root keys and tracked
 * presets/modules/characters come from the local copy, everything else from
 * the server. Pure — `clone` is injected so the caller keeps its own
 * structured-clone policy.
 *
 * Characters the server has deactivated meanwhile are NOT overlaid: putting
 * an archived chaId back into `characters` is rejected on every save, which
 * would leave this client unable to save at all. They are returned so the
 * caller can tell the user their unsaved edits to those characters were
 * dropped.
 *
 * The deactivated-character list is taken from the server and only this
 * client's own in-flight deactivations/activations are re-applied
 * (`baselineArchivedIds` = the list this client last synced against).
 *
 * Characters that come from the server carry `_stub` chats (the client view);
 * runtime code only understands placeholders, so `convertChats` (the boot
 * conversion) is applied to every character not overlaid from local.
 *
 * `pendingChats` are chats still waiting in the tracker, not part of the save
 * that hit the conflict (a trigger result written to a chat that is not on
 * screen). Only their own body comes from local; the rest of a character
 * that is not otherwise tracked keeps the server's copy, which may carry
 * another device's edits.
 */
export function mergeServerDbWithTrackedLocalChanges(
    latestDb: Database,
    localDbSource: Database,
    toSave: toSaveType,
    clone: <T>(value: T) => T,
    convertChats: (chats: any[]) => any[],
    baselineArchivedIds: ReadonlySet<string> = new Set(),
    baselineDb: Database | null = null,
    normalizeValue: (value: any) => any = (value) => value,
    pendingChats: readonly (readonly [string, string])[] = [],
    mergeCharactersByBaseline = false,
    acceptServerRoot = false,
    syncedChatBodyDigests?: ReadonlyMap<string, string>,
): { mergedDb: Database; skippedArchivedCharIds: string[] } {
    const mergedDb = clone(latestDb)
    const localDb = clone(localDbSource)

    const valuesEqual = (a: any, b: any): boolean => {
        if (a === undefined && b === undefined) return true
        if (a === undefined || b === undefined) return false
        try {
            return JSON.stringify(normalizeValue(a)) === JSON.stringify(normalizeValue(b))
        } catch {
            return false
        }
    }

    const arraysEqual = (a: readonly string[], b: readonly string[]): boolean =>
        a.length === b.length && a.every((v, i) => v === b[i])

    const spliceBeforeNextNeighbor = (order: string[], secondaryItems: readonly string[], secondaryOrder: readonly string[]): string[] => {
        const result = [...order]
        const toInsert = new Set(secondaryItems)
        for (let i = secondaryOrder.length - 1; i >= 0; i--) {
            const item = secondaryOrder[i]
            if (!toInsert.has(item) || result.includes(item)) continue
            let anchorIdx = -1
            for (let j = i + 1; j < secondaryOrder.length; j++) {
                const idx = result.indexOf(secondaryOrder[j])
                if (idx >= 0) {
                    anchorIdx = idx
                    break
                }
            }
            if (anchorIdx >= 0) result.splice(anchorIdx, 0, item)
            else result.push(item)
        }
        return result
    }

    const mergeOrderedIds = (
        serverIds: readonly string[],
        localIds: readonly string[],
        baseIds: readonly string[],
        survivingSet: ReadonlySet<string>,
    ): string[] => {
        const baseSet = new Set(baseIds)
        const serverSet = new Set(serverIds)
        const localSet = new Set(localIds)
        const baseCommon = baseIds.filter((id) => serverSet.has(id) && localSet.has(id))
        const localCommon = localIds.filter((id) => baseSet.has(id) && serverSet.has(id))
        const localReordered = !arraysEqual(localCommon, baseCommon)
        if (localReordered) {
            const baseOrder = localIds.filter((id) => survivingSet.has(id))
            const serverAdds = serverIds.filter((id) => survivingSet.has(id) && !localSet.has(id))
            return spliceBeforeNextNeighbor(baseOrder, serverAdds, serverIds)
        }
        const baseOrder = serverIds.filter((id) => survivingSet.has(id))
        const localAdds = localIds.filter((id) => survivingSet.has(id) && !serverSet.has(id))
        return spliceBeforeNextNeighbor(baseOrder, localAdds, localIds)
    }

    const buildUniqueKeyMap = <T>(items: readonly T[], keyOf: (item: T) => string | null): { keys: string[]; byKey: Map<string, T> } | null => {
        const keys: string[] = []
        const byKey = new Map<string, T>()
        for (const item of items) {
            const k = keyOf(item)
            if (!k || byKey.has(k)) return null
            keys.push(k)
            byKey.set(k, item)
        }
        return { keys, byKey }
    }

    const mergeCollectionByIdentity = <T>(
        serverRaw: unknown,
        localRaw: unknown,
        baseRaw: unknown,
        keyOf: (item: T) => string | null,
        tracked: boolean,
    ): T[] | undefined => {
        const serverItems = Array.isArray(serverRaw) ? (serverRaw as T[]) : []
        const localItems = Array.isArray(localRaw) ? (localRaw as T[]) : []
        const baseItems = Array.isArray(baseRaw) ? (baseRaw as T[]) : []
        if (acceptServerRoot) return clone(serverItems)
        if (!baselineDb) {
            return tracked ? clone(localItems) : clone(serverItems)
        }
        const sMap = buildUniqueKeyMap(serverItems, keyOf)
        const lMap = buildUniqueKeyMap(localItems, keyOf)
        const bMap = buildUniqueKeyMap(baseItems, keyOf)
        if (!sMap || !lMap || !bMap) {
            return (tracked || !valuesEqual(localItems, baseItems)) ? clone(localItems) : clone(serverItems)
        }
        const surviving = new Set<string>()
        const resolvedByKey = new Map<string, T>()
        for (const k of sMap.keys) {
            const sItem = sMap.byKey.get(k)!
            const lItem = lMap.byKey.get(k)
            const bItem = bMap.byKey.get(k)
            if (bItem !== undefined && lItem === undefined) continue
            surviving.add(k)
            if (lItem !== undefined && bItem !== undefined && !valuesEqual(lItem, bItem)) {
                resolvedByKey.set(k, clone(lItem))
            } else if (lItem !== undefined && bItem === undefined && !valuesEqual(lItem, sItem)) {
                resolvedByKey.set(k, clone(lItem))
            } else {
                resolvedByKey.set(k, clone(sItem))
            }
        }
        for (const k of lMap.keys) {
            if (sMap.byKey.has(k)) continue
            const lItem = lMap.byKey.get(k)!
            const bItem = bMap.byKey.get(k)
            if (bItem === undefined || !valuesEqual(lItem, bItem)) {
                surviving.add(k)
                resolvedByKey.set(k, clone(lItem))
            }
        }
        const orderedKeys = mergeOrderedIds(sMap.keys, lMap.keys, bMap.keys, surviving)
        return orderedKeys.map((k) => resolvedByKey.get(k)!)
    }

    // Root keys (settings, personas, characterOrder, ...): with a baseline —
    // the view this client last synced against — only the keys this client
    // changed since then come from local; the rest keep the server's value,
    // which may carry another device's change. Copying every root key from
    // local would make the retried patch revert that change. Without a
    // baseline (non-patch mode) local wins as before unless acceptServerRoot
    // explicitly accepts the fetched server state after a pre-read flush.
    const localRootWins = (key: string): boolean => {
        if (acceptServerRoot) return false
        if (!baselineDb) return true
        return !valuesEqual((localDb as any)[key], (baselineDb as any)[key])
    }
    for (const key in localDb) {
        if (
            key !== 'characters' && key !== 'botPresets' && key !== 'botPresetsId' &&
            key !== 'modules' && key !== 'plugins' && key !== 'pluginCustomStorage' && key !== 'nodeOnlyArchivedCharacters'
        ) {
            if (localRootWins(key)) (mergedDb as any)[key] = clone((localDb as any)[key])
        }
    }

    const presetKey = (p: any): string | null =>
        typeof p?.id === 'string' && p.id ? `id:${p.id}` : (typeof p?.name === 'string' && p.name ? `name:${p.name}` : null)
    const moduleKey = (m: any): string | null =>
        typeof m?.id === 'string' && m.id ? `id:${m.id}` : (typeof m?.name === 'string' && m.name ? `name:${m.name}` : null)
    const pluginKey = (p: any): string | null =>
        typeof p?.name === 'string' && p.name ? `name:${p.name}` : null

    if (baselineDb && !acceptServerRoot) {
        mergedDb.botPresets = mergeCollectionByIdentity(latestDb.botPresets, localDb.botPresets, baselineDb.botPresets, presetKey, Boolean(toSave.botPreset)) as any
        const basePresets = Array.isArray(baselineDb.botPresets) ? baselineDb.botPresets : []
        const localPresets = Array.isArray(localDb.botPresets) ? localDb.botPresets : []
        const serverPresets = Array.isArray(latestDb.botPresets) ? latestDb.botPresets : []
        const mergedPresets = Array.isArray(mergedDb.botPresets) ? mergedDb.botPresets : []
        const selectedKey = (arr: any[], idx: number | undefined): string | null =>
            typeof idx === 'number' && idx >= 0 && idx < arr.length ? presetKey(arr[idx]) : null
        const baseSelKey = selectedKey(basePresets, baselineDb.botPresetsId)
        const localSelKey = selectedKey(localPresets, localDb.botPresetsId)
        const serverSelKey = selectedKey(serverPresets, latestDb.botPresetsId)
        const localChangedSel = localDb.botPresetsId === -1
            ? baselineDb.botPresetsId !== -1
            : (localSelKey !== null && baseSelKey !== null)
                ? localSelKey !== baseSelKey
                : (localSelKey !== baseSelKey || (Boolean(toSave.botPreset) && localDb.botPresetsId !== baselineDb.botPresetsId))
        if (localChangedSel && localDb.botPresetsId === -1) {
            mergedDb.botPresetsId = -1
        } else {
            const targetKey = localChangedSel ? localSelKey : serverSelKey
            if (targetKey) {
                const resolvedIdx = mergedPresets.findIndex((p) => presetKey(p) === targetKey)
                if (resolvedIdx >= 0) {
                    mergedDb.botPresetsId = resolvedIdx
                } else {
                    const fallbackIdx = localChangedSel ? localDb.botPresetsId : latestDb.botPresetsId
                    mergedDb.botPresetsId = Math.min(Math.max(0, fallbackIdx ?? 0), Math.max(0, mergedPresets.length - 1))
                }
            } else if (localChangedSel) {
                mergedDb.botPresetsId = localDb.botPresetsId
            }
        }
        if (latestDb.modules !== undefined || localDb.modules !== undefined) {
            mergedDb.modules = mergeCollectionByIdentity(latestDb.modules, localDb.modules, baselineDb.modules, moduleKey, Boolean(toSave.modules)) as any
        }
        if ((latestDb as any).plugins !== undefined || (localDb as any).plugins !== undefined) {
            ;(mergedDb as any).plugins = mergeCollectionByIdentity((latestDb as any).plugins, (localDb as any).plugins, (baselineDb as any).plugins, pluginKey, Boolean(toSave.plugins))
        }
    } else {
        if (!acceptServerRoot && toSave.botPreset) {
            mergedDb.botPresets = clone(localDb.botPresets)
            mergedDb.botPresetsId = localDb.botPresetsId
        }
        if (!acceptServerRoot && toSave.modules) {
            mergedDb.modules = clone(localDb.modules)
        }
        if (!acceptServerRoot && toSave.plugins) {
            mergedDb.plugins = clone(localDb.plugins)
        }
    }

    // Deactivation records are the server's: a device that deactivated a
    // character wrote the stub there, and copying this client's (possibly
    // stale) list over it would erase that record while the character is
    // also kept out of `characters` below — the character would vanish. Only
    // this client's own in-flight transitions are re-applied on top.
    type Stub = { chaId?: string }
    const idOf = (stub: Stub | undefined | null) => (typeof stub?.chaId === 'string' && stub.chaId.length > 0 ? stub.chaId : null)
    const localCharacters = Array.isArray(localDb.characters) ? localDb.characters : []
    const localArchived: Stub[] = Array.isArray((localDb as any).nodeOnlyArchivedCharacters) ? (localDb as any).nodeOnlyArchivedCharacters : []
    const localArchivedIds = new Set(localArchived.map(idOf).filter((id): id is string => id !== null))
    const localActiveIds = new Set(localCharacters.map(idOf).filter((id): id is string => id !== null))
    let mergedArchived: Stub[] = Array.isArray((latestDb as any).nodeOnlyArchivedCharacters)
        ? clone((latestDb as any).nodeOnlyArchivedCharacters as Stub[])
        : []
    const trackedCharIds = new Set<string>(toSave.character.filter(Boolean))
    // Deactivated here, not yet on the server: keep our stub, drop the
    // server's active copy. Only when the character was active at our last
    // sync — a stub that was already in the baseline and is now active on
    // the server means another device activated it, and the server wins.
    for (const stub of localArchived) {
        const id = idOf(stub)
        if (!id || localActiveIds.has(id) || baselineArchivedIds.has(id)) continue
        if (!mergedArchived.some((s) => idOf(s) === id)) mergedArchived.push(clone(stub))
        trackedCharIds.add(id)
    }
    // Activated here, not yet on the server: only when this client last saw
    // the character deactivated. Otherwise it was deactivated elsewhere while
    // this client still had it active, which is the skip case below.
    const activatedLocally = new Set<string>()
    for (const id of localActiveIds) {
        if (!localArchivedIds.has(id) && baselineArchivedIds.has(id) && mergedArchived.some((s) => idOf(s) === id)) {
            activatedLocally.add(id)
            trackedCharIds.add(id)
        }
    }
    if (activatedLocally.size > 0) mergedArchived = mergedArchived.filter((s) => !activatedLocally.has(idOf(s) ?? ''))
    ;(mergedDb as any).nodeOnlyArchivedCharacters = mergedArchived
    const archivedOnServer = new Set(mergedArchived.map(idOf).filter((id): id is string => id !== null))

    for (const trackedChat of toSave.chat) {
        if (trackedChat?.[0]) {
            trackedCharIds.add(trackedChat[0])
        }
    }
    const mergedCharacters = Array.isArray(mergedDb.characters) ? mergedDb.characters : []
    const skippedArchivedCharIds: string[] = []
    const overlaidFromLocal = new Set<any>()
    const baseChars = Array.isArray(baselineDb?.characters) ? baselineDb.characters : []
    const baseById = new Map<string, any>(
        baseChars.filter((c) => typeof c?.chaId === 'string' && c.chaId).map((c) => [c.chaId, c]),
    )
    const stubMetaOfChats = (chats: any) => (Array.isArray(chats) ? chats : []).map((c: any) => ({
        id: c?.id,
        name: c?.name,
        lastDate: c?.lastDate,
        folderId: c?.folderId,
        modules: c?.modules,
    }))
    const isCharDirtyVsBaseline = (localChar: any, baseChar: any): boolean => {
        if (!baseChar) return true
        for (const key of new Set([...Object.keys(baseChar), ...Object.keys(localChar)])) {
            if (key === 'chats') continue
            if (!valuesEqual(localChar[key], baseChar[key])) return true
        }
        return !valuesEqual(stubMetaOfChats(localChar.chats), stubMetaOfChats(baseChar.chats))
    }
    const isPendingChatDirtyVsBaseline = (localChat: any, baseChar: any, charId: string): boolean => {
        if (!localChat || localChat._placeholder) return false
        if (!baselineDb || !baseChar) return true
        const baseChats = Array.isArray(baseChar.chats) ? baseChar.chats : []
        const baseChat = baseChats.find((c: any) => c?.id && c.id === localChat.id)
        if (!baseChat) return true
        if (!baseChat._stub && !baseChat._placeholder) {
            return !valuesEqual(localChat, baseChat)
        }
        const syncedDigest = syncedChatBodyDigests?.get(`${charId}\0${localChat.id}`)
        if (!syncedDigest || syncedDigest !== computeClientChatBodyDigest(localChat)) {
            return true
        }
        return !['name', 'lastDate', 'folderId', 'modules'].every((metaKey) =>
            valuesEqual(localChat[metaKey], baseChat[metaKey])
        )
    }
    const chatsToPreserve: [string, string][] = []
    {
        const seen = new Set<string>()
        for (const pair of [...toSave.chat, ...pendingChats]) {
            const charId = pair?.[0]
            const chatId = pair?.[1]
            if (!charId || !chatId) continue
            const key = `${charId}\0${chatId}`
            if (seen.has(key)) continue
            seen.add(key)
            chatsToPreserve.push([charId, chatId])
        }
    }
    const hasDirtyTrackedChat = (charId: string, localChar: any, baseChar: any): boolean =>
        chatsToPreserve.some(([c, cid]) => {
            if (c !== charId) return false
            const lc = localChar?.chats?.find((ch: any) => ch?.id === cid)
            return isPendingChatDirtyVsBaseline(lc, baseChar, charId)
        })
    const selectedChatByCharId = new Map<string, {
        localSelectedChatId?: string
        serverSelectedChatId?: string
        baseSelectedChatId?: string
    }>()
    for (const mergedChar of mergedCharacters) {
        const chaId = mergedChar?.chaId
        if (!chaId) continue
        const localChar = localCharacters.find((c) => c?.chaId === chaId)
        const baseChar = baseById.get(chaId)
        const localChats = Array.isArray(localChar?.chats) ? localChar.chats : []
        const serverChats = Array.isArray(mergedChar.chats) ? mergedChar.chats : []
        const baseChats = Array.isArray(baseChar?.chats) ? baseChar.chats : []
        selectedChatByCharId.set(chaId, {
            localSelectedChatId: typeof localChar?.chatPage === 'number' ? localChats[localChar.chatPage]?.id : undefined,
            serverSelectedChatId: typeof mergedChar.chatPage === 'number' ? serverChats[mergedChar.chatPage]?.id : undefined,
            baseSelectedChatId: typeof baseChar?.chatPage === 'number' ? baseChats[baseChar.chatPage]?.id : undefined,
        })
    }
    const touchedChatOrderIds = new Set<string>()

    for (const charId of trackedCharIds) {
        const localChar = localCharacters.find((char) => char?.chaId === charId)
        const mergedIndex = mergedCharacters.findIndex((char) => char?.chaId === charId)
        if (localChar && archivedOnServer.has(charId)) {
            const baseChar = baselineDb ? baseById.get(charId) : undefined
            if (!baselineDb || isCharDirtyVsBaseline(localChar, baseChar) || hasDirtyTrackedChat(charId, localChar, baseChar)) {
                skippedArchivedCharIds.push(charId)
            }
            continue
        }
        if (mergeCharactersByBaseline && baselineDb) {
            if (!localChar) {
                if (mergedIndex >= 0) mergedCharacters.splice(mergedIndex, 1)
            } else if (mergedIndex < 0) {
                const baseChar = baseById.get(charId)
                if (!baseChar || activatedLocally.has(charId) || isCharDirtyVsBaseline(localChar, baseChar) || hasDirtyTrackedChat(charId, localChar, baseChar)) {
                    const clonedLocalChar = clone(localChar)
                    overlaidFromLocal.add(clonedLocalChar)
                    mergedCharacters.push(clonedLocalChar)
                }
            }
            continue
        }
        if (localChar) {
            const clonedLocalChar = clone(localChar)
            overlaidFromLocal.add(clonedLocalChar)
            if (mergedIndex >= 0) {
                mergedCharacters[mergedIndex] = clonedLocalChar
            }
            else {
                mergedCharacters.push(clonedLocalChar)
            }
        }
        else if (mergedIndex >= 0) {
            mergedCharacters.splice(mergedIndex, 1)
        }
    }
    for (const character of mergedCharacters) {
        if (!character || overlaidFromLocal.has(character) || !Array.isArray(character.chats)) continue
        character.chats = convertChats(character.chats)
    }
    if (mergeCharactersByBaseline && baselineDb) {
        const localById = new Map<string, any>(
            localCharacters.filter((c) => typeof c?.chaId === 'string' && c.chaId).map((c) => [c.chaId, c]),
        )
        for (let i = mergedCharacters.length - 1; i >= 0; i--) {
            const mergedChar = mergedCharacters[i]
            const chaId = mergedChar?.chaId
            if (!chaId || overlaidFromLocal.has(mergedChar)) continue
            const localChar = localById.get(chaId)
            const baseChar = baseById.get(chaId)
            if (!localChar) {
                if (baseChar && !localArchivedIds.has(chaId)) {
                    mergedCharacters.splice(i, 1)
                }
                continue
            }
            if (archivedOnServer.has(chaId)) continue

            const allKeys = new Set([
                ...Object.keys(baseChar ?? {}),
                ...Object.keys(localChar),
            ])
            for (const key of allKeys) {
                if (key === 'chats') continue
                if (!valuesEqual(localChar[key], baseChar?.[key])) {
                    if (localChar[key] === undefined) delete mergedChar[key]
                    else mergedChar[key] = clone(localChar[key])
                }
            }

            const baseChats = Array.isArray(baseChar?.chats) ? baseChar.chats : []
            const baseChatById = new Map<string, any>(
                baseChats.filter((c: any) => typeof c?.id === 'string' && c.id).map((c: any) => [c.id, c]),
            )
            const localChats = Array.isArray(localChar.chats) ? localChar.chats : []
            const localChatById = new Map<string, any>(
                localChats.filter((c: any) => typeof c?.id === 'string' && c.id).map((c: any) => [c.id, c]),
            )
            const serverChats = Array.isArray(mergedChar.chats) ? mergedChar.chats : []

            const survivingChatById = new Map<string, any>()
            const survivingChatIds = new Set<string>()
            const serverChatIds: string[] = []
            const namelessServerChats: any[] = []
            for (const chat of serverChats) {
                if (!chat?.id) {
                    namelessServerChats.push(chat)
                    continue
                }
                serverChatIds.push(chat.id)
                if (baseChatById.has(chat.id) && !localChatById.has(chat.id)) continue
                survivingChatIds.add(chat.id)
                const localChat = localChatById.get(chat.id)
                const baseChat = baseChatById.get(chat.id)
                if (localChat) {
                    for (const metaKey of ['name', 'lastDate', 'folderId', 'modules']) {
                        if (!valuesEqual(localChat[metaKey], baseChat?.[metaKey])) {
                            if (localChat[metaKey] === undefined) delete chat[metaKey]
                            else chat[metaKey] = clone(localChat[metaKey])
                        }
                    }
                }
                survivingChatById.set(chat.id, chat)
            }
            const localChatIds: string[] = []
            for (const localChat of localChats) {
                if (!localChat?.id) continue
                localChatIds.push(localChat.id)
                if (!baseChatById.has(localChat.id) && !survivingChatById.has(localChat.id)) {
                    survivingChatIds.add(localChat.id)
                    survivingChatById.set(localChat.id, clone(localChat))
                }
            }
            const baseChatIds = baseChats.filter((c: any) => typeof c?.id === 'string' && c.id).map((c: any) => c.id as string)
            const orderedIds = mergeOrderedIds(serverChatIds, localChatIds, baseChatIds, survivingChatIds)
            mergedChar.chats = [...orderedIds.map((id) => survivingChatById.get(id)!), ...namelessServerChats]
            touchedChatOrderIds.add(chaId)
        }
        for (const localChar of localCharacters) {
            const chaId = localChar?.chaId
            if (!chaId || archivedOnServer.has(chaId)) continue
            if (mergedCharacters.some((c) => c?.chaId === chaId)) continue
            if (!baseById.has(chaId) || activatedLocally.has(chaId)) {
                mergedCharacters.push(clone(localChar))
            }
        }
        // Finding 9: report character-only local edits discarded when archived remotely.
        for (const localChar of localCharacters) {
            const chaId = localChar?.chaId
            if (!chaId || !archivedOnServer.has(chaId) || activatedLocally.has(chaId)) continue
            if (skippedArchivedCharIds.includes(chaId)) continue
            const baseChar = baseById.get(chaId)
            if (isCharDirtyVsBaseline(localChar, baseChar)) {
                skippedArchivedCharIds.push(chaId)
            }
        }
    }
    for (const [charId, chatId] of chatsToPreserve) {
        if (!charId || !chatId) continue
        const localChar = localCharacters.find((char) => char?.chaId === charId)
        const localChat = localChar?.chats?.find((chat: any) => chat?.id === chatId)
        if (!localChat || localChat._placeholder) continue
        if (archivedOnServer.has(charId)) {
            const baseChar = baselineDb ? baseById.get(charId) : undefined
            if (!baselineDb || isPendingChatDirtyVsBaseline(localChat, baseChar, charId)) {
                if (!skippedArchivedCharIds.includes(charId)) skippedArchivedCharIds.push(charId)
            }
            continue
        }
        const mergedChar = mergedCharacters.find((char) => char?.chaId === charId)
        if (!mergedChar) {
            // Not on the server (yet): keep the whole local character, as
            // for a tracked one.
            const clonedLocalChar = clone(localChar)
            overlaidFromLocal.add(clonedLocalChar)
            mergedCharacters.push(clonedLocalChar)
            continue
        }
        if (overlaidFromLocal.has(mergedChar)) continue
        if (!Array.isArray(mergedChar.chats)) mergedChar.chats = []
        const localChats = Array.isArray(localChar?.chats) ? localChar.chats : []
        const index = mergedChar.chats.findIndex((chat: any) => chat?.id === chatId)
        // Missing on the server (new here, or deleted on another device):
        // splice at its local neighbor position rather than pushing to end.
        if (index >= 0) {
            const existing = mergedChar.chats[index]
            const preserved = clone(localChat)
            if (mergeCharactersByBaseline && baselineDb && existing && typeof existing === 'object') {
                for (const metaKey of ['name', 'lastDate', 'folderId', 'modules']) {
                    if (metaKey in existing) {
                        if (existing[metaKey] === undefined) delete preserved[metaKey]
                        else preserved[metaKey] = clone(existing[metaKey])
                    } else {
                        delete preserved[metaKey]
                    }
                }
            }
            mergedChar.chats[index] = preserved
        } else {
            const localIdx = localChats.findIndex((chat: any) => chat?.id === chatId)
            let anchorIdx = -1
            if (localIdx >= 0) {
                for (let j = localIdx + 1; j < localChats.length; j++) {
                    const nextId = localChats[j]?.id
                    if (!nextId) continue
                    const idx = mergedChar.chats.findIndex((c: any) => c?.id === nextId)
                    if (idx >= 0) {
                        anchorIdx = idx
                        break
                    }
                }
            }
            if (anchorIdx >= 0) mergedChar.chats.splice(anchorIdx, 0, clone(localChat))
            else mergedChar.chats.push(clone(localChat))
        }
        touchedChatOrderIds.add(charId)
    }
    for (const chaId of touchedChatOrderIds) {
        const mergedChar = mergedCharacters.find((c) => c?.chaId === chaId)
        if (!mergedChar || overlaidFromLocal.has(mergedChar) || !Array.isArray(mergedChar.chats)) continue
        const localChar = localCharacters.find((c) => c?.chaId === chaId)
        const nextChats = mergedChar.chats
        const sel = selectedChatByCharId.get(chaId)
        const localSelectedChatId = sel?.localSelectedChatId
        const serverSelectedChatId = sel?.serverSelectedChatId
        const baseSelectedChatId = sel?.baseSelectedChatId
        const localUnchangedFromBaseline = Boolean(
            mergeCharactersByBaseline && baselineDb
            && baseSelectedChatId !== undefined
            && localSelectedChatId === baseSelectedChatId
        )
        const primaryChoice = localUnchangedFromBaseline ? serverSelectedChatId : localSelectedChatId
        const fallbackChoice = localUnchangedFromBaseline ? localSelectedChatId : serverSelectedChatId
        const chosenChatId = (typeof primaryChoice === 'string' && nextChats.some((c: any) => c?.id === primaryChoice))
            ? primaryChoice
            : (typeof fallbackChoice === 'string' && nextChats.some((c: any) => c?.id === fallbackChoice) ? fallbackChoice : undefined)
        if (chosenChatId) {
            mergedChar.chatPage = nextChats.findIndex((c: any) => c?.id === chosenChatId)
        } else {
            const rawPage = Number.isInteger(mergedChar.chatPage) ? mergedChar.chatPage : (localChar?.chatPage ?? 0)
            mergedChar.chatPage = Math.min(Math.max(0, rawPage), Math.max(0, nextChats.length - 1))
        }
    }
    mergedDb.characters = mergedCharacters
    return { mergedDb, skippedArchivedCharIds }
}

/**
 * `toSave` with extra chaIds added to its tracked list — the characters the
 * patcher saw change by hash in the save that hit the conflict, so a rebase
 * overlays every edited character, not only the tracked ones, without
 * touching characters the user did not edit.
 */
export function withTrackedCharacters(toSave: toSaveType, chaIds: readonly string[]): toSaveType {
    const extra = chaIds.filter((id) => id && !toSave.character.includes(id))
    if (extra.length === 0) return toSave
    return { ...toSave, character: [...toSave.character, ...new Set(extra)] }
}

/**
 * True when the character array has an entry without a chaId or two entries
 * sharing one. Rebase and the patcher's change detection both key by chaId,
 * so in that state an edit could be attributed to the wrong entry or dropped;
 * callers keep the pre-existing full-write fallback instead.
 */
export function hasAmbiguousCharacterIds(characters: ReadonlyArray<{ chaId?: string } | undefined | null> | undefined | null): boolean {
    if (!Array.isArray(characters)) return false
    const seen = new Set<string>()
    for (const character of characters) {
        const id = character?.chaId
        if (typeof id !== 'string' || id.length === 0) return true
        if (seen.has(id)) return true
        seen.add(id)
    }
    return false
}
