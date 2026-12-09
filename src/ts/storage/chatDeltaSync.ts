import type { Chat } from './database.svelte'
import { chatMetadataFingerprint, messageFingerprint, messageFingerprints, prefixFingerprint } from './chatFingerprint'
import { computeClientChatBodyDigest, getSyncedChatBodyDigest, preserveChatStubMetadata, recordSyncedChatBodyDigest } from './chatBodyDigest'

// Chat delta sync — transfer only what changed for long chats.
//
// Loading: the browser keeps a copy of recently opened long chats in
// IndexedDB. Opening one sends the copy's message count and prefix
// fingerprint; the server returns only the messages after it when its own
// first messages fingerprint the same, otherwise the whole chat as before.
//
// Saving: the messages the server held after the last sync are remembered as
// fingerprints (memory only). A save sends only the messages after the
// longest unchanged prefix. The server splices them onto its stored chat
// ONLY after verifying that prefix against its own data; on mismatch it
// answers 409 and the full chat is sent. The remembered base only picks how
// much to send — the stored result always equals the client's chat, exactly
// like a full save.
//
// Nothing here puts a partial chat into memory: a chat is either assembled
// complete (verified prefix + fetched rest) or fetched whole.

export interface ChatDeltaSaveBase {
    count: number
    fp: string
    totalCount?: number
    totalFp?: string
    metaFp?: string
}

export interface ChatDeltaFetchResult {
    chat: any
    deltaBase: number | null
    rawMessageFingerprints?: string[]
    rawMetaFp?: string
    serverVersion?: { count: number, fp: string, metaFp?: string }
}

export interface ChatDeltaTransport {
    fetchChatContentDelta(chaId: string, chatIndex: number, chatId: string, base: { count: number, fp: string } | null): Promise<ChatDeltaFetchResult | null>
    saveChatContentDelta(chaId: string, chatIndex: number, chatId: string, chat: any, base: ChatDeltaSaveBase | null): Promise<'ok' | 'base-mismatch'>
}

export interface ChatCopyStore {
    get(key: string): Promise<Chat | null>
    put(key: string, chat: Chat): Promise<void>
}

// Only long chats are worth a local copy; short ones load fast anyway.
export const CACHE_MIN_MESSAGES = 40
export const CACHE_MAX_ENTRIES = 24

function chatCopyKey(chaId: string, chatId: string) {
    return `${chaId}|${chatId}`
}

export type ChatDeltaConflictKind = 'unresolved-ref' | 'conflicting-append' | 'retry-exhausted'

export class ChatDeltaConflictError extends Error {
    readonly kind: ChatDeltaConflictKind
    readonly chaId: string
    readonly chatId: string
    readonly conflictIds: string[]
    readonly missingRefIds: string[]

    constructor(
        kind: ChatDeltaConflictKind,
        message: string,
        details: { chaId: string; chatId: string; conflictIds?: string[]; missingRefIds?: string[] },
    ) {
        super(message)
        this.name = 'ChatDeltaConflictError'
        this.kind = kind
        this.chaId = details.chaId
        this.chatId = details.chatId
        this.conflictIds = details.conflictIds ?? []
        this.missingRefIds = details.missingRefIds ?? []
    }
}

export function isChatDeltaConflictError(err: unknown): err is ChatDeltaConflictError {
    return err instanceof ChatDeltaConflictError
}

export interface SaveChatOptions {
    skipIfDigestMatches?: string
    skipResultChat?: boolean
}

export interface SaveChatResult {
    chat: Chat
    digest: string
    skipped?: boolean
}

export interface ChatDeltaSyncOptions {
    onReconcileMessages?: (chaId: string, chatId: string, apply: () => void) => void | Promise<void>
    onLateConflict?: (info: { chaId: string; chatId: string; conflictIds: string[] }) => void
    maxInMemoryBases?: number
}

export interface ClearConflictTrackingOptions {
    missingRefIds?: Iterable<string>
    clearLateConflicts?: boolean
    conflictIds?: Iterable<string>
}

/**
 * Svelte-proxy-safe deep clone producing plain objects while preserving own
 * `"__proto__"` keys and dropping non-serializable values.
 */
export function clonePlainChatSnapshot<T>(value: T): T {
    if (value === null || value === undefined || typeof value !== 'object') {
        return value
    }
    if (value instanceof Date) {
        return new Date(value.getTime()) as unknown as T
    }
    if (value instanceof Uint8Array) {
        return new Uint8Array(value) as unknown as T
    }
    if (value instanceof RegExp || value instanceof Error) {
        return {} as T
    }
    if (Array.isArray(value)) {
        return value.map((item) => clonePlainChatSnapshot(item)) as unknown as T
    }
    const obj = value as Record<string, unknown>
    const out: Record<string, unknown> = {}
    for (const k of Object.keys(obj)) {
        const prop = k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
        if (prop === undefined) continue
        const t = typeof prop
        if (t === 'function' || t === 'symbol' || t === 'bigint') continue
        Object.defineProperty(out, k, {
            value: clonePlainChatSnapshot(prop),
            writable: true,
            enumerable: true,
            configurable: true,
        })
    }
    return out as T
}

function isUsableCopy(chat: any): chat is Chat {
    return !!chat && typeof chat === 'object' && Array.isArray(chat.message) && chat.message.length > 0 && !chat._placeholder
}

const TRANSIENT_CHAT_KEYS = new Set([
    'message',
    '_placeholder',
    'isStreaming',
    'activeStreamingDisplayOptimizationMode',
])

let fallbackMessageIdCounter = 0

function generateMessageChatId(): string {
    if (typeof globalThis.crypto?.randomUUID === 'function') {
        return globalThis.crypto.randomUUID()
    }
    fallbackMessageIdCounter += 1
    return `msg-${Date.now().toString(36)}-${fallbackMessageIdCounter}-${Math.random().toString(36).slice(2, 10)}`
}

function getOwnProp(obj: Record<string, unknown>, k: string): unknown {
    return k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
}

function setOwnProp(obj: Record<string, unknown>, k: string, val: unknown): void {
    Object.defineProperty(obj, k, {
        value: val,
        writable: true,
        enumerable: true,
        configurable: true,
    })
}

function extractChatMetadata(chat: any): Record<string, unknown> {
    const out: Record<string, unknown> = {}
    if (!chat || typeof chat !== 'object' || Array.isArray(chat)) return out
    const obj = chat as Record<string, unknown>
    for (const k of Object.keys(obj)) {
        if (TRANSIENT_CHAT_KEYS.has(k)) continue
        const raw = getOwnProp(obj, k)
        if (raw === undefined) continue
        const t = typeof raw
        if (t === 'function' || t === 'symbol' || t === 'bigint') continue
        setOwnProp(out, k, clonePlainChatSnapshot(raw))
    }
    return out
}

function canonicalValueEqual(a: unknown, b: unknown): boolean {
    if (Object.is(a, b)) return true
    if (a === null || b === null || typeof a !== 'object' || typeof b !== 'object') {
        return false
    }
    return chatMetadataFingerprint({ v: a }) === chatMetadataFingerprint({ v: b })
}

function isPlainRecord(v: unknown): v is Record<string, unknown> {
    return v !== null && typeof v === 'object' && !Array.isArray(v) && !(v instanceof Date) && !(v instanceof Uint8Array)
}

function mergeStringArrayThreeWay(
    baseArr: readonly unknown[],
    localArr: readonly unknown[],
    remoteArr: readonly unknown[],
): unknown[] {
    const localSet = new Set(localArr)
    const baseSet = new Set(baseArr)
    const removedByLocal = new Set(baseArr.filter((x) => !localSet.has(x)))
    const seen = new Set<unknown>()
    const out: unknown[] = []
    for (const item of remoteArr) {
        if (removedByLocal.has(item) || seen.has(item)) continue
        seen.add(item)
        out.push(clonePlainChatSnapshot(item))
    }
    for (const item of localArr) {
        if (baseSet.has(item) || seen.has(item)) continue
        seen.add(item)
        out.push(clonePlainChatSnapshot(item))
    }
    return out
}

function mergePlainRecordThreeWay(
    baseObj: Record<string, unknown>,
    localObj: Record<string, unknown>,
    remoteObj: Record<string, unknown>,
): Record<string, unknown> {
    const keys = new Set<string>([
        ...Object.keys(baseObj),
        ...Object.keys(localObj),
        ...Object.keys(remoteObj),
    ])
    const out: Record<string, unknown> = {}
    for (const k of keys) {
        const inBase = Object.prototype.hasOwnProperty.call(baseObj, k)
        const inLocal = Object.prototype.hasOwnProperty.call(localObj, k)
        const inRemote = Object.prototype.hasOwnProperty.call(remoteObj, k)
        const baseVal = inBase ? getOwnProp(baseObj, k) : undefined
        const localVal = inLocal ? getOwnProp(localObj, k) : undefined
        const remoteVal = inRemote ? getOwnProp(remoteObj, k) : undefined
        const localChanged = inBase !== inLocal || (inBase && !canonicalValueEqual(baseVal, localVal))
        const remoteChanged = inBase !== inRemote || (inBase && !canonicalValueEqual(baseVal, remoteVal))
        if (!localChanged && remoteChanged) {
            if (inRemote) setOwnProp(out, k, clonePlainChatSnapshot(remoteVal))
        } else if (localChanged && !remoteChanged) {
            if (inLocal) setOwnProp(out, k, clonePlainChatSnapshot(localVal))
        } else if (!localChanged && !remoteChanged) {
            if (inRemote) setOwnProp(out, k, clonePlainChatSnapshot(remoteVal))
        } else {
            if (inLocal) setOwnProp(out, k, clonePlainChatSnapshot(localVal))
        }
    }
    return out
}

function mergeChatMetadataThreeWay(
    baseMeta: Record<string, unknown>,
    localMeta: Record<string, unknown>,
    remoteMeta: Record<string, unknown>,
    idRemap: ReadonlyMap<string, string>,
): Record<string, unknown> {
    const remappedBase = clonePlainChatSnapshot(baseMeta)
    const remappedLocal = clonePlainChatSnapshot(localMeta)
    if (idRemap.size > 0) {
        remapChatMessageIdRefs(remappedBase, idRemap)
        remapChatMessageIdRefs(remappedLocal, idRemap)
    }
    const keys = new Set<string>([
        ...Object.keys(remappedBase),
        ...Object.keys(remappedLocal),
        ...Object.keys(remoteMeta),
    ])
    const merged: Record<string, unknown> = {}
    for (const k of keys) {
        if (TRANSIENT_CHAT_KEYS.has(k)) continue
        const inBase = Object.prototype.hasOwnProperty.call(remappedBase, k)
        const inLocal = Object.prototype.hasOwnProperty.call(remappedLocal, k)
        const inRemote = Object.prototype.hasOwnProperty.call(remoteMeta, k)
        const baseVal = inBase ? getOwnProp(remappedBase, k) : undefined
        const localVal = inLocal ? getOwnProp(remappedLocal, k) : undefined
        const remoteVal = inRemote ? getOwnProp(remoteMeta, k) : undefined
        const localChanged = inBase !== inLocal || (inBase && !canonicalValueEqual(baseVal, localVal))
        const remoteChanged = inBase !== inRemote || (inBase && !canonicalValueEqual(baseVal, remoteVal))

        if (!localChanged && !remoteChanged) {
            if (inRemote) setOwnProp(merged, k, clonePlainChatSnapshot(remoteVal))
        } else if (localChanged && !remoteChanged) {
            if (inLocal) setOwnProp(merged, k, clonePlainChatSnapshot(localVal))
        } else if (!localChanged && remoteChanged) {
            if (inRemote) setOwnProp(merged, k, clonePlainChatSnapshot(remoteVal))
        } else if (k === 'bookmarks' && Array.isArray(localVal) && Array.isArray(remoteVal)) {
            setOwnProp(
                merged,
                k,
                mergeStringArrayThreeWay(Array.isArray(baseVal) ? baseVal : [], localVal, remoteVal),
            )
        } else if ((k === 'bookmarkNames' || k === 'scriptstate') && isPlainRecord(localVal) && isPlainRecord(remoteVal)) {
            setOwnProp(
                merged,
                k,
                mergePlainRecordThreeWay(isPlainRecord(baseVal) ? baseVal : {}, localVal, remoteVal),
            )
        } else if (inLocal) {
            setOwnProp(merged, k, clonePlainChatSnapshot(localVal))
        }
    }
    return merged
}

