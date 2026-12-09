import { writable } from 'svelte/store'
import { getDatabase } from 'src/ts/storage/database.svelte'
import { authHeader } from './jobFetch'

// Resumable sends (design note §C): a send registers a per-chat tombstone on
// the server when it starts and clears it when it concludes. If the tab dies
// mid-pipeline, the tombstone survives; the next discovery pass evaluates it
// (jobRecovery.ts) and — when the response truly never made it — flags the
// chat here so the UI re-runs the send once when that chat is opened.
//
// The tombstone holds NO pipeline state. Everything the re-run needs is
// already durable: the user message in the chat data, hypa partials in
// hypaV3Data, and a fired main request in the job journal (which job recovery
// handles instead of a re-run). Registration is gated on the server-side
// requests toggle; all server calls are fire-and-forget and failure-tolerant
// (an unreachable/older server degrades to exactly the pre-C behavior).

export interface ResumableSendEntry {
    generationId?: string
    ownerCharId?: string
    userMessageId?: string
    createdAt?: number
}

export function resumableKey(chatId: string, ownerCharId?: string | null): string {
    return ownerCharId ? `${ownerCharId}\0${chatId}` : chatId
}

export function hasResumable(map: ReadonlyMap<string, ResumableSendEntry>, chatId: string, ownerCharId?: string | null): boolean {
    if (ownerCharId && map.has(resumableKey(chatId, ownerCharId))) return true
    return map.has(chatId)
}

/** Chats with an interrupted send that should re-run when opened.
 *  Keyed by ownerCharId + chat.id (or chat.id for legacy ownerless records).
 *  Consumed one-shot via takeResumable. */
export const resumableSends = writable<Map<string, ResumableSendEntry>>(new Map())

function enabled(): boolean {
    try {
        return getDatabase()?.nodeOnlyServerSideRequests === true
    } catch {
        return false
    }
}

// Per-chat operation chain: register/clear/claim for the same chat execute in
// call order. Without it a fast conclude's DELETE can overtake the send's
// register POST on the network, resurrecting a tombstone for a send that
// already ended (→ one spurious auto re-send at the next boot).
const opChains = new Map<string, Promise<unknown>>()
function chained<T>(chatId: string, op: () => Promise<T>, fallback: T): Promise<T> {
    const prev = opChains.get(chatId) ?? Promise.resolve()
    const next = prev.then(op, op).catch(() => fallback)
    opChains.set(chatId, next)
    // Prune once settled if still the tail — keeps the map bounded.
    void next.then(() => {
        if (opChains.get(chatId) === next) opChains.delete(chatId)
    })
    return next
}

export function registerPendingSend(chatId: string, generationId: string, ownerCharId?: string, userMessageId?: string): void {
    if (!enabled()) return
    void chained(chatId, async () => {
        await fetch('/api/pending-sends', {
            method: 'POST',
            headers: { 'content-type': 'application/json', ...await authHeader() },
            body: JSON.stringify({
                chatId,
                generationId,
                ...(ownerCharId ? { ownerCharId } : {}),
                ...(userMessageId ? { userMessageId } : {}),
            }),
        })
    }, undefined)
}

/** Clear the tombstone (send concluded) and drop any local resume flag.
 *  NOT gated on the toggle: a record made before the toggle was switched off
 *  must still be clearable. */
export function clearPendingSend(
    chatId: string,
    generationId?: string,
    ownerCharId?: string,
    userMessageId?: string,
    createdAt?: number,
): void {
    const validCreatedAt = typeof createdAt === 'number' && Number.isSafeInteger(createdAt) && createdAt >= 0
        ? createdAt
        : undefined
    const genMatches = (curGen?: string) =>
        generationId === undefined
            ? true
            : generationId === ''
                ? !curGen
                : curGen === generationId
    const msgMatches = (curMsg?: string) =>
        userMessageId === undefined
            ? true
            : userMessageId === ''
                ? !curMsg
                : (!curMsg || curMsg === userMessageId)
    const createdMatches = (curCreatedAt?: number) =>
        validCreatedAt === undefined || curCreatedAt === undefined || curCreatedAt === validCreatedAt
    resumableSends.update((m) => {
        const next = new Map(m)
        let mutated = false
        if (ownerCharId) {
            const key = resumableKey(chatId, ownerCharId)
            const cur = next.get(key)
            if (cur && genMatches(cur.generationId) && msgMatches(cur.userMessageId) && createdMatches(cur.createdAt)) {
                next.delete(key)
                mutated = true
            }
        } else if (ownerCharId === '') {
            const cur = next.get(chatId)
            if (cur && genMatches(cur.generationId) && msgMatches(cur.userMessageId) && createdMatches(cur.createdAt)) {
                next.delete(chatId)
                mutated = true
            }
        } else {
            const suffix = `\0${chatId}`
            for (const [k, cur] of next) {
                if ((k === chatId || k.endsWith(suffix)) && genMatches(cur.generationId) && msgMatches(cur.userMessageId) && createdMatches(cur.createdAt)) {
                    next.delete(k)
                    mutated = true
                }
            }
        }
        return mutated ? next : m
    })
    void chained(chatId, async () => {
        const parts: string[] = []
        if (generationId !== undefined) parts.push(`generationId=${encodeURIComponent(generationId)}`)
        if (ownerCharId !== undefined) parts.push(`ownerCharId=${encodeURIComponent(ownerCharId)}`)
        if (userMessageId !== undefined) parts.push(`userMessageId=${encodeURIComponent(userMessageId)}`)
        if (validCreatedAt !== undefined) parts.push(`createdAt=${encodeURIComponent(String(validCreatedAt))}`)
        const query = parts.join('&')
        await fetch(`/api/pending-sends/${encodeURIComponent(chatId)}${query ? '?' + query : ''}`, {
            method: 'DELETE',
            headers: await authHeader(),
        })
    }, undefined)
}