function applyMetadataToLiveChat(
    liveChat: any,
    nextMeta: Record<string, unknown>,
    prevKeys: Iterable<string>,
): void {
    for (const k of Object.keys(nextMeta)) {
        const val = clonePlainChatSnapshot(getOwnProp(nextMeta, k))
        if (k === '__proto__') {
            setOwnProp(liveChat, k, val)
        } else {
            liveChat[k] = val
        }
    }
    for (const k of prevKeys) {
        if (TRANSIENT_CHAT_KEYS.has(k)) continue
        if (!Object.prototype.hasOwnProperty.call(nextMeta, k) && Object.prototype.hasOwnProperty.call(liveChat, k)) {
            delete liveChat[k]
        }
    }
}

/**
 * Deep structural value equality between a potentially reactive/mutable live
 * value and an immutable plain snapshot value produced by clonePlainChatSnapshot.
 * Zero allocations: unchanged JS strings compare in O(1) pointer equality in V8.
 * Guarantees that ANY in-place mutation (msg.data, msg.saying, msg.time,
 * msg.generationInfo.stageTiming, msg.chatId, __proto__, extra keys) returns false.
 */
function deepEqualLiveToPlainSnapshot(live: unknown, plain: unknown): boolean {
    if (Object.is(live, plain)) return true
    if (live === null || plain === null || typeof live !== 'object' || typeof plain !== 'object') {
        return false
    }
    if (live instanceof Date) {
        return plain instanceof Date && Object.is(live.getTime(), plain.getTime())
    }
    if (live instanceof Uint8Array) {
        if (!(plain instanceof Uint8Array) || live.byteLength !== plain.byteLength) return false
        for (let i = 0; i < live.byteLength; i++) {
            if (live[i] !== plain[i]) return false
        }
        return true
    }
    if (live instanceof RegExp || live instanceof Error) {
        return !(plain instanceof Date) && !(plain instanceof Uint8Array)
            && !Array.isArray(plain) && Object.keys(plain as object).length === 0
    }
    if (Array.isArray(live)) {
        if (!Array.isArray(plain) || live.length !== plain.length) return false
        for (let i = 0; i < live.length; i++) {
            if (!deepEqualLiveToPlainSnapshot(live[i], plain[i])) return false
        }
        return true
    }
    if (Array.isArray(plain) || plain instanceof Date || plain instanceof Uint8Array) return false
    const liveObj = live as Record<string, unknown>
    const plainObj = plain as Record<string, unknown>
    let liveSerializableCount = 0
    for (const k of Object.keys(liveObj)) {
        const lv = getOwnProp(liveObj, k)
        if (lv === undefined) continue
        const t = typeof lv
        if (t === 'function' || t === 'symbol' || t === 'bigint') continue
        liveSerializableCount++
        if (!Object.prototype.hasOwnProperty.call(plainObj, k)) return false
        if (!deepEqualLiveToPlainSnapshot(lv, getOwnProp(plainObj, k))) return false
    }
    return liveSerializableCount === Object.keys(plainObj).length
}

function ensureMessageChatIds(
    liveMessages: any[],
    initialLocalBase?: readonly string[],
    baseMessages?: readonly any[],
): { localBase: string[] | undefined; baseMessages: any[] | undefined } {
    let effLocalBase: string[] | undefined = initialLocalBase as string[] | undefined
    let copiedLocalBase = false
    let effBaseMessages: any[] | undefined = baseMessages as any[] | undefined
    let copiedBaseMessages = false
    for (let i = 0; i < liveMessages.length; i++) {
        const m = liveMessages[i]
        if (!m || typeof m !== 'object' || Array.isArray(m)) continue
        if (typeof m.chatId === 'string' && m.chatId.length > 0) continue
        const oldFp = effLocalBase && i < effLocalBase.length ? messageFingerprint(m) : null
        const newId = generateMessageChatId()
        try {
            m.chatId = newId
        } catch {
            // Frozen or non-extensible message in a synthetic caller; clone-and-replace later handles snapshot.
        }
        const newFp = messageFingerprint(m)
        if (effLocalBase && i < effLocalBase.length && oldFp !== null && oldFp === effLocalBase[i]) {
            if (!copiedLocalBase) {
                effLocalBase = [...effLocalBase]
                copiedLocalBase = true
            }
            effLocalBase[i] = newFp
        }
        if (effBaseMessages && i < effBaseMessages.length) {
            const bm = effBaseMessages[i]
            if (bm && typeof bm === 'object' && (!bm.chatId || typeof bm.chatId !== 'string')) {
                const baseOldFp = messageFingerprint(bm)
                if (oldFp !== null && baseOldFp === oldFp) {
                    if (!copiedBaseMessages) {
                        effBaseMessages = effBaseMessages.slice()
                        copiedBaseMessages = true
                    }
                    const bmClone = clonePlainChatSnapshot(bm)
                    try { bmClone.chatId = newId } catch {}
                    effBaseMessages[i] = bmClone
                }
            }
        }
    }
    return { localBase: effLocalBase, baseMessages: effBaseMessages }
}

function buildMergeKeys(msgs: readonly any[], fps?: readonly string[]): string[] {
    const resolvedFps = fps ?? messageFingerprints(msgs)
    const idCounts = new Map<string, number>()
    const fpCounts = new Map<string, number>()
    for (let i = 0; i < msgs.length; i++) {
        const m = msgs[i]
        const id = m && typeof m.chatId === 'string' ? m.chatId : ''
        if (id) idCounts.set(id, (idCounts.get(id) ?? 0) + 1)
        const fp = resolvedFps[i]
        if (fp) fpCounts.set(fp, (fpCounts.get(fp) ?? 0) + 1)
    }
    return msgs.map((m, idx) => {
        const id = m && typeof m.chatId === 'string' ? m.chatId : ''
        if (id && idCounts.get(id) === 1) return `id:${id}`
        const fp = resolvedFps[idx]
        if (fp && fpCounts.get(fp) === 1) return `fp:${fp}`
        return `idx:${idx}`
    })
}

function cloneWithoutOwnKey(obj: Record<string, unknown>, omitKey: string): Record<string, unknown> {
    const out: Record<string, unknown> = {}
    for (const k of Object.keys(obj)) {
        if (k === omitKey) continue
        const prop = k === '__proto__' ? Object.getOwnPropertyDescriptor(obj, k)?.value : obj[k]
        if (prop === undefined) continue
        Object.defineProperty(out, k, {
            value: prop,
            writable: true,
            enumerable: true,
            configurable: true,
        })
    }
    return out
}

function collectRawVariantFingerprints(msg: any): { contentFp: string; variants: string[] } | null {
    if (!msg || typeof msg !== 'object' || Array.isArray(msg)) return null
    const withoutId = cloneWithoutOwnKey(msg as Record<string, unknown>, 'chatId')
    const contentFp = messageFingerprints([withoutId])[0]
    Object.defineProperty(withoutId, 'chatId', {
        value: '',
        writable: true,
        enumerable: true,
        configurable: true,
    })
    const fpEmpty = messageFingerprints([withoutId])[0]
    withoutId.chatId = null
    const fpNull = messageFingerprints([withoutId])[0]
    return {
        contentFp,
        variants: Array.from(new Set([contentFp, fpEmpty, fpNull])),
    }
}

function rawMatchesWithoutChatId(msg: any, expectedRawFp: string): boolean {
    if (!msg || typeof msg !== 'object' || Array.isArray(msg)) return false
    const withoutId = cloneWithoutOwnKey(msg as Record<string, unknown>, 'chatId')
    if (messageFingerprints([withoutId])[0] === expectedRawFp) return true
    for (const fallbackId of ['', null]) {
        const variant = cloneWithoutOwnKey(withoutId, '')
        Object.defineProperty(variant, 'chatId', {
            value: fallbackId,
            writable: true,
            enumerable: true,
            configurable: true,
        })
        if (messageFingerprints([variant])[0] === expectedRawFp) return true
    }
    return false
}

function remapChatMessageIdRefs(target: any, idRemap: ReadonlyMap<string, string>): void {
    if (!target || typeof target !== 'object' || idRemap.size === 0) return

    if (Array.isArray(target.bookmarks)) {
        const nextBookmarks: string[] = []
        const seen = new Set<string>()
        let changed = false
        for (const entry of target.bookmarks) {
            if (typeof entry !== 'string') continue
            const mapped = idRemap.get(entry) ?? entry
            if (mapped !== entry) changed = true
            if (!seen.has(mapped)) {
                seen.add(mapped)
                nextBookmarks.push(mapped)
            } else {
                changed = true
            }
        }
        if (changed) {
            target.bookmarks = nextBookmarks
        }
    }

    if (target.bookmarkNames && typeof target.bookmarkNames === 'object' && !Array.isArray(target.bookmarkNames)) {
        const namesObj = target.bookmarkNames as Record<string, unknown>
        const keys = Object.keys(namesObj)
        if (keys.some((k) => idRemap.has(k))) {
            const rebuilt: Record<string, unknown> = {}
            for (const k of keys) {
                const nextKey = idRemap.get(k) ?? k
                const val = k === '__proto__' ? Object.getOwnPropertyDescriptor(namesObj, k)?.value : namesObj[k]
                if (nextKey !== k && Object.prototype.hasOwnProperty.call(namesObj, nextKey)) continue
                Object.defineProperty(rebuilt, nextKey, {
                    value: val,
                    writable: true,
                    enumerable: true,
                    configurable: true,
                })
            }
            target.bookmarkNames = rebuilt
        }
    }

    const summaries = target.hypaV3Data?.summaries
    if (Array.isArray(summaries)) {
        for (const summary of summaries) {
            if (!Array.isArray(summary?.chatMemos)) continue
            let changed = false
            const mapped = summary.chatMemos.map((id: unknown) => {
                if (typeof id === 'string' && idRemap.has(id)) {
                    changed = true
                    return idRemap.get(id)!
                }
                return id
            })
            if (changed) {
                summary.chatMemos = mapped
            }
        }
    }
}

function hasCrossBoundaryGeneratedIdCollision(
    prefixMsgs: readonly any[],
    prefixRawFps: readonly string[] | undefined,
    prefixLocalFps: readonly string[] | undefined,
    suffixMsgs: readonly any[],
    suffixRawFps: readonly string[] | undefined,
    suffixLocalFps: readonly string[],
): boolean {
    const prefixIds = new Set<string>()
    const prefixGeneratedIds = new Set<string>()
    for (let i = 0; i < prefixMsgs.length; i++) {
        const m = prefixMsgs[i]
        const id = m && typeof m.chatId === 'string' ? m.chatId : ''
        if (!id) continue
        prefixIds.add(id)
        if (prefixRawFps && prefixLocalFps && prefixRawFps[i] !== prefixLocalFps[i]) {
            prefixGeneratedIds.add(id)
        }
    }
    if (prefixIds.size === 0) return false
    for (let i = 0; i < suffixMsgs.length; i++) {
        const m = suffixMsgs[i]
        const id = m && typeof m.chatId === 'string' ? m.chatId : ''
        if (!id || !prefixIds.has(id)) continue
        if (!suffixRawFps || suffixRawFps[i] !== suffixLocalFps[i] || prefixGeneratedIds.has(id)) {
            return true
        }
    }
    return false
}

function collectUnresolvedMessageIdRefs(meta: Record<string, unknown>, missingIds: ReadonlySet<string>): string[] {
    const found = new Set<string>()
    if (Array.isArray(meta.bookmarks)) {
        for (const id of meta.bookmarks) {
            if (typeof id === 'string' && missingIds.has(id)) found.add(id)
        }
    }
    if (isPlainRecord(meta.bookmarkNames)) {
        for (const key of Object.keys(meta.bookmarkNames)) {
            if (missingIds.has(key)) found.add(key)
        }
    }
    const summaries = (meta.hypaV3Data as any)?.summaries
    if (Array.isArray(summaries)) {
        for (const summary of summaries) {
            if (!Array.isArray(summary?.chatMemos)) continue
            for (const memoId of summary.chatMemos) {
                if (typeof memoId === 'string' && missingIds.has(memoId)) found.add(memoId)
            }
        }
    }
    return [...found]
}

function assertNoUnresolvedEphemeralRefs(
    mergedMeta: Record<string, unknown>,
    mergedDisplay: readonly any[],
    unmappedEphemeralIds: ReadonlySet<string>,
    chaId: string,
    chatId: string,
): void {
    if (unmappedEphemeralIds.size === 0) return
    const presentIds = new Set<string>()
    for (const msg of mergedDisplay) {
        if (msg && typeof msg.chatId === 'string' && msg.chatId) presentIds.add(msg.chatId)
    }
    const missing = new Set<string>()
    for (const id of unmappedEphemeralIds) {
        if (!presentIds.has(id)) missing.add(id)
    }
    if (missing.size > 0) {
        const missingRefIds = collectUnresolvedMessageIdRefs(mergedMeta, missing)
        if (missingRefIds.length > 0) {
            throw new ChatDeltaConflictError(
                'unresolved-ref',
                'Chat delta save conflict: unresolved reference to unpersisted imported message ID',
                { chaId, chatId, missingRefIds },
            )
        }
    }
}

function applyIdRemapToMsgs(msgs: readonly any[], idRemap?: ReadonlyMap<string, string>): any[] {
    if (!idRemap || idRemap.size === 0) return msgs as any[]
    let changed = false
    const out = msgs.map((m) => {
        if (m && typeof m === 'object' && typeof m.chatId === 'string' && idRemap.has(m.chatId)) {
            changed = true
            const cloned = clonePlainChatSnapshot(m)
            cloned.chatId = idRemap.get(m.chatId)!
            return cloned
        }
        return m
    })
    return changed ? out : (msgs as any[])
}

function threeWayMergeMessages(
    baseMsgs: readonly any[],
    baseFps: readonly string[],
    remoteMsgs: readonly any[],
    localMsgs: readonly any[],
    localFps: readonly string[],
    rejectConflictingAdditions = false,
    preserveBothOnConflictingAddition = false,
    conflictContext?: { chaId: string; chatId: string },
): any[] {
    const remoteFps = messageFingerprints(remoteMsgs)
    if (rejectConflictingAdditions) {
        const chaId = conflictContext?.chaId ?? ''
        const chatId = conflictContext?.chatId ?? ''
        const baseIds = new Set<string>()
        for (const bm of baseMsgs) {
            if (bm && typeof bm.chatId === 'string' && bm.chatId) baseIds.add(bm.chatId)
        }
        const remoteAddedById = new Map<string, string>()
        const remoteConflictIds = new Set<string>()
        for (let i = 0; i < remoteMsgs.length; i++) {
            const rm = remoteMsgs[i]
            const rid = rm && typeof rm.chatId === 'string' ? rm.chatId : ''
            if (!rid || baseIds.has(rid)) continue
            const prev = remoteAddedById.get(rid)
            if (prev !== undefined && prev !== remoteFps[i]) {
                remoteConflictIds.add(rid)
            }
            remoteAddedById.set(rid, remoteFps[i])
        }
        if (remoteConflictIds.size > 0) {
            throw new ChatDeltaConflictError(
                'conflicting-append',
                'Chat delta save conflict: conflicting message ID on concurrent append',
                { chaId, chatId, conflictIds: [...remoteConflictIds] },
            )
        }
        const localConflictIds = new Set<string>()
        for (let i = 0; i < localMsgs.length; i++) {
            const lm = localMsgs[i]
            const lid = lm && typeof lm.chatId === 'string' ? lm.chatId : ''
            if (!lid || baseIds.has(lid)) continue
            const remoteAddedFp = remoteAddedById.get(lid)
            if (remoteAddedFp !== undefined && remoteAddedFp !== localFps[i]) {
                localConflictIds.add(lid)
            }
        }
        if (localConflictIds.size > 0) {
            throw new ChatDeltaConflictError(
                'conflicting-append',
                'Chat delta save conflict: conflicting message ID on concurrent append',
                { chaId, chatId, conflictIds: [...localConflictIds] },
            )
        }
    }
    const baseKeys = buildMergeKeys(baseMsgs, baseFps)
    const remoteKeys = buildMergeKeys(remoteMsgs, remoteFps)
    const localKeys = buildMergeKeys(localMsgs, localFps)

    const baseByKey = new Map<string, { msg: any; fp: string }>()
    for (let i = 0; i < baseMsgs.length; i++) {
        baseByKey.set(baseKeys[i], { msg: baseMsgs[i], fp: baseFps[i] })
    }
    const localByKey = new Map<string, { msg: any; fp: string }>()
    for (let i = 0; i < localMsgs.length; i++) {
        localByKey.set(localKeys[i], { msg: localMsgs[i], fp: localFps[i] })
    }

    const baseKeySet = new Set<string>(baseKeys)
    const remoteKeySet = new Set<string>(remoteKeys)
    const localKeySet = new Set<string>(localKeys)
    const expectedSharedBase = baseKeys.filter((k) => remoteKeySet.has(k) && localKeySet.has(k))
    const commonRemoteBase = remoteKeys.filter((k) => baseKeySet.has(k) && localKeySet.has(k))
    const commonLocalBase = localKeys.filter((k) => baseKeySet.has(k) && remoteKeySet.has(k))
    const remoteReordered = commonRemoteBase.some((k, i) => k !== expectedSharedBase[i])
    const localReordered = commonLocalBase.some((k, i) => k !== expectedSharedBase[i])

    if (localReordered && !remoteReordered) {
        const remoteByKey = new Map<string, { msg: any; fp: string }>()
        for (let i = 0; i < remoteMsgs.length; i++) {
            remoteByKey.set(remoteKeys[i], { msg: remoteMsgs[i], fp: remoteFps[i] })
        }
        const remoteInsertBefore = new Map<string, any[]>()
        const trailingRemoteOnly: any[] = []
        for (let i = 0; i < remoteMsgs.length; i++) {
            const k = remoteKeys[i]
            if (localKeySet.has(k)) continue
            const b = baseByKey.get(k)
            if (b && remoteFps[i] === b.fp) continue
            let anchor: string | null = null
            for (let j = i + 1; j < remoteKeys.length; j++) {
                if (localKeySet.has(remoteKeys[j])) {
                    anchor = remoteKeys[j]
                    break
                }
            }
            const clonedRemote = clonePlainChatSnapshot(remoteMsgs[i])
            if (anchor !== null) {
                const bucket = remoteInsertBefore.get(anchor)
                if (bucket) bucket.push(clonedRemote)
                else remoteInsertBefore.set(anchor, [clonedRemote])
            } else {
                trailingRemoteOnly.push(clonedRemote)
            }
        }

        const reorderedResult: any[] = []
        for (let i = 0; i < localMsgs.length; i++) {
            const k = localKeys[i]
            const before = remoteInsertBefore.get(k)
            if (before) {
                for (const item of before) reorderedResult.push(item)
            }
            const lMsg = localMsgs[i]
            const lFp = localFps[i]
            const b = baseByKey.get(k)
            const r = remoteByKey.get(k)
            if (!r) {
                if (b && lFp === b.fp) continue
                reorderedResult.push(lMsg)
                continue
            }
            const remoteChanged = !b || r.fp !== b.fp
            const localChanged = !b || lFp !== b.fp
            if (!b && r.fp !== lFp && preserveBothOnConflictingAddition) {
                reorderedResult.push(clonePlainChatSnapshot(r.msg))
                reorderedResult.push(lMsg)
            } else if (localChanged && !remoteChanged) {
                reorderedResult.push(lMsg)
            } else if (!localChanged && remoteChanged) {
                reorderedResult.push(clonePlainChatSnapshot(r.msg))
            } else {
                reorderedResult.push(lMsg)
            }
        }
        for (const item of trailingRemoteOnly) {
            reorderedResult.push(item)
        }
        return reorderedResult
    }

    const insertBefore = new Map<string, any[]>()
    const trailingLocalOnly: any[] = []
    for (let i = 0; i < localMsgs.length; i++) {
        const k = localKeys[i]
        if (remoteKeySet.has(k)) continue
        const b = baseByKey.get(k)
        if (b && localFps[i] === b.fp) continue
        let anchor: string | null = null
        for (let j = i + 1; j < localKeys.length; j++) {
            if (remoteKeySet.has(localKeys[j])) {
                anchor = localKeys[j]
                break
            }
        }
        if (anchor !== null) {
            const bucket = insertBefore.get(anchor)
            if (bucket) bucket.push(localMsgs[i])
            else insertBefore.set(anchor, [localMsgs[i]])
        } else {
            trailingLocalOnly.push(localMsgs[i])
        }
    }

    const result: any[] = []

    for (let i = 0; i < remoteMsgs.length; i++) {
        const k = remoteKeys[i]
        const before = insertBefore.get(k)
        if (before) {
            for (const item of before) result.push(item)
        }
        const rMsg = remoteMsgs[i]
        const rFp = remoteFps[i]
        const b = baseByKey.get(k)
        const l = localByKey.get(k)
        const remoteChanged = !b || rFp !== b.fp
        if (!l) {
            // Locally deleted and remotely untouched -> keep deletion; otherwise adopt remote add/edit.
            if (b && !remoteChanged) continue
            result.push(clonePlainChatSnapshot(rMsg))
            continue
        }
        const localChanged = !b || l.fp !== b.fp
        if (!b && rFp !== l.fp && preserveBothOnConflictingAddition) {
            result.push(clonePlainChatSnapshot(rMsg))
            result.push(l.msg)
        } else if (localChanged && !remoteChanged) {
            result.push(l.msg)
        } else if (!localChanged && remoteChanged) {
            result.push(clonePlainChatSnapshot(rMsg))
        } else {
            // Unchanged on both sides, or same-message conflict -> preserve user's live state.
            result.push(l.msg)
        }
    }

    for (const item of trailingLocalOnly) {
        result.push(item)
    }

    return result
}