/** Atomically take the tombstone before resuming: the server deletes it and
 *  reports whether THIS caller got it. At most one device/tab can win, so an
 *  interrupted send is re-run at most once even with several clients around.
 *  False on any failure (older server, network) — then do not resume. */
export function claimPendingSend(
    chatId: string,
    generationId?: string,
    ownerCharId?: string,
    userMessageId?: string,
    createdAt?: number,
): Promise<boolean> {
    const validCreatedAt = typeof createdAt === 'number' && Number.isSafeInteger(createdAt) && createdAt >= 0
        ? createdAt
        : undefined
    return chained(chatId, async () => {
        const res = await fetch(`/api/pending-sends/${encodeURIComponent(chatId)}/claim`, {
            method: 'POST',
            headers: { 'content-type': 'application/json', ...await authHeader() },
            body: JSON.stringify({
                ...(generationId !== undefined ? { generationId } : {}),
                ...(ownerCharId !== undefined ? { ownerCharId } : {}),
                ...(userMessageId !== undefined ? { userMessageId } : {}),
                ...(validCreatedAt !== undefined ? { createdAt: validCreatedAt } : {}),
            }),
        })
        if (!res.ok) return false
        return (await res.json())?.claimed === true
    }, false)
}

export interface PendingSendRecord {
    chatId: string
    generationId?: string | null
    ownerCharId?: string | null
    userMessageId?: string | null
    createdAt?: number
}

function isValidPendingSendRecord(item: unknown): item is PendingSendRecord {
    if (!item || typeof item !== 'object' || Array.isArray(item)) return false
    const rec = item as Record<string, unknown>
    if (typeof rec.chatId !== 'string' || rec.chatId.length === 0) return false
    if (typeof rec.createdAt !== 'number' || !Number.isSafeInteger(rec.createdAt) || rec.createdAt < 0) return false
    for (const key of ['generationId', 'ownerCharId', 'userMessageId'] as const) {
        const value = rec[key]
        if (value !== undefined && value !== null && typeof value !== 'string') return false
    }
    return true
}

export async function listPendingSendsStrict(): Promise<{ records: PendingSendRecord[]; authoritative: boolean }> {
    const res = await fetch('/api/pending-sends', { headers: await authHeader() })
    if (res.status === 404) return { records: [], authoritative: false }
    if (!res.ok) throw new Error('Pending sends discovery failed: ' + res.status)
    const parsed = await res.json().catch(() => null)
    if (!parsed || !Array.isArray(parsed.pendingSends) || !parsed.pendingSends.every(isValidPendingSendRecord)) {
        throw new Error('Pending sends returned malformed payload')
    }
    return { records: parsed.pendingSends, authoritative: true }
}

/** All pending-send records. [] when the endpoint is unreachable (older
 *  server) — discovery then becomes a no-op. */
export async function listPendingSends(): Promise<PendingSendRecord[]> {
    try {
        return (await listPendingSendsStrict()).records
    } catch {
        return []
    }
}

export function markResumable(
    chatId: string,
    generationId?: string,
    ownerCharId?: string,
    userMessageId?: string,
    createdAt?: number,
): void {
    const validCreatedAt = typeof createdAt === 'number' && Number.isSafeInteger(createdAt) && createdAt >= 0
        ? createdAt
        : undefined
    const key = resumableKey(chatId, ownerCharId)
    resumableSends.update((m) => {
        const next = new Map(m)
        next.set(key, {
            ...(generationId !== undefined ? { generationId } : {}),
            ...(ownerCharId ? { ownerCharId } : {}),
            ...(userMessageId ? { userMessageId } : {}),
            ...(validCreatedAt !== undefined ? { createdAt: validCreatedAt } : {}),
        })
        return next
    })
}

/** One-shot consume: returns entry once per target (exact owner or legacy ownerless). */
export function takeResumable(chatId: string, ownerCharId?: string): ResumableSendEntry | null {
    let taken: ResumableSendEntry | null = null
    resumableSends.update((m) => {
        const key = (ownerCharId && m.has(resumableKey(chatId, ownerCharId)))
            ? resumableKey(chatId, ownerCharId)
            : (m.has(chatId) ? chatId : null)
        if (!key) return m
        taken = m.get(key) ?? null
        const next = new Map(m)
        next.delete(key)
        return next
    })
    return taken
}