async function reconcileLiveChatMessages(
    liveChat: Chat,
    snapshotMsgs: readonly any[],
    snapshotFps: readonly string[],
    mergedMessages: any[],
    snapshotMeta: Record<string, unknown>,
    mergedMeta: Record<string, unknown>,
    onReconcile?: (apply: () => void) => void | Promise<void>,
    msgIdRemap?: ReadonlyMap<string, string>,
    refIdRemap?: ReadonlyMap<string, string>,
): Promise<Map<string, string>> {
    const liveMsgs = Array.isArray(liveChat.message) ? liveChat.message : []
    const effSnapshotMsgs = applyIdRemapToMsgs(snapshotMsgs, msgIdRemap)
    const effSnapshotFps = msgIdRemap && msgIdRemap.size > 0 ? messageFingerprints(effSnapshotMsgs) : snapshotFps
    const effLiveMsgs = applyIdRemapToMsgs(liveMsgs, msgIdRemap)
    const effLiveFps = msgIdRemap && msgIdRemap.size > 0 ? messageFingerprints(effLiveMsgs) : messageFingerprints(liveMsgs)

    const remappedSnapshotMeta = clonePlainChatSnapshot(snapshotMeta)
    const liveMeta = extractChatMetadata(liveChat)
    if (refIdRemap && refIdRemap.size > 0) {
        remapChatMessageIdRefs(remappedSnapshotMeta, refIdRemap)
        remapChatMessageIdRefs(liveMeta, refIdRemap)
    }
    const reconciledMeta = mergeChatMetadataThreeWay(remappedSnapshotMeta, liveMeta, mergedMeta, new Map())
    const metaMatchesMerged = canonicalValueEqual(reconciledMeta, mergedMeta)
    const liveMetaKeys = Object.keys(liveMeta)

    const mergedFps = messageFingerprints(mergedMessages)
    const snapshotIds = new Set<string>()
    for (const sm of effSnapshotMsgs) {
        if (sm && typeof sm.chatId === 'string' && sm.chatId) snapshotIds.add(sm.chatId)
    }
    const mergedById = new Map<string, { msg: any; fp: string }>()
    for (let i = 0; i < mergedMessages.length; i++) {
        const mm = mergedMessages[i]
        const mid = mm && typeof mm.chatId === 'string' ? mm.chatId : ''
        if (mid) mergedById.set(mid, { msg: mm, fp: mergedFps[i] })
    }
    const conflictingLateAdditions = new Map<string, string>()

    const prefixIntact = effLiveFps.length >= effSnapshotFps.length
        && effSnapshotFps.every((fp, i) => effLiveFps[i] === fp)
    let reconciledMessages: any[]
    let msgsMatchMerged: boolean
    if (prefixIntact) {
        const trailingLocal = effLiveMsgs.slice(effSnapshotFps.length)
        const trailingLocalFps = effLiveFps.slice(effSnapshotFps.length)
        const filteredTrailing: any[] = []
        for (let i = 0; i < trailingLocal.length; i++) {
            const lm = trailingLocal[i]
            const lid = lm && typeof lm.chatId === 'string' ? lm.chatId : ''
            if (lid && mergedById.has(lid)) {
                const ack = mergedById.get(lid)!
                if (ack.fp === trailingLocalFps[i]) {
                    continue
                }
                conflictingLateAdditions.set(lid, ack.fp)
            }
            filteredTrailing.push(lm)
        }
        reconciledMessages = clonePlainChatSnapshot(mergedMessages).concat(filteredTrailing)
        msgsMatchMerged = filteredTrailing.length === 0 && conflictingLateAdditions.size === 0
    } else {
        for (let i = 0; i < effLiveMsgs.length; i++) {
            const lm = effLiveMsgs[i]
            const lid = lm && typeof lm.chatId === 'string' ? lm.chatId : ''
            if (!lid || snapshotIds.has(lid)) continue
            const ack = mergedById.get(lid)
            if (ack && ack.fp !== effLiveFps[i]) {
                conflictingLateAdditions.set(lid, ack.fp)
            }
        }
        reconciledMessages = threeWayMergeMessages(
            effSnapshotMsgs,
            effSnapshotFps,
            mergedMessages,
            effLiveMsgs,
            effLiveFps,
            false,
            true,
        )
        const reconciledFps = messageFingerprints(reconciledMessages)
        msgsMatchMerged = conflictingLateAdditions.size === 0
            && reconciledFps.length === mergedFps.length
            && reconciledFps.every((fp, i) => fp === mergedFps[i])
    }

    const applyReconciled = () => {
        liveChat.message = reconciledMessages
        applyMetadataToLiveChat(liveChat, reconciledMeta, liveMetaKeys)
    }
    if (msgsMatchMerged && metaMatchesMerged && onReconcile) {
        await onReconcile(applyReconciled)
    } else {
        applyReconciled()
    }
    return conflictingLateAdditions
}

export function createChatDeltaSync(
    transport: ChatDeltaTransport,
    copies: ChatCopyStore,
    options?: ChatDeltaSyncOptions,
) {
    const serverFingerprints = new Map<string, string[]>()
    const localBaseFingerprints = new Map<string, string[]>()
    const serverMetaFingerprints = new Map<string, string>()
    const baseMetadataMap = new Map<string, Record<string, unknown>>()
    const localBaseMessagesMap = new Map<string, any[]>()
    const unresolvedMissingIdsMap = new Map<string, Set<string>>()
    const conflictingLateAdditionsMap = new Map<string, Map<string, string>>()
    const lastSavedDigestMap = new Map<string, {
        digest: string
        hasPlaceholder: boolean
        placeholder: unknown
        hasIsStreaming: boolean
        isStreaming: unknown
        hasOptMode: boolean
        optMode: unknown
    }>()
    const baseLru = new Set<string>()
    const maxInMemoryBases = Math.max(1, options?.maxInMemoryBases ?? CACHE_MAX_ENTRIES)
    const MAX_UNRESOLVED_MISSING_KEYS = 256

    // Saves of one chat run one at a time, in call order: autosave, job
    // recovery and plugin writes all save through here, and a slower earlier
    // request finishing last would replace the newer chat on the server.
    // With nothing in flight a save starts at once, so its content is taken
    // at the call as before.
    const saveQueues = new Map<string, Promise<unknown>>()

    function captureTransientFlags(chat: any) {
        const isObj = Boolean(chat && typeof chat === 'object')
        const hasPlaceholder = isObj && Object.prototype.hasOwnProperty.call(chat, '_placeholder')
        const hasIsStreaming = isObj && Object.prototype.hasOwnProperty.call(chat, 'isStreaming')
        const hasOptMode = isObj && Object.prototype.hasOwnProperty.call(chat, 'activeStreamingDisplayOptimizationMode')
        return {
            hasPlaceholder,
            placeholder: hasPlaceholder ? chat._placeholder : undefined,
            hasIsStreaming,
            isStreaming: hasIsStreaming ? chat.isStreaming : undefined,
            hasOptMode,
            optMode: hasOptMode ? chat.activeStreamingDisplayOptimizationMode : undefined,
        }
    }

    function transientFlagsEqual(
        a: {
            hasPlaceholder: boolean
            placeholder: unknown
            hasIsStreaming: boolean
            isStreaming: unknown
            hasOptMode: boolean
            optMode: unknown
        },
        chat: any,
    ): boolean {
        const b = captureTransientFlags(chat)
        return a.hasPlaceholder === b.hasPlaceholder && Object.is(a.placeholder, b.placeholder)
            && a.hasIsStreaming === b.hasIsStreaming && Object.is(a.isStreaming, b.isStreaming)
            && a.hasOptMode === b.hasOptMode && Object.is(a.optMode, b.optMode)
    }

    function touchBaseLru(key: string): void {
        baseLru.delete(key)
        baseLru.add(key)
        if (baseLru.size <= maxInMemoryBases) return
        for (const candidate of baseLru) {
            if (baseLru.size <= maxInMemoryBases) break
            if (candidate === key) continue
            if (saveQueues.has(candidate) || conflictingLateAdditionsMap.has(candidate)) continue
            baseLru.delete(candidate)
            serverFingerprints.delete(candidate)
            localBaseFingerprints.delete(candidate)
            serverMetaFingerprints.delete(candidate)
            baseMetadataMap.delete(candidate)
            localBaseMessagesMap.delete(candidate)
            lastSavedDigestMap.delete(candidate)
        }
    }

    function pruneUnresolvedMissingIds(activeKey: string): void {
        if (unresolvedMissingIdsMap.size <= MAX_UNRESOLVED_MISSING_KEYS) return
        for (const candidate of unresolvedMissingIdsMap.keys()) {
            if (unresolvedMissingIdsMap.size <= MAX_UNRESOLVED_MISSING_KEYS) break
            if (
                candidate === activeKey
                || saveQueues.has(candidate)
                || conflictingLateAdditionsMap.has(candidate)
                || baseLru.has(candidate)
            ) {
                continue
            }
            unresolvedMissingIdsMap.delete(candidate)
        }
    }

    function assertNoUnresolvedConflictingLateAdditions(
        key: string,
        chaId: string,
        chatId: string,
        msgs: readonly any[],
        fps: readonly string[],
    ): void {
        const conflicts = conflictingLateAdditionsMap.get(key)
        if (!conflicts || conflicts.size === 0) return
        const conflictIds: string[] = []
        for (const [conflictId, acknowledgedFp] of conflicts.entries()) {
            const matchIndices: number[] = []
            for (let i = 0; i < msgs.length; i++) {
                if (msgs[i] && msgs[i].chatId === conflictId) {
                    matchIndices.push(i)
                }
            }
            if (matchIndices.length > 1 || (matchIndices.length === 1 && fps[matchIndices[0]] !== acknowledgedFp)) {
                conflictIds.push(conflictId)
            }
        }
        if (conflictIds.length > 0) {
            throw new ChatDeltaConflictError(
                'conflicting-append',
                'Chat delta save conflict: conflicting message ID on concurrent append',
                { chaId, chatId, conflictIds },
            )
        }
    }

    function recordMissingGuardIds(
        key: string,
        mergedDisplay: readonly any[],
        guardIds: ReadonlySet<string>,
        idRemap: ReadonlyMap<string, string>,
    ): void {
        if (guardIds.size === 0 && idRemap.size === 0) return
        const presentIds = new Set<string>()
        for (const msg of mergedDisplay) {
            if (msg && typeof msg.chatId === 'string' && msg.chatId) {
                presentIds.add(msg.chatId)
            }
        }
        let target = unresolvedMissingIdsMap.get(key)
        for (const id of guardIds) {
            if (!presentIds.has(id)) {
                if (!target) {
                    target = new Set<string>()
                    unresolvedMissingIdsMap.set(key, target)
                }
                target.add(id)
            }
        }
        for (const oldId of idRemap.keys()) {
            if (!presentIds.has(oldId)) {
                if (!target) {
                    target = new Set<string>()
                    unresolvedMissingIdsMap.set(key, target)
                }
                target.add(oldId)
            }
        }
        if (target) {
            pruneUnresolvedMissingIds(key)
        }
    }

    async function fetchChat(
        chaId: string,
        chatIndex: number,
        chatId: string,
        canApply?: () => boolean,
        onApply?: (chat: Chat) => void,
    ): Promise<Chat | null> {
        const key = chatCopyKey(chaId, chatId)
        let copy: Chat | null = null
        try {
            const stored = await copies.get(key)
            if (isUsableCopy(stored)) copy = stored
        } catch {
            copy = null
        }
        const copyFingerprints = copy ? messageFingerprints(copy.message) : null
        const base = copy && copyFingerprints
            ? { count: copy.message.length, fp: prefixFingerprint(copyFingerprints, copy.message.length) }
            : null

        let result = await transport.fetchChatContentDelta(chaId, chatIndex, chatId, base)
        if (!result) return null

        let isDelta = result.deltaBase !== null
            && copy !== null
            && copyFingerprints !== null
            && result.deltaBase === copy.message.length
        if (isDelta) {
            const suffixMsgs = Array.isArray(result.chat?.message) ? result.chat.message : []
            const localSuffixFps = messageFingerprints(suffixMsgs)
            if (hasCrossBoundaryGeneratedIdCollision(
                copy!.message,
                copyFingerprints!,
                copyFingerprints!,
                suffixMsgs,
                result.rawMessageFingerprints,
                localSuffixFps,
            )) {
                const fullResult = await transport.fetchChatContentDelta(chaId, chatIndex, chatId, null)
                if (!fullResult) return null
                result = fullResult
                isDelta = false
            }
        }

        let full: Chat = result.chat
        const rawChunkFps = result.rawMessageFingerprints ?? messageFingerprints(result.chat.message ?? [])
        const localChunkFps = messageFingerprints(result.chat.message ?? [])
        let serverFps: string[]
        let localFps: string[]
        if (isDelta && copy && copyFingerprints) {
            full = { ...result.chat, message: copy.message.concat(result.chat.message) }
            serverFps = copyFingerprints.concat(rawChunkFps)
            localFps = copyFingerprints.concat(localChunkFps)
        } else {
            serverFps = rawChunkFps
            localFps = localChunkFps
        }
        if (canApply && !canApply()) return null
        serverFingerprints.set(key, serverFps)
        localBaseFingerprints.set(key, localFps)
        serverMetaFingerprints.set(key, result.serverVersion?.metaFp ?? result.rawMetaFp ?? chatMetadataFingerprint(full))
        baseMetadataMap.set(key, extractChatMetadata(full))
        localBaseMessagesMap.set(key, clonePlainChatSnapshot(Array.isArray(full.message) ? full.message : []))
        lastSavedDigestMap.delete(key)
        unresolvedMissingIdsMap.delete(key)
        conflictingLateAdditionsMap.delete(key)
        touchBaseLru(key)

        if ((full.message?.length ?? 0) >= CACHE_MIN_MESSAGES) {
            // Clone now, while `full` is still a plain object (it becomes
            // reactive state once the caller applies it).
            let snapshot: Chat | null = null
            try {
                snapshot = structuredClone(full)
            } catch {
                snapshot = null
            }
            if (snapshot) void copies.put(key, snapshot).catch(() => {})
        }
        onApply?.(full)
        return full
    }

    function clearConflictTracking(
        chaId: string,
        chatId: string,
        opts?: ClearConflictTrackingOptions,
    ): void {
        const key = chatCopyKey(chaId, chatId)
        if (!opts) {
            unresolvedMissingIdsMap.delete(key)
            conflictingLateAdditionsMap.delete(key)
            return
        }
        if (opts.missingRefIds !== undefined) {
            const missing = unresolvedMissingIdsMap.get(key)
            if (missing) {
                for (const id of opts.missingRefIds) {
                    missing.delete(id)
                }
                if (missing.size === 0) {
                    unresolvedMissingIdsMap.delete(key)
                }
            }
        }
        if (opts.clearLateConflicts) {
            conflictingLateAdditionsMap.delete(key)
        } else if (opts.conflictIds !== undefined) {
            const late = conflictingLateAdditionsMap.get(key)
            if (late) {
                for (const id of opts.conflictIds) {
                    late.delete(id)
                }
                if (late.size === 0) {
                    conflictingLateAdditionsMap.delete(key)
                }
            }
        }
    }

    async function waitForIdleSave(chaId: string, chatId: string): Promise<void> {
        const key = chatCopyKey(chaId, chatId)
        while (true) {
            const inflight = saveQueues.get(key)
            if (!inflight) return
            await inflight
        }
    }

    function captureReloadGuard(chaId: string, chatId: string): () => boolean {
        const key = chatCopyKey(chaId, chatId)
        const lastSaved = lastSavedDigestMap.get(key)
        return () => !saveQueues.has(key) && lastSavedDigestMap.get(key) === lastSaved
    }

    function saveChat(
        chaId: string,
        chatIndex: number,
        chatId: string,
        chat: Chat,
        opts?: SaveChatOptions,
    ): Promise<SaveChatResult> {
        return queueChatSave(chatCopyKey(chaId, chatId), () => saveChatNow(chaId, chatIndex, chatId, chat, opts))
    }

    function queueChatSave<T>(key: string, save: () => Promise<T>): Promise<T> {
        const previous = saveQueues.get(key)
        const run = previous ? previous.then(save) : save()
        const settled = run.then(() => {}, () => {})
        saveQueues.set(key, settled)
        void settled.then(() => {
            if (saveQueues.get(key) === settled) saveQueues.delete(key)
        })
        return run
    }

    // Background changes must be computed against the stored chat on every
    // attempt. The normal save merge favors the editor's local changes.
    function updateChatFromServer(
        chaId: string,
        chatIndex: number,
        chatId: string,
        liveChat: Chat,
        update: (remote: Chat, original: Chat) => boolean,
        canApply: () => boolean,
        savedBeforeCleanup?: Chat,
    ): Promise<SaveChatResult | null> {
        const key = chatCopyKey(chaId, chatId)
        return queueChatSave(key, async () => {
            if (!canApply() || !Array.isArray(liveChat.message) || conflictingLateAdditionsMap.has(key)) return null
            const original = clonePlainChatSnapshot(liveChat)
            const originalDigest = computeClientChatBodyDigest(original)
            const liveDigest = (chat: Chat) => computeClientChatBodyDigest({
                ...chat,
                _placeholder: original._placeholder,
                isStreaming: original.isStreaming,
                activeStreamingDisplayOptimizationMode: original.activeStreamingDisplayOptimizationMode,
            })
            const syncedDigest = lastSavedDigestMap.get(key)?.digest ?? getSyncedChatBodyDigest(chaId, chatId)
            // Receipt cleanup only touches recovery markers, and already has
            // a persisted base for retaining any intervening editor changes.
            if (!savedBeforeCleanup && syncedDigest && syncedDigest !== originalDigest) return null
            let verifiedBase = Boolean(syncedDigest || savedBeforeCleanup)
            const storedMessages = localBaseMessagesMap.get(key)
            const storedRawFps = serverFingerprints.get(key)
            const storedLocalFps = localBaseFingerprints.get(key)
            // Leave the last message in the response: that's where a partial reply or edit usually lands.
            const count = (storedMessages?.length ?? 0) - 1
            const prefix = storedMessages && storedRawFps && storedLocalFps &&
                count >= CACHE_MIN_MESSAGES &&
                storedRawFps.length === storedMessages.length && storedLocalFps.length === storedMessages.length
                ? {
                    base: { count, fp: prefixFingerprint(storedRawFps, count) },
                    messages: storedMessages.slice(0, count),
                    rawFps: storedRawFps.slice(0, count),
                    localFps: storedLocalFps.slice(0, count),
                }
                : null

            for (let attempt = 0; attempt < 3; attempt++) {
                let read = await transport.fetchChatContentDelta(chaId, chatIndex, chatId, prefix?.base ?? null)
                if (read && read.deltaBase !== null) {
                    const suffix = read.chat?.message
                    const suffixFps = Array.isArray(suffix) ? messageFingerprints(suffix) : null
                    const rawFps = prefix && suffixFps && prefix.rawFps.concat(read.rawMessageFingerprints ?? suffixFps)
                    if (!prefix || read.deltaBase !== count || !suffixFps || !rawFps ||
                        rawFps.length !== count + suffixFps.length ||
                        (read.serverVersion && (read.serverVersion.count !== rawFps.length ||
                            read.serverVersion.fp !== prefixFingerprint(rawFps, rawFps.length))) ||
                        hasCrossBoundaryGeneratedIdCollision(
                            prefix.messages, prefix.rawFps, prefix.localFps, suffix, read.rawMessageFingerprints, suffixFps,
                        )) {
                        read = await transport.fetchChatContentDelta(chaId, chatIndex, chatId, null)
                    } else {
                        read = {
                            ...read,
                            deltaBase: null,
                            chat: { ...read.chat, message: clonePlainChatSnapshot(prefix.messages).concat(suffix) },
                            rawMessageFingerprints: rawFps,
                        }
                    }
                }
                if (!read || read.deltaBase !== null || !Array.isArray(read.chat?.message) ||
                    (read.chat.id && read.chat.id !== chatId) || read.chat._placeholder) return null
                if (!canApply() || (!savedBeforeCleanup && computeClientChatBodyDigest(liveChat) !== originalDigest)) return null

                const next: Chat = read.chat
                const rawFps = read.rawMessageFingerprints ?? messageFingerprints(next.message)
                if (rawFps.length !== next.message.length) return null
                const rawTotalFp = read.serverVersion?.fp ?? prefixFingerprint(rawFps, rawFps.length)
                const rawMetaFp = read.serverVersion?.metaFp ?? read.rawMetaFp ?? chatMetadataFingerprint(next)
                next.id ||= chatId
                if (!verifiedBase && liveDigest(next) !== originalDigest) return null
                verifiedBase = true

                const changed = update(next, original)
                if (changed) ensureMessageChatIds(next.message)
                const nextFps = messageFingerprints(next.message)
                const nextMeta = extractChatMetadata(next)
                let serverFps = rawFps
                let serverMetaFp = rawMetaFp
                if (changed) {
                    let shared = 0
                    while (shared < rawFps.length && shared < nextFps.length && rawFps[shared] === nextFps[shared]) shared++
                    const status = await transport.saveChatContentDelta(
                        chaId, chatIndex, chatId, { ...nextMeta, message: next.message.slice(shared) },
                        {
                            count: shared,
                            fp: shared === rawFps.length ? rawTotalFp : prefixFingerprint(rawFps, shared),
                            totalCount: read.serverVersion?.count ?? rawFps.length,
                            totalFp: rawTotalFp,
                            metaFp: rawMetaFp,
                        },
                    )
                    if (status === 'base-mismatch') continue
                    serverFps = nextFps
                    serverMetaFp = chatMetadataFingerprint(nextMeta)
                }

                if (!canApply()) {
                    // Keep the common ancestor when a committed write has yet to reach the editor.
                    if (changed && !syncedDigest && !savedBeforeCleanup) {
                        recordSyncedChatBodyDigest(chaId, chatId, originalDigest)
                    }
                    return null
                }
                const digest = liveDigest(next)
                serverFingerprints.set(key, serverFps)
                localBaseFingerprints.set(key, nextFps)
                serverMetaFingerprints.set(key, serverMetaFp)
                baseMetadataMap.set(key, nextMeta)
                localBaseMessagesMap.set(key, clonePlainChatSnapshot(next.message))
                lastSavedDigestMap.set(key, { digest, ...captureTransientFlags(original) })
                touchBaseLru(key)

                const liveMeta = { ...nextMeta }
                preserveChatStubMetadata(null, original, liveMeta)
                const onReconcile = options?.onReconcileMessages
                    ? (apply: () => void) => options.onReconcileMessages!(chaId, chatId, apply)
                    : undefined
                const mergeBase = savedBeforeCleanup ?? original
                const conflicts = await reconcileLiveChatMessages(
                    liveChat, mergeBase.message, messageFingerprints(mergeBase.message),
                    next.message, extractChatMetadata(mergeBase), liveMeta, onReconcile,
                )
                if (conflicts.size) {
                    conflictingLateAdditionsMap.set(key, conflicts)
                    options?.onLateConflict?.({ chaId, chatId, conflictIds: [...conflicts.keys()] })
                }
                return { chat: next, digest }
            }
            return null
        })
    }

    async function saveChatNow(
        chaId: string,
        chatIndex: number,
        chatId: string,
        liveChat: Chat,
        opts?: SaveChatOptions,
    ): Promise<SaveChatResult> {
        const key = chatCopyKey(chaId, chatId)
        const initialServerFps = serverFingerprints.get(key)
        const rawLocalBase = localBaseFingerprints.get(key) ?? initialServerFps
        const storedBaseMsgs = localBaseMessagesMap.get(key)
        const liveMessages = Array.isArray(liveChat?.message) ? liveChat.message : []
        const ensured = ensureMessageChatIds(liveMessages, rawLocalBase, storedBaseMsgs)
        let syncedLocalBase = ensured.localBase
        let effBaseMessages = ensured.baseMessages

        // Snapshot, fingerprints and digest baseline are all taken synchronously
        // from an immutable plain snapshot before any await so concurrent edits
        // while a request is in flight cannot contaminate the recorded digest.
        const snapshotObj: Record<string, unknown> = {}
        if (liveChat && typeof liveChat === 'object' && !Array.isArray(liveChat)) {
            const rawChat = liveChat as unknown as Record<string, unknown>
            for (const k of Object.keys(rawChat)) {
                if (k === 'message') continue
                const prop = getOwnProp(rawChat, k)
                if (prop === undefined) continue
                const t = typeof prop
                if (t === 'function' || t === 'symbol' || t === 'bigint') continue
                setOwnProp(snapshotObj, k, clonePlainChatSnapshot(prop))
            }
        }

        let snapshotMessages: any[] = []
        let snapshotFps: string[] = []
        let allMessagesReused = false
        if (Array.isArray(liveChat?.message)) {
            const canReuseBase = Boolean(
                effBaseMessages
                && syncedLocalBase
                && effBaseMessages.length === syncedLocalBase.length,
            )
            snapshotMessages = new Array(liveMessages.length)
            snapshotFps = new Array<string>(liveMessages.length)
            allMessagesReused = canReuseBase && liveMessages.length === effBaseMessages!.length
            let copiedLocalBase = false
            let copiedBaseMessages = false
            for (let i = 0; i < liveMessages.length; i++) {
                const liveMsg = liveMessages[i]
                const hasValidChatId = !liveMsg || typeof liveMsg !== 'object' || Array.isArray(liveMsg)
                    || (typeof liveMsg.chatId === 'string' && liveMsg.chatId.length > 0)
                if (canReuseBase && hasValidChatId && i < effBaseMessages!.length && deepEqualLiveToPlainSnapshot(liveMsg, effBaseMessages![i])) {
                    snapshotMessages[i] = effBaseMessages![i]
                    snapshotFps[i] = syncedLocalBase![i]
                } else {
                    allMessagesReused = false
                    const cloned = clonePlainChatSnapshot(liveMsg)
                    if (
                        cloned
                        && typeof cloned === 'object'
                        && !Array.isArray(cloned)
                        && !(typeof cloned.chatId === 'string' && cloned.chatId.length > 0)
                    ) {
                        const oldFp = syncedLocalBase && i < syncedLocalBase.length ? messageFingerprint(cloned) : null
                        const newId = generateMessageChatId()
                        cloned.chatId = newId
                        const newFp = messageFingerprint(cloned)
                        if (syncedLocalBase && i < syncedLocalBase.length && oldFp !== null && oldFp === syncedLocalBase[i]) {
                            if (!copiedLocalBase) {
                                syncedLocalBase = [...syncedLocalBase]
                                copiedLocalBase = true
                            }
                            syncedLocalBase[i] = newFp
                        }
                        if (effBaseMessages && i < effBaseMessages.length) {
                            const bm = effBaseMessages[i]
                            if (bm && typeof bm === 'object' && (!bm.chatId || typeof bm.chatId !== 'string')) {
                                if (oldFp !== null && messageFingerprint(bm) === oldFp) {
                                    if (!copiedBaseMessages) {
                                        effBaseMessages = effBaseMessages.slice()
                                        copiedBaseMessages = true
                                    }
                                    const bmClone = clonePlainChatSnapshot(bm)
                                    try { bmClone.chatId = newId } catch {}
                                    effBaseMessages[i] = bmClone
                                }
                            }
                        }
                        snapshotMessages[i] = cloned
                        snapshotFps[i] = newFp
                    } else {
                        snapshotMessages[i] = cloned
                        snapshotFps[i] = messageFingerprint(cloned)
                    }
                }
            }
            setOwnProp(snapshotObj, 'message', snapshotMessages)
        } else if (liveChat && typeof liveChat === 'object' && Object.prototype.hasOwnProperty.call(liveChat, 'message')) {
            const prop = getOwnProp(liveChat as unknown as Record<string, unknown>, 'message')
            if (prop !== undefined) {
                const t = typeof prop
                if (t !== 'function' && t !== 'symbol' && t !== 'bigint') {
                    setOwnProp(snapshotObj, 'message', clonePlainChatSnapshot(prop))
                }
            }
        }
        const snapshot = snapshotObj as unknown as Chat
        const snapshotMeta = extractChatMetadata(snapshot)
        const initialBaseMeta = baseMetadataMap.get(key) ?? snapshotMeta
        const persistedMissing = unresolvedMissingIdsMap.get(key)
        const preSaveMissingGuard = new Set<string>()
        if (persistedMissing) {
            for (const id of persistedMissing) preSaveMissingGuard.add(id)
        }
        if (effBaseMessages) {
            for (const bm of effBaseMessages) {
                if (bm && typeof bm.chatId === 'string' && bm.chatId) {
                    preSaveMissingGuard.add(bm.chatId)
                }
            }
        }
        if (preSaveMissingGuard.size > 0) {
            assertNoUnresolvedEphemeralRefs(snapshotMeta, snapshotMessages, preSaveMissingGuard, chaId, chatId)
        }
        assertNoUnresolvedConflictingLateAdditions(key, chaId, chatId, snapshotMessages, snapshotFps)

        const makeResultChat = (): Chat => (
            opts?.skipResultChat
                ? snapshot
                : ({ ...snapshot, message: clonePlainChatSnapshot(snapshotMessages) } as Chat)
        )

        const metaMatchesBase = baseMetadataMap.has(key) && deepEqualLiveToPlainSnapshot(snapshotMeta, initialBaseMeta)
        if (opts?.skipIfDigestMatches) {
            const lastSaved = lastSavedDigestMap.get(key)
            if (
                allMessagesReused
                && metaMatchesBase
                && lastSaved
                && lastSaved.digest === opts.skipIfDigestMatches
                && transientFlagsEqual(lastSaved, snapshot)
            ) {
                touchBaseLru(key)
                return { chat: makeResultChat(), digest: lastSaved.digest, skipped: true }
            }
        }

        const snapshotDigest = computeClientChatBodyDigest(snapshot)
        if (opts?.skipIfDigestMatches && snapshotDigest === opts.skipIfDigestMatches) {
            if (allMessagesReused && metaMatchesBase) {
                lastSavedDigestMap.set(key, { digest: snapshotDigest, ...captureTransientFlags(snapshot) })
                touchBaseLru(key)
            }
            return { chat: makeResultChat(), digest: snapshotDigest, skipped: true }
        }

        if (!initialServerFps || !syncedLocalBase) {
            await transport.saveChatContentDelta(chaId, chatIndex, chatId, snapshot, null)
            serverFingerprints.set(key, snapshotFps)
            localBaseFingerprints.set(key, snapshotFps)
            serverMetaFingerprints.set(key, chatMetadataFingerprint(snapshot))
            baseMetadataMap.set(key, snapshotMeta)
            localBaseMessagesMap.set(key, snapshotMessages)
            lastSavedDigestMap.set(key, { digest: snapshotDigest, ...captureTransientFlags(snapshot) })
            touchBaseLru(key)
            return { chat: makeResultChat(), digest: snapshotDigest }
        }

        let localShared = 0
        const maxLocal = Math.min(syncedLocalBase.length, snapshotFps.length)
        while (localShared < maxLocal && syncedLocalBase[localShared] === snapshotFps[localShared]) localShared++

        let rawShared = 0
        const maxRaw = Math.min(initialServerFps.length, snapshotFps.length)
        while (rawShared < maxRaw && initialServerFps[rawShared] === snapshotFps[rawShared]) rawShared++

        const localMetaOnly = localShared === syncedLocalBase.length && snapshotFps.length === syncedLocalBase.length
        const hasUnpersistedNormalization = initialServerFps.length !== syncedLocalBase.length || rawShared < localShared
        const isMetaOnly = localMetaOnly && !hasUnpersistedNormalization
        const clientExtendedBase = localShared === syncedLocalBase.length && snapshotFps.length >= syncedLocalBase.length
        const initialServerTotalCount = initialServerFps.length
        const initialServerTotalFp = prefixFingerprint(initialServerFps, initialServerTotalCount)
        const initialServerMetaFp = serverMetaFingerprints.get(key)
        const firstShared = Math.min(localShared, rawShared)

        const firstOutcome = await transport.saveChatContentDelta(
            chaId,
            chatIndex,
            chatId,
            { ...snapshot, message: isMetaOnly ? [] : snapshotMessages.slice(firstShared) },
            isMetaOnly
                ? {
                    count: initialServerTotalCount,
                    fp: initialServerTotalFp,
                    totalCount: initialServerTotalCount,
                    totalFp: initialServerTotalFp,
                    ...(initialServerMetaFp ? { metaFp: initialServerMetaFp } : {}),
                }
                : {
                    count: firstShared,
                    fp: prefixFingerprint(initialServerFps, firstShared),
                    totalCount: initialServerTotalCount,
                    totalFp: initialServerTotalFp,
                    ...(initialServerMetaFp ? { metaFp: initialServerMetaFp } : {}),
                },
        )
        if (firstOutcome === 'ok') {
            conflictingLateAdditionsMap.delete(key)
            if (effBaseMessages && effBaseMessages.length > 0) {
                const prevBaseIds = new Set<string>()
                for (const bm of effBaseMessages) {
                    if (bm && typeof bm.chatId === 'string' && bm.chatId) {
                        prevBaseIds.add(bm.chatId)
                    }
                }
                recordMissingGuardIds(
                    key,
                    isMetaOnly ? effBaseMessages : snapshotMessages,
                    prevBaseIds,
                    new Map(),
                )
            }
            if (isMetaOnly) {
                serverFingerprints.set(key, initialServerFps)
                localBaseFingerprints.set(key, syncedLocalBase)
                if (effBaseMessages && effBaseMessages !== storedBaseMsgs) {
                    localBaseMessagesMap.set(key, effBaseMessages)
                }
            } else {
                serverFingerprints.set(key, initialServerFps.slice(0, firstShared).concat(snapshotFps.slice(firstShared)))
                localBaseFingerprints.set(key, snapshotFps)
                localBaseMessagesMap.set(key, snapshotMessages)
            }
            serverMetaFingerprints.set(key, chatMetadataFingerprint(snapshot))
            baseMetadataMap.set(key, snapshotMeta)
            lastSavedDigestMap.set(key, { digest: snapshotDigest, ...captureTransientFlags(snapshot) })
            touchBaseLru(key)
            return { chat: makeResultChat(), digest: snapshotDigest }
        }

        let currentServerFps = initialServerFps
        const hasPreEditBaseMsgs = Boolean(effBaseMessages && effBaseMessages.length === syncedLocalBase.length)
        let currentLocalBaseMessages: any[] | null = hasPreEditBaseMsgs ? clonePlainChatSnapshot(effBaseMessages!) : null
        const onReconcile = options?.onReconcileMessages
            ? (apply: () => void) => options.onReconcileMessages!(chaId, chatId, apply)
            : undefined

        for (let round = 0; round < 3; round++) {
            let remote = await transport.fetchChatContentDelta(
                chaId,
                chatIndex,
                chatId,
                currentLocalBaseMessages !== null && currentServerFps.length > 0
                    ? { count: currentServerFps.length, fp: prefixFingerprint(currentServerFps, currentServerFps.length) }
                    : null,
            )
            if (!remote) {
                throw new Error('Chat delta reconciliation failed: remote chat unavailable')
            }
            let isDeltaResp = currentLocalBaseMessages !== null
                && remote.deltaBase !== null
                && remote.deltaBase === currentServerFps.length
                && Array.isArray(remote.chat?.message)
            if (isDeltaResp) {
                const candidateSuffixMsgs: any[] = remote.chat.message
                const candidateLocalFps = messageFingerprints(candidateSuffixMsgs)
                const prefixLocalFps = messageFingerprints(currentLocalBaseMessages!)
                if (hasCrossBoundaryGeneratedIdCollision(
                    currentLocalBaseMessages!,
                    currentServerFps,
                    prefixLocalFps,
                    candidateSuffixMsgs,
                    remote.rawMessageFingerprints,
                    candidateLocalFps,
                )) {
                    const fullRemote = await transport.fetchChatContentDelta(chaId, chatIndex, chatId, null)
                    if (!fullRemote) {
                        throw new Error('Chat delta reconciliation failed: remote chat unavailable')
                    }
                    remote = fullRemote
                    isDeltaResp = false
                }
            }
            const respDisplayMsgs: any[] = Array.isArray(remote.chat?.message) ? remote.chat.message : []
            const respRawFps = remote.rawMessageFingerprints ?? messageFingerprints(respDisplayMsgs)
            const remoteRawFps = isDeltaResp ? currentServerFps.concat(respRawFps) : respRawFps
            const remoteDisplayMessages = isDeltaResp
                ? currentLocalBaseMessages!.concat(respDisplayMsgs)
                : respDisplayMsgs
            const remoteServerTotalCount = remote.serverVersion?.count ?? remoteRawFps.length
            const remoteServerTotalFp = remote.serverVersion?.fp ?? prefixFingerprint(remoteRawFps, remoteRawFps.length)
            const remoteServerMetaFp = remote.serverVersion?.metaFp ?? remote.rawMetaFp ?? chatMetadataFingerprint(remote.chat)

            const msgIdRemap = new Map<string, string>()
            const refIdRemap = new Map<string, string>()
            const unmappedEphemeralIds = new Set<string>()
            const baseIdSet = new Set<string>()
            const rawFpCountsInBase = new Map<string, number>()
            for (let i = 0; i < initialServerFps.length; i++) {
                rawFpCountsInBase.set(initialServerFps[i], (rawFpCountsInBase.get(initialServerFps[i]) ?? 0) + 1)
                const bMsg = effBaseMessages && i < effBaseMessages.length ? effBaseMessages[i] : null
                const lid = bMsg && typeof bMsg.chatId === 'string' ? bMsg.chatId : ''
                if (lid) baseIdSet.add(lid)
            }
            const remoteIdCounts = new Map<string, number>()
            for (const rm of remoteDisplayMessages) {
                const rid = rm && typeof rm.chatId === 'string' ? rm.chatId : ''
                if (rid) remoteIdCounts.set(rid, (remoteIdCounts.get(rid) ?? 0) + 1)
            }
            let divergentIndex: {
                baseContentFpCounts: Map<string, number>
                baseContentFpAt: Array<string | null>
                remoteContentFpCounts: Map<string, number>
                remoteVariantFpCounts: Map<string, number>
            } | null = null
            const getDivergentIndex = () => {
                if (divergentIndex) return divergentIndex
                const baseContentFpCounts = new Map<string, number>()
                const baseContentFpAt: Array<string | null> = []
                for (let j = 0; j < initialServerFps.length; j++) {
                    const bMsg = effBaseMessages && j < effBaseMessages.length ? effBaseMessages[j] : null
                    const info = collectRawVariantFingerprints(bMsg)
                    if (info) {
                        baseContentFpAt.push(info.contentFp)
                        baseContentFpCounts.set(info.contentFp, (baseContentFpCounts.get(info.contentFp) ?? 0) + 1)
                    } else {
                        baseContentFpAt.push(null)
                    }
                }
                const remoteContentFpCounts = new Map<string, number>()
                const remoteVariantFpCounts = new Map<string, number>()
                for (const rm of remoteDisplayMessages) {
                    const info = collectRawVariantFingerprints(rm)
                    if (!info) continue
                    remoteContentFpCounts.set(info.contentFp, (remoteContentFpCounts.get(info.contentFp) ?? 0) + 1)
                    for (const vfp of info.variants) {
                        remoteVariantFpCounts.set(vfp, (remoteVariantFpCounts.get(vfp) ?? 0) + 1)
                    }
                }
                divergentIndex = { baseContentFpCounts, baseContentFpAt, remoteContentFpCounts, remoteVariantFpCounts }
                return divergentIndex
            }
            const claimedRemoteIds = new Set<string>()

            const reconciledPrefix: any[] = []
            let remoteBaseEquivalent = remoteRawFps.length >= initialServerFps.length
                && syncedLocalBase.length === initialServerFps.length
            const prefixCheckLen = Math.min(initialServerFps.length, remoteRawFps.length, remoteDisplayMessages.length)
            for (let i = 0; i < prefixCheckLen; i++) {
                const wasNormalizedLocally = i < syncedLocalBase.length && syncedLocalBase[i] !== initialServerFps[i]
                const baseMsg = effBaseMessages && i < effBaseMessages.length ? effBaseMessages[i] : null
                const localId = baseMsg && typeof baseMsg.chatId === 'string'
                    ? baseMsg.chatId
                    : ''
                const remoteId = typeof remoteDisplayMessages[i]?.chatId === 'string'
                    ? remoteDisplayMessages[i].chatId
                    : ''
                const remoteCountForLocal = localId ? (remoteIdCounts.get(localId) ?? 0) : 0
                const localIdUsedElsewhereInRemote = localId.length > 0
                    && (claimedRemoteIds.has(localId) || remoteCountForLocal > (remoteId === localId ? 1 : 0))
                if (remoteRawFps[i] === initialServerFps[i]) {
                    if (wasNormalizedLocally && baseMsg && !localIdUsedElsewhereInRemote) {
                        if (localId) claimedRemoteIds.add(localId)
                        reconciledPrefix.push(baseMsg)
                    } else {
                        if (
                            wasNormalizedLocally
                            && localId.length > 0
                            && remoteId.length > 0
                            && remoteId !== localId
                            && !baseIdSet.has(remoteId)
                            && !claimedRemoteIds.has(remoteId)
                        ) {
                            msgIdRemap.set(localId, remoteId)
                            refIdRemap.set(localId, remoteId)
                        } else if (wasNormalizedLocally && localId.length > 0 && localIdUsedElsewhereInRemote) {
                            unmappedEphemeralIds.add(localId)
                        }
                        if (remoteId) claimedRemoteIds.add(remoteId)
                        reconciledPrefix.push(remoteDisplayMessages[i])
                    }
                } else if (
                    wasNormalizedLocally
                    && localId.length > 0
                    && remoteId === localId
                    && remoteRawFps[i] === messageFingerprints([remoteDisplayMessages[i]])[0]
                    && rawMatchesWithoutChatId(remoteDisplayMessages[i], initialServerFps[i])
                ) {
                    claimedRemoteIds.add(remoteId)
                    reconciledPrefix.push(remoteDisplayMessages[i])
                } else if (
                    (wasNormalizedLocally || !localId)
                    && remoteId.length > 0
                    && remoteId !== localId
                    && !baseIdSet.has(remoteId)
                    && (!localId || !remoteIdCounts.has(localId))
                    && !claimedRemoteIds.has(remoteId)
                    && (rawFpCountsInBase.get(initialServerFps[i]) ?? 0) === 1
                    && (() => {
                        const idx = getDivergentIndex()
                        const baseContentFp = idx.baseContentFpAt[i] ?? null
                        const isUniqueInBase = baseContentFp === null || (idx.baseContentFpCounts.get(baseContentFp) ?? 0) === 1
                        const isUniqueInRemote = (idx.remoteVariantFpCounts.get(initialServerFps[i]) ?? 0) === 1
                            && (baseContentFp === null || (idx.remoteContentFpCounts.get(baseContentFp) ?? 0) === 1)
                        return isUniqueInBase
                            && isUniqueInRemote
                            && remoteRawFps[i] === messageFingerprints([remoteDisplayMessages[i]])[0]
                            && rawMatchesWithoutChatId(remoteDisplayMessages[i], initialServerFps[i])
                    })()
                ) {
                    if (localId) {
                        msgIdRemap.set(localId, remoteId)
                        if (wasNormalizedLocally) {
                            unmappedEphemeralIds.add(localId)
                        }
                    }
                    claimedRemoteIds.add(remoteId)
                    reconciledPrefix.push(remoteDisplayMessages[i])
                } else {
                    remoteBaseEquivalent = false
                    if (wasNormalizedLocally && localId) {
                        unmappedEphemeralIds.add(localId)
                    }
                    reconciledPrefix.push(remoteDisplayMessages[i])
                }
            }
            if (remoteRawFps.length < initialServerFps.length) {
                for (let i = prefixCheckLen; i < initialServerFps.length; i++) {
                    const wasNormalizedLocally = i < syncedLocalBase.length && syncedLocalBase[i] !== initialServerFps[i]
                    const baseMsg = effBaseMessages && i < effBaseMessages.length ? effBaseMessages[i] : null
                    const localId = baseMsg && typeof baseMsg.chatId === 'string' ? baseMsg.chatId : ''
                    if (wasNormalizedLocally && localId) {
                        unmappedEphemeralIds.add(localId)
                    }
                }
            }
            const baseRemoteDisplay = reconciledPrefix.concat(remoteDisplayMessages.slice(prefixCheckLen))
            const remoteMeta = extractChatMetadata(remote.chat)
            const mergedMeta = mergeChatMetadataThreeWay(initialBaseMeta, snapshotMeta, remoteMeta, refIdRemap)
            const guardMissingIds = new Set<string>(unmappedEphemeralIds)
            if (persistedMissing) {
                for (const id of persistedMissing) guardMissingIds.add(id)
            }
            for (const id of baseIdSet) {
                if (!refIdRemap.has(id)) {
                    guardMissingIds.add(id)
                }
            }

            if (localMetaOnly) {
                const mergedDisplay = baseRemoteDisplay
                assertNoUnresolvedEphemeralRefs(mergedMeta, mergedDisplay, guardMissingIds, chaId, chatId)
                const mergedDisplayFps = messageFingerprints(mergedDisplay)
                let mergeRawShared = 0
                const mergeRawMax = Math.min(remoteRawFps.length, mergedDisplayFps.length)
                while (mergeRawShared < mergeRawMax && remoteRawFps[mergeRawShared] === mergedDisplayFps[mergeRawShared]) {
                    mergeRawShared++
                }
                const needsBodyWrite = mergeRawShared < remoteRawFps.length || mergeRawShared < mergedDisplayFps.length
                const mergeOutcome = await transport.saveChatContentDelta(
                    chaId,
                    chatIndex,
                    chatId,
                    { ...mergedMeta, message: needsBodyWrite ? mergedDisplay.slice(mergeRawShared) : [] },
                    needsBodyWrite
                        ? {
                            count: mergeRawShared,
                            fp: prefixFingerprint(remoteRawFps, mergeRawShared),
                            totalCount: remoteServerTotalCount,
                            totalFp: remoteServerTotalFp,
                            metaFp: remoteServerMetaFp,
                        }
                        : {
                            count: remoteServerTotalCount,
                            fp: remoteServerTotalFp,
                            totalCount: remoteServerTotalCount,
                            totalFp: remoteServerTotalFp,
                            metaFp: remoteServerMetaFp,
                        },
                )
                if (mergeOutcome === 'ok') {
                    const lateConflicts = await reconcileLiveChatMessages(
                        liveChat,
                        snapshotMessages,
                        snapshotFps,
                        mergedDisplay,
                        snapshotMeta,
                        mergedMeta,
                        onReconcile,
                        msgIdRemap,
                        refIdRemap,
                    )
                    if (lateConflicts.size > 0) {
                        conflictingLateAdditionsMap.set(key, lateConflicts)
                        options?.onLateConflict?.({ chaId, chatId, conflictIds: [...lateConflicts.keys()] })
                    } else {
                        conflictingLateAdditionsMap.delete(key)
                    }
                    recordMissingGuardIds(key, mergedDisplay, guardMissingIds, refIdRemap)
                    serverFingerprints.set(
                        key,
                        needsBodyWrite
                            ? remoteRawFps.slice(0, mergeRawShared).concat(mergedDisplayFps.slice(mergeRawShared))
                            : remoteRawFps,
                    )
                    localBaseFingerprints.set(key, mergedDisplayFps)
                    baseMetadataMap.set(key, clonePlainChatSnapshot(mergedMeta))
                    localBaseMessagesMap.set(key, clonePlainChatSnapshot(mergedDisplay))
                    const mergedChat = { ...mergedMeta, message: mergedDisplay } as Chat
                    const mergedDigest = computeClientChatBodyDigest(mergedChat)
                    serverMetaFingerprints.set(key, chatMetadataFingerprint(mergedChat))
                    lastSavedDigestMap.set(key, { digest: mergedDigest, ...captureTransientFlags(mergedChat) })
                    touchBaseLru(key)
                    return { chat: mergedChat, digest: mergedDigest }
                }
            } else if (clientExtendedBase && snapshotMessages.length > syncedLocalBase.length) {
                const localAppends = snapshotMessages.slice(syncedLocalBase.length)
                const localAppendFps = snapshotFps.slice(syncedLocalBase.length)
                let overlap = 0
                if (remoteBaseEquivalent && syncedLocalBase.length === initialServerFps.length) {
                    const remoteTailDisplay = remoteDisplayMessages.slice(initialServerFps.length)
                    const remoteTailRawFps = remoteRawFps.slice(initialServerFps.length)
                    const remoteTailDispFps = messageFingerprints(remoteTailDisplay)
                    const overlapMax = Math.min(remoteTailRawFps.length, localAppendFps.length)
                    while (
                        overlap < overlapMax
                        && (remoteTailRawFps[overlap] === localAppendFps[overlap] || remoteTailDispFps[overlap] === localAppendFps[overlap])
                    ) {
                        overlap++
                    }
                }
                const remainingAppends = localAppends.slice(overlap)
                const remainingAppendFps = localAppendFps.slice(overlap)
                const baseRemoteFps = messageFingerprints(baseRemoteDisplay)
                const remoteIdToFp = new Map<string, string>()
                for (let i = 0; i < baseRemoteDisplay.length; i++) {
                    const rm = baseRemoteDisplay[i]
                    const rid = rm && typeof rm.chatId === 'string' ? rm.chatId : ''
                    if (rid) remoteIdToFp.set(rid, baseRemoteFps[i])
                }
                const dedupedLocalAppends: any[] = []
                const dedupedLocalFps: string[] = []
                const appendConflictIds = new Set<string>()
                for (let i = 0; i < remainingAppends.length; i++) {
                    const lm = remainingAppends[i]
                    const lfp = remainingAppendFps[i]
                    const lid = lm && typeof lm.chatId === 'string' ? lm.chatId : ''
                    if (lid && remoteIdToFp.has(lid)) {
                        if (remoteIdToFp.get(lid) === lfp) {
                            continue
                        }
                        appendConflictIds.add(lid)
                        continue
                    }
                    dedupedLocalAppends.push(lm)
                    dedupedLocalFps.push(lfp)
                }
                if (appendConflictIds.size > 0) {
                    throw new ChatDeltaConflictError(
                        'conflicting-append',
                        'Chat delta save conflict: conflicting message ID on concurrent append',
                        { chaId, chatId, conflictIds: [...appendConflictIds] },
                    )
                }
                const mergedDisplay = baseRemoteDisplay.concat(dedupedLocalAppends)
                assertNoUnresolvedEphemeralRefs(mergedMeta, mergedDisplay, guardMissingIds, chaId, chatId)
                const mergedDisplayFps = messageFingerprints(mergedDisplay)
                let mergeRawShared = 0
                const mergeRawMax = Math.min(remoteRawFps.length, mergedDisplayFps.length)
                while (mergeRawShared < mergeRawMax && remoteRawFps[mergeRawShared] === mergedDisplayFps[mergeRawShared]) {
                    mergeRawShared++
                }
                const rewriteRawPrefix = mergeRawShared < remoteRawFps.length
                const appendOutcome = await transport.saveChatContentDelta(
                    chaId,
                    chatIndex,
                    chatId,
                    { ...mergedMeta, message: rewriteRawPrefix ? mergedDisplay.slice(mergeRawShared) : dedupedLocalAppends },
                    rewriteRawPrefix
                        ? {
                            count: mergeRawShared,
                            fp: prefixFingerprint(remoteRawFps, mergeRawShared),
                            totalCount: remoteServerTotalCount,
                            totalFp: remoteServerTotalFp,
                            metaFp: remoteServerMetaFp,
                        }
                        : {
                            count: remoteServerTotalCount,
                            fp: remoteServerTotalFp,
                            totalCount: remoteServerTotalCount,
                            totalFp: remoteServerTotalFp,
                            metaFp: remoteServerMetaFp,
                        },
                )
                if (appendOutcome === 'ok') {
                    const lateConflicts = await reconcileLiveChatMessages(
                        liveChat,
                        snapshotMessages,
                        snapshotFps,
                        mergedDisplay,
                        snapshotMeta,
                        mergedMeta,
                        onReconcile,
                        msgIdRemap,
                        refIdRemap,
                    )
                    if (lateConflicts.size > 0) {
                        conflictingLateAdditionsMap.set(key, lateConflicts)
                        options?.onLateConflict?.({ chaId, chatId, conflictIds: [...lateConflicts.keys()] })
                    } else {
                        conflictingLateAdditionsMap.delete(key)
                    }
                    recordMissingGuardIds(key, mergedDisplay, guardMissingIds, refIdRemap)
                    serverFingerprints.set(
                        key,
                        rewriteRawPrefix
                            ? remoteRawFps.slice(0, mergeRawShared).concat(mergedDisplayFps.slice(mergeRawShared))
                            : remoteRawFps.concat(dedupedLocalFps),
                    )
                    localBaseFingerprints.set(key, mergedDisplayFps)
                    baseMetadataMap.set(key, clonePlainChatSnapshot(mergedMeta))
                    localBaseMessagesMap.set(key, clonePlainChatSnapshot(mergedDisplay))
                    const mergedChat = { ...mergedMeta, message: mergedDisplay } as Chat
                    const mergedDigest = computeClientChatBodyDigest(mergedChat)
                    serverMetaFingerprints.set(key, chatMetadataFingerprint(mergedChat))
                    lastSavedDigestMap.set(key, { digest: mergedDigest, ...captureTransientFlags(mergedChat) })
                    touchBaseLru(key)
                    return { chat: mergedChat, digest: mergedDigest }
                }
            } else {
                const effSnapMsgs = applyIdRemapToMsgs(snapshotMessages, msgIdRemap)
                const effSnapFps = msgIdRemap.size > 0 ? messageFingerprints(effSnapMsgs) : snapshotFps
                let mergedDisplay: any[]
                if (effBaseMessages && effBaseMessages.length === syncedLocalBase.length) {
                    const effBaseWithRemap = applyIdRemapToMsgs(effBaseMessages, msgIdRemap)
                    const effBaseFps = messageFingerprints(effBaseWithRemap)
                    mergedDisplay = threeWayMergeMessages(
                        effBaseWithRemap,
                        effBaseFps,
                        baseRemoteDisplay,
                        effSnapMsgs,
                        effSnapFps,
                        true,
                        false,
                        { chaId, chatId },
                    )
                } else {
                    mergedDisplay = effSnapMsgs
                }
                assertNoUnresolvedEphemeralRefs(mergedMeta, mergedDisplay, guardMissingIds, chaId, chatId)
                const mergedDisplayFps = messageFingerprints(mergedDisplay)
                let retryShared = 0
                const retryMax = Math.min(remoteRawFps.length, mergedDisplayFps.length)
                while (retryShared < retryMax && remoteRawFps[retryShared] === mergedDisplayFps[retryShared]) {
                    retryShared++
                }
                const rewriteRawPrefix = retryShared < remoteRawFps.length || retryShared < mergedDisplayFps.length
                const retryOutcome = await transport.saveChatContentDelta(
                    chaId,
                    chatIndex,
                    chatId,
                    { ...mergedMeta, message: rewriteRawPrefix ? mergedDisplay.slice(retryShared) : [] },
                    rewriteRawPrefix
                        ? {
                            count: retryShared,
                            fp: prefixFingerprint(remoteRawFps, retryShared),
                            totalCount: remoteServerTotalCount,
                            totalFp: remoteServerTotalFp,
                            metaFp: remoteServerMetaFp,
                        }
                        : {
                            count: remoteServerTotalCount,
                            fp: remoteServerTotalFp,
                            totalCount: remoteServerTotalCount,
                            totalFp: remoteServerTotalFp,
                            metaFp: remoteServerMetaFp,
                        },
                )
                if (retryOutcome === 'ok') {
                    const lateConflicts = await reconcileLiveChatMessages(
                        liveChat,
                        snapshotMessages,
                        snapshotFps,
                        mergedDisplay,
                        snapshotMeta,
                        mergedMeta,
                        onReconcile,
                        msgIdRemap,
                        refIdRemap,
                    )
                    if (lateConflicts.size > 0) {
                        conflictingLateAdditionsMap.set(key, lateConflicts)
                        options?.onLateConflict?.({ chaId, chatId, conflictIds: [...lateConflicts.keys()] })
                    } else {
                        conflictingLateAdditionsMap.delete(key)
                    }
                    recordMissingGuardIds(key, mergedDisplay, guardMissingIds, refIdRemap)
                    serverFingerprints.set(
                        key,
                        rewriteRawPrefix
                            ? remoteRawFps.slice(0, retryShared).concat(mergedDisplayFps.slice(retryShared))
                            : remoteRawFps,
                    )
                    localBaseFingerprints.set(key, mergedDisplayFps)
                    baseMetadataMap.set(key, clonePlainChatSnapshot(mergedMeta))
                    localBaseMessagesMap.set(key, clonePlainChatSnapshot(mergedDisplay))
                    const mergedChat = { ...mergedMeta, message: mergedDisplay } as Chat
                    const mergedDigest = computeClientChatBodyDigest(mergedChat)
                    serverMetaFingerprints.set(key, chatMetadataFingerprint(mergedChat))
                    lastSavedDigestMap.set(key, { digest: mergedDigest, ...captureTransientFlags(mergedChat) })
                    touchBaseLru(key)
                    return { chat: mergedChat, digest: mergedDigest }
                }
            }

            currentServerFps = remoteRawFps
            currentLocalBaseMessages = remoteDisplayMessages
        }
        throw new ChatDeltaConflictError(
            'retry-exhausted',
            'Chat delta save conflict after reconciliation retries',
            { chaId, chatId },
        )
    }

    return { fetchChat, saveChat, updateChatFromServer, clearConflictTracking, waitForIdleSave, captureReloadGuard }
}

// ── IndexedDB copy store ────────────────────────────────────────────────────

const DB_NAME = 'pocketrisu-chat-copies'
const STORE = 'chats'

let dbPromise: Promise<IDBDatabase> | null = null

function openCopyDb(): Promise<IDBDatabase> {
    if (dbPromise) return dbPromise
    dbPromise = new Promise<IDBDatabase>((resolve, reject) => {
        if (typeof indexedDB === 'undefined') {
            reject(new Error('IndexedDB unavailable'))
            return
        }
        const request = indexedDB.open(DB_NAME, 1)
        request.onupgradeneeded = () => {
            const db = request.result
            if (!db.objectStoreNames.contains(STORE)) {
                const store = db.createObjectStore(STORE, { keyPath: 'key' })
                store.createIndex('usedAt', 'usedAt')
            }
        }
        request.onsuccess = () => resolve(request.result)
        request.onerror = () => reject(request.error)
    })
    dbPromise.catch(() => { dbPromise = null })
    return dbPromise
}

function done(tx: IDBTransaction): Promise<void> {
    return new Promise((resolve, reject) => {
        tx.oncomplete = () => resolve()
        tx.onerror = () => reject(tx.error)
        tx.onabort = () => reject(tx.error)
    })
}

export const indexedDbChatCopies: ChatCopyStore = {
    async get(key) {
        const db = await openCopyDb()
        const tx = db.transaction(STORE, 'readwrite')
        const store = tx.objectStore(STORE)
        const record = await new Promise<any>((resolve, reject) => {
            const request = store.get(key)
            request.onsuccess = () => resolve(request.result)
            request.onerror = () => reject(request.error)
        })
        if (record) store.put({ ...record, usedAt: Date.now() })
        await done(tx)
        return record?.chat ?? null
    },
    async put(key, chat) {
        const db = await openCopyDb()
        const tx = db.transaction(STORE, 'readwrite')
        const store = tx.objectStore(STORE)
        store.put({ key, chat, usedAt: Date.now() })
        // Evict least recently used copies beyond the cap.
        const countRequest = store.count()
        countRequest.onsuccess = () => {
            let excess = countRequest.result - CACHE_MAX_ENTRIES
            if (excess <= 0) return
            const cursorRequest = store.index('usedAt').openCursor()
            cursorRequest.onsuccess = () => {
                const cursor = cursorRequest.result
                if (!cursor || excess <= 0) return
                if (cursor.primaryKey !== key) {
                    cursor.delete()
                    excess--
                }
                cursor.continue()
            }
        }
        await done(tx)
    },
}
