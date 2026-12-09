import { recordReplyReady } from '../../status/replyActivity'
import { get } from 'svelte/store'
import { forageStorage } from 'src/ts/globalApi.svelte'
import { v4 as uuidv4 } from 'uuid'
import { getDatabase, type Chat, type Database, type Message } from 'src/ts/storage/database.svelte'
import { ensureChatHydrated, fetchChatFromServer, updateChatFromServer } from 'src/ts/storage/chatStorage'
import {
    captureChatStubMetadata,
    chatStubMetadataEqual,
    computeClientChatBodyDigest,
    getSyncedChatBodyDigest,
    preserveChatStubMetadata,
    recordSyncedChatBody,
} from 'src/ts/storage/chatBodyDigest'
import { notifyError, notifyInfo, notifyWarning } from 'src/ts/alert'
import { addLog } from 'src/ts/log'
import { recordRequestLog } from 'src/ts/requestLog'
import { language } from 'src/lang'
import { isCharacterInMaintenance, isCharacterPreparing, chatGenKey, endGeneration, generationStates, markStopFailed, registerAbort, startGeneration } from 'src/ts/process/generationState'
import { getGenerationModelString } from 'src/ts/process/models/modelString'
import { clearStatus, endStatus, startStatus } from 'src/ts/status/requestStatus'
import { authHeader, cancelModelJob, matchesJournalLength } from './jobFetch'
import { findPendingContinuation, markPendingContinuationApplied, removePendingContinuation, replyFingerprint, syncSelectedSwipe } from '../continueMessage'
import { CLASSIC_OPENAI_JOB_ADAPTER, createClassicOpenAiStream } from './openAI/classicOpenAiStream'
import { clearPendingSend, hasResumable, listPendingSendsStrict, markResumable, resumableSends, type PendingSendRecord } from './pendingSends'
import { drainResponseBody, parseSseStream } from 'src/ts/preset/adapter/sse'
import { parseChatCompletion, parseChatStreamDelta } from 'src/ts/preset/adapter/openaiCompatible'
import { parseAnthropicMessage, parseAnthropicStreamDelta } from 'src/ts/preset/adapter/anthropicMessages'
import { parseGeminiResponse, parseGeminiStreamDelta } from 'src/ts/preset/adapter/googleGemini'
import { extractErrorMessage } from 'src/ts/preset/adapter/error'
import { formatReasoningParts } from 'src/ts/preset/adapter/reasoning'
import type { AdapterChatStreamDelta, AdapterUsage } from 'src/ts/preset/adapter/types'

// Bootstrap recovery for server-side model jobs (Stage 4 of
// .agent/notes/model-preset-server-side-requests.md, §3 "복귀" / §5 row 4).
//
// While a job runs, the server journals the provider's raw bytes even if this
// client disconnects (jobFetch.ts, Stage 3). On the next boot, discovery here
// picks the pieces back up:
//   - unclaimed terminal jobs (done/failed) → decode the journal with the
//     SAME pure client parsers a live run uses and slot the final text into
//     the originating chat (or its error into the ```risuerror``` pattern),
//   - still-running jobs → publish a 'background' request-status entry, hold
//     the per-chat send guard, and poll until terminal, then slot in the same
//     way.
//
// v1 scope decision: a reattached RUNNING job renders on completion
// (poll → slot-in), not live-into-the-bubble. The journal stream endpoint
// already supports replay+live tail, so a later polish can adopt live
// rendering without transport changes — but rebuilding the live write loop
// (index.svelte.ts) out-of-band is deliberately out of scope here.
//
// Recovered text is the RAW model output (reasoning-prefixed exactly like a
// live run would have saved). Live-generation extras — editoutput scripts,
// triggers, emotion detection, translate, TTS, auto-continue — are not
// replayed: they are live-pipeline behavior, and re-running them out of band
// could fire side effects on a chat the user is not even looking at.

export interface ModelJobRecord {
    id: string
    chatId: string
    generationId?: string | null
    ownerCharId?: string | null
    claimed?: boolean
    kind?: string
    adapterKind?: string | null
    /** Model id, recorded at job creation (absent on jobs from older builds). */
    model?: string | null
    /** User-facing preset label and live generation token estimates. */
    modelLabel?: string | null
    inputTokens?: number | null
    outputTokens?: number | null
    maxContext?: number | null
    /** origin+pathname of the provider endpoint — never the query string. */
    targetOrigin?: string | null
    createdAt?: number
    endedAt?: number
    streaming?: boolean
    status: 'running' | 'done' | 'failed' | 'aborted'
    upstreamStatus?: number | null
    bytes?: number
    error?: string
}

// Poll cadence for reattached running jobs: light backoff from 3s to 15s.
// The deadline outlives the server's max upstream timeout (1h) so we never
// abandon a job the server still considers live.
export const JOB_POLL_INITIAL_MS = 3000
export const JOB_POLL_MAX_MS = 15000
export const JOB_POLL_DEADLINE_MS = 65 * 60 * 1000

function statusEnabled(): boolean {
    try {
        return getDatabase()?.showRequestStatus !== false
    } catch {
        return false
    }
}

// Status publishing must never break recovery (same harmless-wrapper policy
// as request.ts's safeStatus).
function safeStatus(fn: () => void): void {
    try {
        fn()
    } catch (err) {
        console.warn('[ModelJobRecovery] status publish failed', err)
    }
}

// Field diagnostics: recovery decisions are rare and invisible (they run at
// boot/return with no UI), so every branch outcome is recorded through the
// syncing log channel — server-side logs.db then shows exactly which path a
// recovery took when a report comes in.
function diag(message: string, description?: string): void {
    try {
        addLog({ level: 'info', message, description, source: 'model-job-recovery' })
    } catch { /* diagnostics must never break recovery */ }
}

function sleep(ms: number): Promise<void> {
    return new Promise((resolve) => setTimeout(resolve, ms))
}

// --- journal decoding -------------------------------------------------------

function anthropicStreamErrorMessage(data: string): string {
    try {
        const parsed = JSON.parse(data) as { error?: { message?: unknown } }
        if (typeof parsed?.error?.message === 'string') return parsed.error.message
    } catch { /* fall through with default message */ }
    return 'Anthropic stream error'
}

// Replay a STREAMING journal (raw SSE bytes) through the same per-kind pure
// delta parsers a live run uses, accumulating text/reasoning exactly like
// presetStreamPump's buildChunk (reasoning-prefixed final text). Unknown kinds
// fall back to the OpenAI-compatible wire (the most common dialect).
export interface DecodedJournal {
    text: string
    usage?: AdapterUsage
}

export async function decodeStreamingJournal(
    kind: string | null | undefined,
    body: ReadableStream<Uint8Array>,
): Promise<string> {
    return (await decodeStreamingJournalDetailed(kind, body)).text
}

export async function decodeStreamingJournalDetailed(
    kind: string | null | undefined,
    body: ReadableStream<Uint8Array>,
): Promise<DecodedJournal> {
    if (kind === CLASSIC_OPENAI_JOB_ADAPTER) {
        const reader = body.pipeThrough(createClassicOpenAiStream({ textOnly: true })).getReader()
        let text = ''
        try {
            while (true) {
                const { done, value } = await reader.read()
                if (done) return { text }
                text = value['0'] ?? text
            }
        } finally {
            reader.releaseLock()
        }
    }
    let fullText = ''
    let reasoningText = ''
    let usage: AdapterUsage | undefined
    for await (const event of parseSseStream(body)) {
        let delta: AdapterChatStreamDelta | null = null
        if (kind === 'anthropic-messages') {
            // Same event handling as streamAnthropicChatRequest.
            if (event.event === 'ping') continue
            if (event.event === 'message_stop') break
            if (event.event === 'error') throw new Error(anthropicStreamErrorMessage(event.data))
            if (event.data.length === 0) continue
            delta = parseAnthropicStreamDelta(event.event, JSON.parse(event.data))
        } else if (kind === 'google-gemini') {
            if (event.data.length === 0) continue
            delta = parseGeminiStreamDelta(JSON.parse(event.data))
        } else {
            // Same event handling as streamChatRequest (openai-compatible).
            if (event.data === '[DONE]') break
            if (event.data.length === 0) continue
            delta = parseChatStreamDelta(JSON.parse(event.data))
        }
        if (!delta) continue
        // Merge, don't replace: Anthropic splits usage across message_start
        // (input) and message_delta (output), same as the live pump does.
        if (delta.usage) usage = usage ? { ...usage, ...delta.usage } : delta.usage
        if (delta.reasoningDelta) reasoningText += delta.reasoningDelta
        fullText += delta.textDelta
    }
    return {
        text: (reasoningText.length > 0 ? formatReasoningParts([{ text: reasoningText }]) : '') + fullText,
        usage,
    }
}

// Decode a NON-STREAMING journal (one JSON body) with the per-kind response
// parser, mirroring requestModelPreset's non-streaming return
// (formatPresetReasoning(reasoning) + text).
export function decodeJsonJournal(kind: string | null | undefined, text: string): string {
    return decodeJsonJournalDetailed(kind, text).text
}

export function decodeJsonJournalDetailed(kind: string | null | undefined, text: string): DecodedJournal {
    const raw: unknown = JSON.parse(text)
    const response = kind === 'anthropic-messages' ? parseAnthropicMessage(raw)
        : kind === 'google-gemini' ? parseGeminiResponse(raw)
        : parseChatCompletion(raw)
    return { text: formatReasoningParts(response.reasoning) + response.text, usage: response.usage }
}

// --- chat lookup / slot-in --------------------------------------------------

type DbCharacter = Database['characters'][number]

interface LocatedChat {
    char: DbCharacter
    chat: Chat
}

// Find the job's originating chat by REAL chat.id across all characters.
// Placeholder chats (lazy loading) are hydrated first — both the idempotency
// scan and the insert need the real message array. A failed hydration throws
// so the job stays unclaimed and the next boot retries.
function findJobChat(chatId: string, ownerCharId?: string | null): LocatedChat | null {
    const matches = (getDatabase()?.characters ?? [])
        .filter(c => !ownerCharId || c?.chaId === ownerCharId)
        .flatMap(char => (char?.chats ?? []).filter(chat => chat?.id === chatId).map(chat => ({ char, chat })))
    if (matches.length > 1) throw new Error('Ambiguous recovery target: ' + chatId)
    return matches[0] ?? null
}

async function locateChat(chatId: string, ownerCharId?: string | null): Promise<LocatedChat | null> {
    const loc = findJobChat(chatId, ownerCharId)
    if (!loc || !loc.chat._placeholder) return loc
    await ensureChatHydrated(loc.char.chats, loc.char.chats.indexOf(loc.chat), loc.char.chaId)
    const live = findJobChat(chatId, loc.char.chaId)
    if (live?.chat._placeholder) throw new Error('Chat could not be hydrated: ' + chatId)
    return live
}

// Same out-of-band refresh other DB writes use (index.svelte.ts write loop).
function bumpReload(loc: LocatedChat): void {
    loc.char.reloadKeys = (loc.char.reloadKeys ?? 0) + 1
}

const editingChats = new Map<string, { count: number; deferred: boolean }>()

export function holdRecoveryWhileEditing({ chaId, chatId }: { chaId: string; chatId: string }): () => void {
    if (!chaId || !chatId) return () => {}
    const key = recoveryTargetKey(chatId, chaId)
    const editor = editingChats.get(key) ?? { count: 0, deferred: false }
    editor.count++
    editingChats.set(key, editor)
    let released = false
    return () => {
        if (released) return
        released = true
        if (--editor.count > 0) return
        editingChats.delete(key)
        if (editor.deferred) {
            discoveryRetries = 0
            requestDiscoveryRerun()
        }
    }
}

export function shouldDeferForEditor(chaId: string, chatId: string): boolean {
    const editor = editingChats.get(recoveryTargetKey(chatId, chaId))
    if (!editor) return false
    editor.deferred = true
    return true
}

async function persistRecoveryUpdate(
    loc: LocatedChat,
    job: ModelJobRecord,
    update: (chat: Chat, original: Chat) => boolean,
    savedBeforeCleanup?: Chat,
): Promise<Chat | null> {
    const { char, chat } = loc
    const chaId = char.chaId
    const chatIndex = char.chats.findIndex(c => c?.id === job.chatId)
    if (!chaId || chatIndex < 0) return null
    const canApply = () => findJobChat(job.chatId, chaId)?.chat === chat &&
        !chat._placeholder && get(generationStates).get(chatGenKey(job.chatId))?.kind !== 'live' &&
        !isCharacterPreparing(chaId) && !isCharacterInMaintenance(chaId) &&
        !shouldDeferForEditor(chaId, job.chatId)
    try {
        return await updateChatFromServer(chaId, chatIndex, job.chatId, chat, update, canApply, savedBeforeCleanup)
    } catch (err) {
        console.warn('[ModelJobRecovery] chat update failed', job.id, err)
        diag(`recover ${job.id.slice(0, 8)}: chat update failed`, String(err))
        return null
    }
}

const PENDING_DELETED_CHATS_KEY = 'pocketrisu.pendingDeletedChats.v1'

interface PendingDeletedChat {
    chatId: string
    ownerCharId?: string
    at: number
}

const memoryPendingDeletedChats = new Map<string, PendingDeletedChat>()
let pendingDeletedStorageDirty = false
let refreshDatabaseHook: (() => Promise<boolean>) | null = null

export function registerRecoveryDatabaseRefresher(fn: (() => Promise<boolean>) | null): void {
    refreshDatabaseHook = fn
}

function recoveryTargetKey(chatId: string, ownerCharId?: string): string {
    return `${ownerCharId ?? ''}\0${chatId}`
}

function readPendingDeletedMap(): Map<string, PendingDeletedChat> {
    if (pendingDeletedStorageDirty) {
        return new Map(memoryPendingDeletedChats)
    }
    try {
        if (typeof globalThis.localStorage !== 'undefined') {
            const raw = globalThis.localStorage.getItem(PENDING_DELETED_CHATS_KEY)
            if (!raw) {
                memoryPendingDeletedChats.clear()
                return new Map()
            }
            const parsed = JSON.parse(raw)
            if (!Array.isArray(parsed)) {
                memoryPendingDeletedChats.clear()
                return new Map()
            }
            const out = new Map<string, PendingDeletedChat>()
            for (const item of parsed) {
                if (item && typeof item.chatId === 'string' && item.chatId) {
                    const entry: PendingDeletedChat = {
                        chatId: item.chatId,
                        ...(typeof item.ownerCharId === 'string' && item.ownerCharId ? { ownerCharId: item.ownerCharId } : {}),
                        at: typeof item.at === 'number' && Number.isFinite(item.at) ? item.at : Date.now(),
                    }
                    out.set(recoveryTargetKey(entry.chatId, entry.ownerCharId), entry)
                }
            }
            memoryPendingDeletedChats.clear()
            for (const [k, v] of out) memoryPendingDeletedChats.set(k, v)
            return out
        }
    } catch { /* fall through to memory map */ }
    return new Map(memoryPendingDeletedChats)
}

function writePendingDeletedMap(map: Map<string, PendingDeletedChat>): void {
    memoryPendingDeletedChats.clear()
    for (const [k, v] of map) memoryPendingDeletedChats.set(k, v)
    try {
        if (typeof globalThis.localStorage !== 'undefined') {
            if (map.size === 0) {
                globalThis.localStorage.removeItem(PENDING_DELETED_CHATS_KEY)
            } else {
                globalThis.localStorage.setItem(PENDING_DELETED_CHATS_KEY, JSON.stringify([...map.values()]))
            }
            pendingDeletedStorageDirty = false
        }
    } catch {
        pendingDeletedStorageDirty = true
    }
}

function recordPendingDeletedChat(chatId: string, ownerCharId?: string): PendingDeletedChat {
    const map = readPendingDeletedMap()
    const entry: PendingDeletedChat = {
        chatId,
        ...(ownerCharId ? { ownerCharId } : {}),
        at: Date.now(),
    }
    map.set(recoveryTargetKey(chatId, ownerCharId), entry)
    writePendingDeletedMap(map)
    return entry
}

const pendingDeleteWatchers = new Map<string, { job: ModelJobRecord; cancel: () => void }>()

function prunePendingDeleteWatchers(): void {
    if (pendingDeleteWatchers.size === 0) return
    const remaining = [...readPendingDeletedMap().values()]
    for (const [jobId, watcher] of pendingDeleteWatchers) {
        if (!remaining.some(entry => matchesDeletedEntry(watcher.job, entry))) {
            pendingDeleteWatchers.delete(jobId)
            watcher.cancel()
        }
    }
}

function removePendingDeletedChat(key: string): void {
    const map = readPendingDeletedMap()
    if (map.delete(key)) {
        writePendingDeletedMap(map)
        prunePendingDeleteWatchers()
    }
}

function findPendingDeletedChat(chatId: string, ownerCharId?: string | null): PendingDeletedChat | undefined {
    const map = readPendingDeletedMap()
    if (ownerCharId) {
        const exact = map.get(recoveryTargetKey(chatId, ownerCharId))
        if (exact) return exact
    }
    const wildcard = map.get(recoveryTargetKey(chatId, undefined))
    if (wildcard) return wildcard
    if (!ownerCharId) {
        for (const entry of map.values()) {
            if (entry.chatId === chatId) return entry
        }
    }
    return undefined
}

export function resetPendingDeletedChats(): void {
    pendingDeletedStorageDirty = false
    memoryPendingDeletedChats.clear()
    for (const watcher of pendingDeleteWatchers.values()) watcher.cancel()
    pendingDeleteWatchers.clear()
    try {
        if (typeof globalThis.localStorage !== 'undefined') {
            globalThis.localStorage.removeItem(PENDING_DELETED_CHATS_KEY)
        }
    } catch { /* ignore storage errors */ }
}

function matchesDeletedEntry(job: ModelJobRecord, entry: PendingDeletedChat): boolean {
    if (!job || job.kind === 'aux' || job.chatId !== entry.chatId) return false
    if (entry.ownerCharId && job.ownerCharId) return job.ownerCharId === entry.ownerCharId
    if (!job.ownerCharId && entry.ownerCharId) {
        try {
            const chars = getDatabase()?.characters ?? []
            const localOwners = chars
                .filter((c) => c?.chats?.some((ch) => ch?.id === job.chatId))
                .map((c) => c?.chaId)
                .filter((id): id is string => typeof id === 'string' && id.length > 0)
            if (localOwners.length > 0 && !localOwners.includes(entry.ownerCharId)) return false
        } catch { /* test mocks may omit full db */ }
    }
    return true
}

async function listJobsStrict(filter: 'unclaimed' | 'active'): Promise<{ rows: ModelJobRecord[]; authoritative: boolean }> {
    const res = await fetch(`/api/model-jobs?${filter}=1`, { headers: await authHeader() })
    if (res.status === 404) return { rows: [], authoritative: false }
    if (!res.ok) throw new Error('Job discovery failed: ' + res.status)
    const parsed = await res.json().catch(() => null)
    if (!parsed || !Array.isArray(parsed.jobs)) {
        throw new Error('Job discovery returned malformed payload')
    }
    return { rows: parsed.jobs, authoritative: true }
}

async function fetchRecoveryJobRows(): Promise<{ rows: ModelJobRecord[]; authoritative: boolean }> {
    const headers = await authHeader()
    const snapshot = await fetch('/api/model-jobs?snapshot=1', { headers }).catch(() => null)
    if (!snapshot) throw new Error('Job snapshot failed: network error')
    if (snapshot.status !== 404 && snapshot.status !== 400 && !snapshot.ok) {
        throw new Error('Job snapshot failed: ' + snapshot.status)
    }
    const data = snapshot.ok ? await snapshot.json().catch(() => null) : null
    if (snapshot.ok && Array.isArray(data?.active) && Array.isArray(data?.unclaimed)) {
        return { rows: [...data.active, ...data.unclaimed], authoritative: true }
    }
    if (snapshot.ok && Array.isArray(data?.jobs)) {
        return { rows: data.jobs, authoritative: true }
    }
    // Fallback only when snapshot endpoint is absent (404 / older server).
    let activeError: unknown
    let activeAuth = false
    const active = await listJobsStrict('active')
        .then((r) => { activeAuth = r.authoritative; return r.rows })
        .catch((error) => { activeError = error; return [] as ModelJobRecord[] })
    const unclaimedRes = await listJobsStrict('unclaimed')
    if (activeError) throw activeError
    return { rows: [...active, ...unclaimedRes.rows], authoritative: activeAuth && unclaimedRes.authoritative }
}

async function claimJobDetailed(
    jobId: string,
    reason?: 'missing-chat' | 'chat-deleted',
    ownerCharId?: string,
): Promise<{ ok: boolean; ownerMismatch?: boolean }> {
    try {
        const headers = await authHeader()
        const init: RequestInit = reason
            ? {
                method: 'POST',
                headers: { 'content-type': 'application/json', ...headers },
                body: JSON.stringify({
                    reason,
                    ...(ownerCharId ? { ownerCharId } : {}),
                }),
            }
            : { method: 'POST', headers }
        const res = await fetch(`/api/model-jobs/${jobId}/claim`, init)
        if (res.ok) return { ok: true }
        if (res.status === 409) {
            const payload = await res.json().catch(() => null)
            if (payload?.code === 'CLAIM_OWNER_MISMATCH') {
                return { ok: false, ownerMismatch: true }
            }
        }
        return { ok: false }
    } catch {
        // Best effort: a missed claim is covered by generationId idempotency
        // on the next discovery pass.
        return { ok: false }
    }
}

async function claimJob(
    jobId: string,
    reason?: 'missing-chat' | 'chat-deleted',
    ownerCharId?: string,
): Promise<boolean> {
    return (await claimJobDetailed(jobId, reason, ownerCharId)).ok
}

function watchPendingDeletedJob(job: ModelJobRecord): void {
    if (!job?.id || pendingDeleteWatchers.has(job.id)) return
    let cancelled = false
    let timer: ReturnType<typeof setTimeout> | null = null
    let wake: (() => void) | undefined
    const cancel = () => {
        cancelled = true
        if (timer !== null) {
            clearTimeout(timer)
            timer = null
        }
        wake?.()
    }
    pendingDeleteWatchers.set(job.id, { job, cancel })
    void (async () => {
        const deadline = Date.now() + JOB_POLL_DEADLINE_MS
        let interval = JOB_POLL_INITIAL_MS
        try {
            while (!cancelled && Date.now() < deadline) {
                const activeEntries = [...readPendingDeletedMap().values()]
                if (!activeEntries.some(e => matchesDeletedEntry(job, e))) return
                await new Promise<void>(resolve => {
                    wake = resolve
                    timer = setTimeout(() => {
                        timer = null
                        resolve()
                    }, interval)
                })
                wake = undefined
                if (cancelled) return
                const currentEntries = [...readPendingDeletedMap().values()]
                if (!currentEntries.some(e => matchesDeletedEntry(job, e))) return
                interval = Math.min(JOB_POLL_MAX_MS, Math.round(interval * 1.5))
                let res: Response
                try {
                    res = await fetch(`/api/model-jobs/${job.id}`, { headers: await authHeader() })
                } catch {
                    continue
                }
                if (cancelled) return
                if (res.status === 404) {
                    if (pendingDeleteWatchers.get(job.id)?.cancel === cancel) pendingDeleteWatchers.delete(job.id)
                    requestDiscoveryRerun()
                    return
                }
                if (!res.ok) continue
                const current: ModelJobRecord | null = await res.json().catch(() => null)
                if (!current || current.status === 'running') continue
                if (pendingDeleteWatchers.get(job.id)?.cancel === cancel) pendingDeleteWatchers.delete(job.id)
                requestDiscoveryRerun()
                return
            }
        } finally {
            if (pendingDeleteWatchers.get(job.id)?.cancel === cancel) pendingDeleteWatchers.delete(job.id)
        }
    })()
}

async function drainPendingDeletedEntries(
    entries: PendingDeletedChat[],
    rows: ModelJobRecord[],
    authoritative: boolean,
): Promise<{ claimedIds: Set<string>; mismatchedIds: Set<string>; anyFailed: boolean; activeMatchedJobs: ModelJobRecord[] }> {
    const claimedIds = new Set<string>()
    const mismatchedIds = new Set<string>()
    const activeMatchedById = new Map<string, ModelJobRecord>()
    let anyFailed = false
    for (const entry of entries) {
        const key = recoveryTargetKey(entry.chatId, entry.ownerCharId)
        const activeMatches = rows.filter(job => !job.claimed && job.status === 'running' && matchesDeletedEntry(job, entry))
        for (const job of activeMatches) activeMatchedById.set(job.id, job)
        const unclaimedMatches = rows.filter(job =>
            !job.claimed
            && job.status !== 'running'
            && job.status !== 'aborted'
            && matchesDeletedEntry(job, entry)
        )
        let allAcked = true
        for (const job of unclaimedMatches) {
            if (claimedIds.has(job.id)) continue
            const res = await claimJobDetailed(job.id, 'chat-deleted', entry.ownerCharId)
            if (res.ok) claimedIds.add(job.id)
            else if (res.ownerMismatch) mismatchedIds.add(job.id)
            else {
                allAcked = false
                anyFailed = true
            }
        }
        if (authoritative && activeMatches.length === 0 && allAcked) {
            removePendingDeletedChat(key)
        }
    }
    return { claimedIds, mismatchedIds, anyFailed, activeMatchedJobs: [...activeMatchedById.values()] }
}

export async function releaseJobsForDeletedChat(chatId: string, ownerCharId?: string): Promise<void> {
    if (!chatId) return
    const entry = recordPendingDeletedChat(chatId, ownerCharId)
    try {
        const { rows, authoritative } = await fetchRecoveryJobRows()
        const { anyFailed, activeMatchedJobs } = await drainPendingDeletedEntries([entry], rows, authoritative)
        for (const job of activeMatchedJobs) watchPendingDeletedJob(job)
        if (!authoritative || anyFailed) scheduleRetryIfBudgeted()
    } catch {
        // Persist deletion intent across transient failures so discovery retries.
        scheduleRetryIfBudgeted()
    }
}

// Message shape mirrors the live write path (index.svelte.ts streaming push):
// data/saying/time/generationInfo, message-level chatId = generationId.
// generationInfo.model prefers the preset label persisted with the job, then
// falls back to the same formatter as the live path
// (generationInfo.model = getGenerationModelString(req.model)) so a recovered
// message shows the same model string a live one would, not "unknown".
// Jobs from older builds have neither recorded — leave the fields unset.
// Token counts fall back to provider-reported usage parsed from the journal.
function recoveredGenerationInfo(job: ModelJobRecord, usage?: AdapterUsage): Message['generationInfo'] {
    return {
        generationId: job.generationId ?? undefined,
        model: job.modelLabel ?? (job.model ? getGenerationModelString(job.model) : undefined),
        modelId: job.model ?? undefined,
        inputTokens: job.inputTokens ?? usage?.promptTokens,
        outputTokens: job.outputTokens ?? usage?.completionTokens,
        maxContext: job.maxContext ?? undefined,
    }
}

function mergeRecoveredGenerationInfo(message: Message, job: ModelJobRecord, usage?: AdapterUsage): boolean {
    const recovered = recoveredGenerationInfo(job, usage)
    const current = message.generationInfo ?? {}
    let changed = message.generationInfo === undefined
    for (const [key, value] of Object.entries(recovered)) {
        if (value !== undefined && current[key as keyof typeof current] === undefined) {
            Object.assign(current, { [key]: value })
            changed = true
        }
    }
    if (changed) message.generationInfo = current
    return changed
}

function insertRecoveredMessage(chat: Chat, chaId: string, job: ModelJobRecord, text: string, usage?: AdapterUsage): Message {
    const message: Message = {
        role: 'char',
        data: text,
        time: Date.now(),
        chatId: job.generationId ?? job.id,
        generationInfo: recoveredGenerationInfo(job, usage),
    }
    if (chaId) message.saying = chaId
    chat.message.push(message)
    return message
}

// Keep background failures in their originating chat when inline errors are enabled.
function insertJobError(chat: Chat, chaId: string, job: ModelJobRecord, error: string): void {
    const message: Message = {
        role: 'char',
        chatId: job.generationId ?? job.id,
        data: `\`\`\`risuerror\n${error}\n\`\`\``,
    }
    if (chaId) message.saying = chaId
    if (job.generationId || job.model || job.modelLabel) message.generationInfo = recoveredGenerationInfo(job)
    chat.message.push(message)
}

// Read a done job's journal and decode it to the final text. Non-2xx upstream
// means the provider answered with an HTTP error the recorder faithfully
// journaled — surface it as a failure, not a message. Throws (leaving the job
// unclaimed for the next boot) only when the journal itself is unreachable.
function recordJobRecoveryLog(
    job: ModelJobRecord,
    result: { ok: true, text: string, usage?: AdapterUsage } | { ok: false, error: string },
): void {
    recordRequestLog({
        timestamp: Date.now(),
        category: 'llm',
        // Recovered jobs are always main chat generations — aux jobs are
        // excluded from recovery by design (kind='aux').
        source: 'main',
        chatId: job.generationId ?? undefined,
        generationId: job.generationId ?? undefined,
        // The server stores origin+pathname (never the query string, which is
        // where query-auth providers put the key), so a recovered entry shows
        // the same endpoint a live one does. Older jobs predating that column
        // fall back to the adapter kind.
        url: job.targetOrigin ?? `https://model-job.local/${job.adapterKind ?? 'unknown'}`,
        model: job.model,
        method: 'POST',
        status: job.upstreamStatus ?? undefined,
        success: result.ok === true,
        route: 'job',
        streaming: job.streaming === true,
        // The server timed the upstream request; without this a recovered row
        // shows no duration while a live one does.
        durationMs: (typeof job.endedAt === 'number' && typeof job.createdAt === 'number')
            ? job.endedAt - job.createdAt
            : undefined,
        responseBody: result.ok === true ? result.text : undefined,
        errorMessage: result.ok === false ? result.error : undefined,
        // Harvested from the journal by the same adapter parsers a live run
        // uses, so a recovered generation counts in the usage statistics.
        inputTokens: result.ok === true ? result.usage?.promptTokens : undefined,
        outputTokens: result.ok === true ? result.usage?.completionTokens : undefined,
        cachedTokens: result.ok === true ? result.usage?.cachedTokens : undefined,
        reasoningTokens: result.ok === true ? result.usage?.reasoningTokens : undefined,
    })
}

async function readJobResult(job: ModelJobRecord): Promise<{ ok: true, text: string, usage?: AdapterUsage } | { ok: false, error: string }> {
    const res = await fetch(`/api/model-jobs/${job.id}/stream`, { headers: await authHeader() })
    if (!res.ok || !res.body) {
        throw new Error(`model job journal unavailable (HTTP ${res.status})`)
    }
    const headerStatus = Number(res.headers.get('x-model-job-upstream-status'))
    const upstreamStatus = job.upstreamStatus ?? (Number.isFinite(headerStatus) ? headerStatus : null)
    const upstreamOk = upstreamStatus !== null && upstreamStatus >= 200 && upstreamStatus < 300
    let receivedBytes = 0
    let reachedEof = false
    const body = res.body.pipeThrough(new TransformStream<Uint8Array, Uint8Array>({
        transform(chunk, controller) {
            receivedBytes += chunk.byteLength
            controller.enqueue(chunk)
        },
        flush() { reachedEof = true },
    }))

    let decoded: DecodedJournal | undefined
    let decodeError: unknown
    if (upstreamOk && job.streaming) {
        try {
            decoded = await decodeStreamingJournalDetailed(job.adapterKind, body)
        } catch (error) {
            decodeError = error
        }
        // SSE can finish before the HTTP body. Replay errors must leave the job unclaimed.
        if (!reachedEof) {
            if (body.locked && decodeError) throw decodeError
            await drainResponseBody(body)
        }
    } else {
        const raw = await new Response(body).text()
        if (upstreamOk) {
            try {
                decoded = decodeJsonJournalDetailed(job.adapterKind, raw)
            } catch (error) {
                decodeError = error
            }
        } else {
            decodeError = extractErrorMessage(raw) ?? `HTTP ${upstreamStatus ?? 'error'}`
        }
    }
    if (!matchesJournalLength(job.bytes, receivedBytes)) {
        throw new Error(`Incomplete model job journal: expected ${job.bytes} bytes, received ${receivedBytes}`)
    }
    if (decodeError !== undefined) return { ok: false, error: decodeError instanceof Error ? decodeError.message : String(decodeError) }
    if (!decoded?.text.trim()) return { ok: false, error: 'Recovered response was empty' }
    return { ok: true, text: decoded.text, usage: decoded.usage }
}

// A message carrying the job's generationId already exists, so the slot-in
// becomes a FILL rather than an insert. The live streaming path pushes its
// message before the first byte arrives (index.svelte.ts) — a client that died
// mid-stream therefore leaves a message holding only the bytes that made it to
// the browser, while the journal holds the whole response. That is exactly the
// case this feature exists for, so a plain "message exists → skip" would drop
// the recovered text on the floor.
//
// Shorter-or-equal recovered text means the live path had already finished and
// saved the message (only its claim was lost) — possibly after editoutput
// scripts / removeIncompleteResponse trimmed it — so it is left untouched.
// Length is the discriminator because per-chunk post-processing makes a prefix
// test unreliable; the residual trade-off is that a completed message whose
// claim was lost AND which post-processing shortened could be restored to raw
// text. That window is far smaller than the partial-response loss it prevents.
//
// Returns whether the message was actually filled (false on the leave-alone
// path, which needs no save).
function fillPartialMessage(message: Message, text: string): boolean {
    const prefix = message?.generationInfo?.continuationPrefix
    if (prefix) text = prefix + text
    if ((message.data?.length ?? 0) >= text.length) return false
    message.data = text
    syncSelectedSwipe(message)
    return true
}

// Slot one terminal job into its chat. Idempotent (design §4 safety rule 2):
// an existing message with this generationId is never duplicated — it is either
// left alone or filled in from the journal (see fillPartialMessage).
const inFlightRecoveries = new Map<string, Promise<boolean>>()

async function claimIfPendingDeleted(job: ModelJobRecord): Promise<{ handled: boolean; acked: boolean }> {
    const entry = findPendingDeletedChat(job.chatId, job.ownerCharId)
    if (!entry) {
        return { handled: false, acked: true }
    }
    const res = await claimJobDetailed(job.id, 'chat-deleted', entry.ownerCharId ?? job.ownerCharId ?? undefined)
    if (res.ownerMismatch) {
        return { handled: false, acked: true }
    }
    return { handled: true, acked: res.ok }
}

function recoverTerminalQueued(job: ModelJobRecord): Promise<boolean> {
    const pending = inFlightRecoveries.get(job.id)
    if (pending) return pending
    const recovery = recoverTerminal(job).finally(() => inFlightRecoveries.delete(job.id))
    inFlightRecoveries.set(job.id, recovery)
    return recovery
}

export async function recoverTerminalJob(job: ModelJobRecord): Promise<void> {
    await recoverTerminalQueued(job)
}

async function recoverTerminal(job: ModelJobRecord): Promise<boolean> {
    if (get(generationStates).get(chatGenKey(job.chatId))?.kind === 'live') {
        diag(`recover ${job.id.slice(0, 8)}: live send owns chat -> skipped`)
        return true
    }
    const delInitial = await claimIfPendingDeleted(job)
    if (delInitial.handled) return delInitial.acked

    let initial = await locateChat(job.chatId, job.ownerCharId)
    if (initial && shouldDeferForEditor(initial.char.chaId, job.chatId)) return false
    const recoveredBeforeRead = initial?.chat.unclaimedRecoveredJobIds?.includes(job.id)
    const result = job.status === 'done' && !recoveredBeforeRead ? await readJobResult(job) : null
    if (await forageStorage.getWriterLockState() === 'stale') {
        // Another writer has saved since this page loaded. Leave the job for a fresh page.
        diag(`recover ${job.id.slice(0, 8)}: stale writer -> deferred`)
        return false
    }
    let loc = findJobChat(job.chatId, initial?.char.chaId ?? job.ownerCharId)
    if (loc?.chat._placeholder) throw new Error('Recovery target changed during hydration')
    if (get(generationStates).get(chatGenKey(job.chatId))?.kind === 'live') return true
    if (loc && (isCharacterPreparing(loc.char.chaId) || isCharacterInMaintenance(loc.char.chaId))) return true

    const delAfterRead = await claimIfPendingDeleted(job)
    if (delAfterRead.handled) return delAfterRead.acked

    if (!loc) {
        if (!refreshDatabaseHook) {
            throw new Error('No database refresher registered before missing-chat claim')
        }
        const refreshed = await refreshDatabaseHook().catch(() => false)
        if (!refreshed) {
            throw new Error('Database refresh failed before missing-chat claim')
        }
        initial = await locateChat(job.chatId, job.ownerCharId)
        loc = findJobChat(job.chatId, initial?.char.chaId ?? job.ownerCharId)
        if (loc?.chat._placeholder) throw new Error('Recovery target changed during hydration')
        if (get(generationStates).get(chatGenKey(job.chatId))?.kind === 'live') return true
        if (loc && (isCharacterPreparing(loc.char.chaId) || isCharacterInMaintenance(loc.char.chaId))) return true

        const delAfterRefresh = await claimIfPendingDeleted(job)
        if (delAfterRefresh.handled) return delAfterRefresh.acked
    }
    if (!loc) {
        // Chat was deleted while the job ran — nothing to slot into.
        console.warn('[ModelJobRecovery] chat missing for job', job.id, '- claiming without slot-in')
        diag(`recover ${job.id.slice(0, 8)}: chat missing -> claim only`, `chatId=${job.chatId}`)
        return await claimJob(job.id, 'missing-chat')
    }
    if (job.status !== 'done' && job.status !== 'failed') return true
    const ownerCharId = loc.char.chaId
    const identity = job.generationId ?? job.id
    // A continuation reuses the original message id with new generation metadata.
    const matchesReply = (message: Message) => findPendingContinuation(message, identity) ||
        message?.generationInfo?.generationId === identity || message?.chatId === identity
    const outcome: { delivered?: Message, showError?: string, changedText?: boolean, hasResult?: boolean } = {}
    const saved = await persistRecoveryUpdate(loc, job, (chat, original) => {
        outcome.delivered = undefined
        outcome.showError = undefined
        outcome.changedText = false
        const receipts = chat.unclaimedRecoveredJobIds ?? []
        outcome.hasResult = receipts.includes(job.id) || result !== null || job.status === 'failed'
        if (!outcome.hasResult || receipts.includes(job.id)) return false

        const existing = chat.message.find(matchesReply)
        const oldReply = original.message.find(matchesReply)
        const remoteTextChanged = oldReply && existing && replyFingerprint(existing) !== replyFingerprint(oldReply)
        const pending = findPendingContinuation(existing, identity)
        if (job.status === 'failed' || result?.ok === false) {
            if (!existing && !oldReply) {
                const error = result?.ok === false ? result.error : job.error ?? 'Model request failed'
                if (!getDatabase()?.inlayErrorResponse) {
                    outcome.showError = error
                    return false
                }
                insertJobError(chat, ownerCharId, job, error)
                outcome.changedText = true
            }
        } else if (result?.ok === true) {
            if (!existing && !oldReply) {
                outcome.delivered = insertRecoveredMessage(chat, ownerCharId, job, result.text, result.usage)
                outcome.changedText = true
            } else if (existing && pending && !pending.discarded && !pending.applied && existing.generationInfo?.generationId !== identity) {
                if (!remoteTextChanged && existing.data === pending.prefix) {
                    existing.generationInfo = { ...recoveredGenerationInfo(job, result.usage), continuationPrefix: pending.prefix }
                    outcome.changedText = fillPartialMessage(existing, result.text)
                    markPendingContinuationApplied(existing, identity)
                }
            } else if (existing && !pending?.discarded &&
                (existing.generationInfo?.generationId === identity || (!pending && !existing.generationInfo?.generationId))) {
                const ordinary = !pending && existing.chatId === identity
                const fingerprint = pending?.appliedFingerprint ?? (ordinary ? existing.generatedReplyFingerprint : undefined)
                if (fingerprint === undefined ? !remoteTextChanged : fingerprint === replyFingerprint(existing)) {
                    mergeRecoveredGenerationInfo(existing, job, result.usage)
                    outcome.changedText = fillPartialMessage(existing, result.text)
                    if (outcome.changedText) {
                        if (pending) markPendingContinuationApplied(existing, identity)
                        else if (ordinary && fingerprint !== undefined) existing.generatedReplyFingerprint = replyFingerprint(existing)
                    }
                }
            }
            if (outcome.changedText && existing) outcome.delivered = existing
        }
        // Deleting the reply before a claim retry must never replay the job.
        chat.unclaimedRecoveredJobIds = [...receipts, job.id]
        return true
    })
    if (!saved || !outcome.hasResult) return false
    if (result) recordJobRecoveryLog(job, result)

    const shown = findJobChat(job.chatId, ownerCharId)
    if (outcome.changedText && shown?.chat === loc.chat) bumpReload(shown)
    const reply = outcome.delivered
    if (reply?.role === 'char' && reply.chatId && reply.data &&
        shown?.chat.message.some(message => message.chatId === reply.chatId && replyFingerprint(message) === replyFingerprint(reply))) {
        recordReplyReady({
            chaId: ownerCharId, chatId: job.chatId, messageId: reply.chatId,
            runId: (reply.generationInfo as { runId?: string })?.runId ?? identity,
            completedAt: job.endedAt ?? Date.now(),
        })
    }

    const claimed = await claimJob(job.id)
    if (!claimed) return false
    if (outcome.showError) {
        const charName = (loc.char as { name?: string }).name || loc.chat.name || 'chat'
        notifyError(language.errors.backgroundGenerationFailed
            .replace('{char}', charName).replace('{error}', outcome.showError), { source: 'model-job' })
    }
    if (saved.unclaimedRecoveredJobIds?.includes(job.id) || saved.message.some(message => findPendingContinuation(message, identity))) {
        const current = findJobChat(job.chatId, ownerCharId)
        if (current && !current.chat._placeholder) {
            await persistRecoveryUpdate(current, job, chat => {
                const ids = chat.unclaimedRecoveredJobIds
                const marked = ids?.includes(job.id)
                if (marked) {
                    const remaining = ids.filter(id => id !== job.id)
                    if (remaining.length) chat.unclaimedRecoveredJobIds = remaining
                    else delete chat.unclaimedRecoveredJobIds
                }
                const reply = chat.message.find(message => findPendingContinuation(message, identity))
                const removedLink = reply && removePendingContinuation(reply, identity)
                return Boolean(marked || removedLink)
            }, saved)
        }
    }
    return true
}

// --- running jobs -----------------------------------------------------------

// Jobs with a poll loop already attached in this session. Discovery re-runs on
// every return (see initModelJobRecovery), so without this a job would collect
// one poll loop per trigger — each racing to end the same guard.
const attachedJobs = new Set<string>()

// Reattach a job that is still running server-side: hold the per-chat send
// guard (client-side complement to the server's 409), publish a 'background'
// status entry, and poll until terminal → same slot-in as discovery.
export function attachRunningJob(job: ModelJobRecord): void {
    const genKey = chatGenKey(job.chatId)
    const registeredGenId = job.generationId ?? job.id
    if (attachedJobs.has(job.id)) return
    if (findPendingDeletedChat(job.chatId, job.ownerCharId)) return
    // A LIVE send still owns this chat — the job is this tab's own in-flight
    // request (a mid-generation return to the tab), not an orphan. Taking it
    // over would end the live generation's guard out from under it when the
    // poll finishes. The live path claims the job itself on completion.
    if (get(generationStates).get(genKey)?.kind === 'live') return
    diag(`attach ${job.id.slice(0, 8)}: running job reattached`, `chatId=${job.chatId}`)
    // 'background' kind: holds the per-chat send guard without flipping the
    // global doingChat (which would lock every send UI for up to the poll
    // deadline). Survives endAllGenerations cleanup writes for the same reason.
    let ownerChar: DbCharacter | undefined
    try {
        ownerChar = getDatabase()?.characters?.find((c) => (!job.ownerCharId || c?.chaId === job.ownerCharId) && c?.chats?.some((ch) => ch?.id === job.chatId))
    } catch { /* test mocks may omit full db */ }

    const ownerId = job.ownerCharId ?? ownerChar?.chaId
    if (ownerId && (isCharacterInMaintenance(ownerId) || isCharacterPreparing(ownerId) ||
        shouldDeferForEditor(ownerId, job.chatId))) return
    attachedJobs.add(job.id)
    let controller: AbortController | undefined
    if (!get(generationStates).has(genKey)) {
        startGeneration(genKey, registeredGenId, 'background', job.ownerCharId ?? ownerChar?.chaId)
        // Wire the Stop button: aborting DELETEs the job (server aborts the
        // upstream), stops the poll loop, and releases guard + status.
        controller = new AbortController()
        registerAbort(genKey, controller)
    }
    const statusId = statusEnabled() ? registeredGenId : undefined
    if (statusId) {
        safeStatus(() => startStatus(statusId, {
            kind: 'main',
            label: job.adapterKind ?? 'model',
            chatId: job.chatId,
            chaId: job.ownerCharId ?? ownerChar?.chaId,
            chatName: ownerChar?.chats.find(c => c?.id === job.chatId)?.name,
            runId: registeredGenId,
            charName: ownerChar?.name || undefined,
            phase: 'background',
            now: Date.now(),
        }))
    }
    void pollRunningJob(job, genKey, registeredGenId, statusId, controller?.signal)
        .finally(() => attachedJobs.delete(job.id))
}

async function pollRunningJob(
    job: ModelJobRecord,
    genKey: string,
    registeredGenId: string,
    statusId: string | undefined,
    abortSignal?: AbortSignal,
): Promise<void> {
    const deadline = Date.now() + JOB_POLL_DEADLINE_MS
    let interval = JOB_POLL_INITIAL_MS
    const finish = (outcome: 'done' | 'failed' | 'aborted', error?: string) => {
        // Only release the guard if it is still OUR registration (a completed
        // recovery must not end a generation the user started afterwards).
        if (get(generationStates).get(genKey)?.generationId === registeredGenId) {
            endGeneration(genKey, { generationId: registeredGenId })
        }
        if (statusId) {
            safeStatus(() => endStatus(statusId, outcome, { now: Date.now(), error }))
        }
    }
    let wake: (() => void) | undefined
    const onAbort = () => wake?.()
    abortSignal?.addEventListener('abort', onAbort, { once: true })
    let cancelConfirmed = false
    let lastAttemptedStopRequestedAt: number | undefined
    const getStopAttemptToken = (): number | undefined => {
        const cur = get(generationStates).get(genKey)
        if (cur?.generationId === registeredGenId && cur.stopRequestedAt !== undefined) {
            return cur.stopRequestedAt
        }
        return abortSignal?.aborted ? -1 : undefined
    }
    const hasPendingStop = (): boolean => {
        if (cancelConfirmed) return false
        const token = getStopAttemptToken()
        return token !== undefined && token !== lastAttemptedStopRequestedAt
    }
    const unsubGen = generationStates.subscribe((m) => {
        const cur = m.get(genKey)
        if (
            !cancelConfirmed
            && cur?.generationId === registeredGenId
            && cur.stopRequestedAt !== undefined
            && cur.stopRequestedAt !== lastAttemptedStopRequestedAt
        ) {
            wake?.()
        }
    })
    try {
        while (Date.now() < deadline) {
            if (!hasPendingStop()) {
                await new Promise<void>(resolve => {
                    const timer = setTimeout(() => {
                        wake = undefined
                        resolve()
                    }, interval)
                    wake = () => {
                        wake = undefined
                        clearTimeout(timer)
                        resolve()
                    }
                })
            }
            const stopToken = getStopAttemptToken()
            if (!cancelConfirmed && stopToken !== undefined && stopToken !== lastAttemptedStopRequestedAt) {
                lastAttemptedStopRequestedAt = stopToken
                let cancelFailed = false
                try {
                    const cancelled = await cancelModelJob(job.id)
                    if (cancelled.status === 404 || cancelled.status === 405) {
                        cancelConfirmed = true
                    } else if (cancelled.ok) {
                        const record = await cancelled.json().catch(() => ({}))
                        if (record.aborted || record.status === 'aborted' || record.job?.status === 'aborted') { finish('aborted'); return }
                        cancelConfirmed = true
                    } else {
                        cancelFailed = true
                    }
                } catch {
                    cancelFailed = true
                }
                if (cancelFailed) {
                    markStopFailed(genKey, registeredGenId)
                    notifyWarning(language.requestStatus.stopFailed)
                }
            }
            interval = Math.min(JOB_POLL_MAX_MS, Math.round(interval * 1.5))
            let res: Response
            try {
                res = await fetch(`/api/model-jobs/${job.id}`, { headers: await authHeader() })
            } catch {
                continue // transient network failure — keep polling
            }
            if (res.status === 404) {
                // Job deleted out from under us (aborted/cleaned elsewhere).
                finish('aborted')
                return
            }
            if (!res.ok) continue
            let current: ModelJobRecord
            try {
                current = await res.json()
            } catch {
                continue
            }
            if (current.status === 'running') {
                if (findPendingDeletedChat(job.chatId, job.ownerCharId)) {
                    finish('aborted')
                    watchPendingDeletedJob({ ...job, ...current })
                    return
                }
                continue
            }
            diag(`poll ${job.id.slice(0, 8)}: terminal status=${current.status}`)
            if (current.status !== 'aborted') {
                try {
                    const settled = await recoverTerminalQueued({ ...job, ...current })
                    if (!settled) scheduleRetryIfBudgeted()
                } catch (err) {
                    console.warn('[ModelJobRecovery] slot-in after poll failed', job.id, err)
                    diag(`poll ${job.id.slice(0, 8)}: slot-in threw`, String(err))
                    scheduleRetryIfBudgeted()
                }
            }
            finish(current.status, current.status === 'failed' ? current.error : undefined)
            return
        }
    } finally {
        unsubGen()
        abortSignal?.removeEventListener('abort', onAbort)
    }
    // Deadline can only expire when the status endpoint was unreachable the
    // whole window — the job itself may well have finished fine. Give up
    // SILENTLY: no failure toast (the entry is dismissed outright), no claim,
    // so the next boot's discovery slots the result in.
    console.warn('[ModelJobRecovery] poll deadline exceeded for job', job.id, '- giving up (next boot recovers)')
    if (get(generationStates).get(genKey)?.generationId === registeredGenId) {
        endGeneration(genKey, { generationId: registeredGenId })
    }
    if (statusId) {
        safeStatus(() => clearStatus(statusId))
    }
}

// --- pending sends (resumable-send evaluation) ------------------------------

// Records younger than this are never evaluated: a fresh record most likely
// belongs to a send still running somewhere (the pre-request pipeline shows no
// job in jobChatIds — translate/hypa ride relay-only aux jobs keyed by their
// own ids), possibly on ANOTHER device. Past this age any real pipeline has
// long since either fired its main job or died.
export const PENDING_SEND_MIN_AGE_MS = 3 * 60 * 1000

export interface PendingSendJobEvidence {
    id?: string
    chatId: string
    ownerCharId?: string | null
    generationId?: string | null
    status: string
    settled?: boolean
}

export interface EvaluatePendingSendOptions {
    refreshDb?: () => Promise<boolean>
    onDeferred?: () => void
}

async function locateChatWithHydrationFlag(
    chatId: string,
    ownerCharId?: string | null,
): Promise<{ loc: LocatedChat | null; hydratedFresh: boolean }> {
    const initial = findJobChat(chatId, ownerCharId)
    const wasPlaceholder = Boolean(initial?.chat?._placeholder)
    const loc = await locateChat(chatId, ownerCharId)
    return {
        loc,
        hydratedFresh: wasPlaceholder && Boolean(loc && !loc.chat._placeholder),
    }
}

function classifyChatForPendingSend(
    messages: readonly any[],
    record: PendingSendRecord,
): 'concluded' | 'resumable' | 'mismatch' {
    if (
        record.generationId
        && messages.some((m) => m?.generationInfo?.generationId === record.generationId || m?.chatId === record.generationId)
    ) {
        return 'concluded'
    }
    const last = messages.length > 0 ? messages[messages.length - 1] : undefined
    if (last && last.role === 'user' && last.chatId === record.userMessageId) {
        return 'resumable'
    }
    return 'mismatch'
}

// Decide what an interrupted send's tombstone means, AFTER the job passes of
// the same discovery ran (their slot-ins feed the checks below).
//
// The record is NOT consumed here. Concluded outcomes clear it; a resumable
// one stays on the server until the resume path atomically CLAIMS it
// (claimPendingSend) right before re-running — that claim is what makes the
// re-run at-most-once across devices and reloads, and a flag lost to a reload
// simply gets re-flagged by the next discovery instead of evaporating.
//
// Returns the chat's display name when it was NEWLY flagged (for the notice),
// null otherwise.
// Stub metadata helpers are shared in src/ts/storage/chatBodyDigest.ts so both
// placeholder hydration and pending-send recovery preserve concurrent metadata edits.

function isLocatedChatLocallyDirty(loc: LocatedChat | null): boolean {
    if (!loc) return false
    const knownDigest = getSyncedChatBodyDigest(loc.char.chaId, loc.chat.id)
    return Boolean(knownDigest && computeClientChatBodyDigest(loc.chat) !== knownDigest)
}

function clearPendingSendForRecord(record: PendingSendRecord): void {
    clearPendingSend(
        record.chatId,
        record.generationId ?? '',
        record.ownerCharId ?? '',
        record.userMessageId ?? '',
        record.createdAt,
    )
}

export async function evaluatePendingSend(
    record: PendingSendRecord,
    jobs: readonly PendingSendJobEvidence[] = [],
    options?: EvaluatePendingSendOptions,
): Promise<string | null> {
    // A LIVE send in this tab still owns the chat: the record is protecting an
    // in-flight send (discovery fires on tab-return mid-send). Touch nothing.
    if (get(generationStates).get(chatGenKey(record.chatId))?.kind === 'live') return null
    if (typeof record.createdAt === 'number'
        && Date.now() - record.createdAt < PENDING_SEND_MIN_AGE_MS) {
        return null // possibly still running (maybe on another device) — let it age
    }
    if (!record.ownerCharId || !record.userMessageId) {
        clearPendingSendForRecord(record)
        return null
    }
    const recordOwner = record.ownerCharId
    const matchingJobs = jobs.filter((job) =>
        job?.chatId === record.chatId && (!job.ownerCharId || job.ownerCharId === recordOwner)
    )
    // Exact generation match on the same owner proves THIS send's main request fired.
    if (
        record.generationId
        && matchingJobs.some((job) => job.ownerCharId === recordOwner && job.generationId === record.generationId)
    ) {
        clearPendingSendForRecord(record)
        return null
    }
    // Defer when an unsettled/running job for this chat has ambiguous provenance
    // (legacy ownerless/generationless row) or is actively running — an older
    // finished g1 for the same chat must NEVER delete a newer valid g2 send.
    if (matchingJobs.some((job) =>
        job.status === 'running'
        || (!job.settled && (!job.ownerCharId || !job.generationId || !record.generationId))
    )) {
        options?.onDeferred?.()
        return null
    }

    if (shouldDeferForEditor(recordOwner, record.chatId)) return null
    let { loc, hydratedFresh } = await locateChatWithHydrationFlag(record.chatId, recordOwner)
    if (get(generationStates).get(chatGenKey(record.chatId))?.kind === 'live' ||
        shouldDeferForEditor(recordOwner, record.chatId)) return null
    let localOutcome = loc ? classifyChatForPendingSend(loc.chat.message ?? [], record) : null
    if (loc && localOutcome === 'concluded') {
        const liveLoc = findJobChat(record.chatId, recordOwner)
        if (!liveLoc || liveLoc.chat !== loc.chat || isLocatedChatLocallyDirty(liveLoc)) {
            options?.onDeferred?.()
            return null
        }
        clearPendingSendForRecord(record)
        return null
    }
    if (!loc || localOutcome === 'mismatch') {
        const refreshFn = options?.refreshDb
            ?? (refreshDatabaseHook ? () => refreshDatabaseHook!().catch(() => false) : null)
        if (!refreshFn || !(await refreshFn().catch(() => false))) {
            options?.onDeferred?.()
            return null
        }
        if (get(generationStates).get(chatGenKey(record.chatId))?.kind === 'live') return null
        const postRefresh = await locateChatWithHydrationFlag(record.chatId, recordOwner)
        if (get(generationStates).get(chatGenKey(record.chatId))?.kind === 'live') return null
        loc = postRefresh.loc
        hydratedFresh = postRefresh.hydratedFresh
        if (!loc) {
            if (typeof fetchChatFromServer === 'function') {
                let unlistedBody: Chat | null
                try {
                    unlistedBody = await fetchChatFromServer(recordOwner, -1, record.chatId)
                } catch {
                    options?.onDeferred?.()
                    return null
                }
                if (get(generationStates).get(chatGenKey(record.chatId))?.kind === 'live') return null
                const liveAfterFetch = findJobChat(record.chatId, recordOwner)
                if (liveAfterFetch) {
                    options?.onDeferred?.()
                    return null
                }
                if (unlistedBody) {
                    if (!Array.isArray(unlistedBody.message)) {
                        options?.onDeferred?.()
                        return null
                    }
                    if (classifyChatForPendingSend(unlistedBody.message, record) === 'resumable') {
                        options?.onDeferred?.()
                        return null
                    }
                }
            }
            clearPendingSendForRecord(record)
            return null
        }
        localOutcome = classifyChatForPendingSend(loc.chat.message ?? [], record)
        if (localOutcome === 'concluded') {
            const liveLoc = findJobChat(record.chatId, recordOwner)
            if (!liveLoc || liveLoc.chat !== loc.chat || isLocatedChatLocallyDirty(liveLoc)) {
                options?.onDeferred?.()
                return null
            }
            clearPendingSendForRecord(record)
            return null
        }
        if (localOutcome === 'mismatch') {
            if (isLocatedChatLocallyDirty(loc)) {
                options?.onDeferred?.()
                return null
            }
            if (!hydratedFresh && typeof fetchChatFromServer === 'function') {
                const chatIdx = loc.char.chats.indexOf(loc.chat)
                const preFetchChat = loc.chat
                const preFetchDigest = computeClientChatBodyDigest(preFetchChat)
                const preFetchMeta = captureChatStubMetadata(preFetchChat)
                let freshChat: Chat | null
                try {
                    freshChat = chatIdx >= 0 ? await fetchChatFromServer(loc.char.chaId, chatIdx, loc.chat.id) : null
                } catch {
                    options?.onDeferred?.()
                    return null
                }
                if (get(generationStates).get(chatGenKey(record.chatId))?.kind === 'live' ||
                    shouldDeferForEditor(recordOwner, record.chatId)) return null
                const liveLoc = findJobChat(record.chatId, recordOwner)
                const liveIdx = liveLoc ? liveLoc.char.chats.indexOf(liveLoc.chat) : -1
                if (
                    !liveLoc
                    || liveIdx === -1
                    || liveLoc.chat !== preFetchChat
                    || isLocatedChatLocallyDirty(liveLoc)
                    || computeClientChatBodyDigest(liveLoc.chat) !== preFetchDigest
                ) {
                    options?.onDeferred?.()
                    return null
                }
                if (!freshChat) {
                    if (!chatStubMetadataEqual(preFetchMeta, liveLoc.chat)) {
                        options?.onDeferred?.()
                        return null
                    }
                    clearPendingSendForRecord(record)
                    return null
                }
                if (!Array.isArray(freshChat.message)) {
                    options?.onDeferred?.()
                    return null
                }
                const freshMsgs = freshChat.message
                const freshOutcome = classifyChatForPendingSend(freshMsgs, record)
                if (freshOutcome !== 'resumable') {
                    if (!chatStubMetadataEqual(preFetchMeta, liveLoc.chat)) {
                        options?.onDeferred?.()
                        return null
                    }
                    clearPendingSendForRecord(record)
                    return null
                }
                freshChat.isStreaming = false
                freshChat.activeStreamingDisplayOptimizationMode = undefined
                preserveChatStubMetadata(preFetchMeta, liveLoc.chat, freshChat)
                recordSyncedChatBody(liveLoc.char.chaId, freshChat.id || record.chatId, freshChat)
                liveLoc.char.chats[liveIdx] = freshChat
                loc = { char: liveLoc.char, chat: freshChat }
                bumpReload(loc)
            } else {
                const liveLoc = findJobChat(record.chatId, recordOwner)
                if (!liveLoc || liveLoc.chat !== loc.chat || isLocatedChatLocallyDirty(liveLoc)) {
                    options?.onDeferred?.()
                    return null
                }
                clearPendingSendForRecord(record)
                return null
            }
        }
    }

    if (shouldDeferForEditor(recordOwner, record.chatId)) return null
    const alreadyFlagged = hasResumable(get(resumableSends), record.chatId, recordOwner)
    markResumable(record.chatId, record.generationId ?? '', recordOwner, record.userMessageId, record.createdAt)
    if (alreadyFlagged) return null
    return (loc.char as { name?: string }).name || loc.chat.name || record.chatId
}

let deferredDiscoveryTimer: ReturnType<typeof setTimeout> | null = null
function scheduleDeferredDiscovery(delayMs: number): void {
    if (deferredDiscoveryTimer !== null) clearTimeout(deferredDiscoveryTimer)
    deferredDiscoveryTimer = setTimeout(() => {
        deferredDiscoveryTimer = null
        requestDiscoveryRerun()
    }, delayMs)
}

let retryDiscoveryTimer: ReturnType<typeof setTimeout> | null = null
let retryGeneration = 0
let rerunDiscoveryRequested = false
function requestDiscoveryRerun(): void {
    if (recoveryInFlight) {
        rerunDiscoveryRequested = true
        return
    }
    void recoverModelJobs()
}
function scheduleDiscoveryRetry(delayMs: number): void {
    if (retryDiscoveryTimer !== null) clearTimeout(retryDiscoveryTimer)
    retryDiscoveryTimer = setTimeout(() => {
        retryDiscoveryTimer = null
        requestDiscoveryRerun()
    }, delayMs)
}
function clearDiscoveryRetry(): void {
    if (retryDiscoveryTimer !== null) clearTimeout(retryDiscoveryTimer)
    retryDiscoveryTimer = null
}

async function discoverPendingSends(jobEvidence: readonly PendingSendJobEvidence[]): Promise<{ newNames: string[]; failed: boolean }> {
    let listRes: { records: PendingSendRecord[]; authoritative: boolean }
    try {
        listRes = await listPendingSendsStrict()
    } catch (err) {
        console.warn('[ModelJobRecovery] pending-sends list failed', err)
        return { newNames: [], failed: true }
    }
    if (!listRes.authoritative) return { newNames: [], failed: false }
    const records = listRes.records
    const newNames: string[] = []
    let failed = false
    let refreshAttempted = false
    let refreshResult = false
    const refreshDbOnce = async (): Promise<boolean> => {
        if (refreshAttempted) return refreshResult
        refreshAttempted = true
        if (!refreshDatabaseHook) return false
        refreshResult = await refreshDatabaseHook().catch(() => false)
        return refreshResult
    }
    for (const record of records) {
        try {
            const name = await evaluatePendingSend(record, jobEvidence, {
                refreshDb: refreshDbOnce,
                onDeferred: () => { failed = true },
            })
            if (name !== null) newNames.push(name)
        } catch (err) {
            failed = true
            console.warn('[ModelJobRecovery] pending-send evaluation failed', record?.chatId, err)
        }
    }
    const remaining = records
        .map((r) => typeof r.createdAt === 'number'
            ? PENDING_SEND_MIN_AGE_MS - (Date.now() - r.createdAt) : 0)
        // Clamp: a future createdAt (server/client clock skew) must not
        // stretch the deferral beyond one full gate period.
        .map((ms) => Math.min(ms, PENDING_SEND_MIN_AGE_MS))
        .filter((ms) => ms > 0)
    if (remaining.length > 0) {
        scheduleDeferredDiscovery(Math.min(...remaining) + 5_000)
    }
    return { newNames, failed }
}

let recoveryInFlight: Promise<void> | null = null

// Discovery retry policy: a return-triggered pass often races the radio coming
// back up — visibilitychange fires the moment the tab resumes, while the
// network needs a few more seconds. A silent give-up there strands finished
// jobs until the NEXT return (the exact failure observed in the field: the
// resume-time pass died on an unreachable job API and the response sat
// unclaimed while the user regenerated). Bounded backoff, reset on any
// successful pass — never an open-ended poll.
const DISCOVERY_RETRY_MAX = 3
const DISCOVERY_RETRY_BASE_MS = 3000
let discoveryRetries = 0

// Discovery pass. Never throws, and is a no-op when the job API is unreachable
// or returns nothing. NOT gated on the nodeOnlyServerSideRequests toggle: jobs
// created before the toggle was switched off must still be recovered.
//
// Re-runnable, and collapses concurrent callers onto one in-flight pass. Both
// halves are idempotent: recoverTerminalJob fills rather than duplicates
// (matching on generationId), and attachRunningJob is guarded per job id.
export async function recoverModelJobs(): Promise<void> {
    if (recoveryInFlight) return recoveryInFlight
    recoveryInFlight = runDiscovery().finally(() => {
        recoveryInFlight = null
        if (rerunDiscoveryRequested) {
            rerunDiscoveryRequested = false
            void recoverModelJobs()
        }
    })
    return recoveryInFlight
}

async function runDiscovery(): Promise<void> {
    const retryGenAtStart = retryGeneration
    try {
        const { rows, authoritative } = await fetchRecoveryJobRows()
        const jobs = new Map<string, ModelJobRecord>()
        for (const row of rows) {
            if (row.kind === 'aux' || row.claimed || row.status === 'aborted') continue
            if (row.status !== 'running' || !jobs.has(row.id)) jobs.set(row.id, row)
        }
        let activeJobs = [...jobs.values()].filter(job => job.status === 'running')
        let unclaimedJobs = [...jobs.values()].filter(job => job.status !== 'running')
        let jobFailures = false
        const pendingDeletes = [...readPendingDeletedMap().values()]
        if (pendingDeletes.length > 0) {
            const { claimedIds, mismatchedIds, anyFailed, activeMatchedJobs } = await drainPendingDeletedEntries(pendingDeletes, [...activeJobs, ...unclaimedJobs], authoritative)
            for (const job of activeMatchedJobs) watchPendingDeletedJob(job)
            if (anyFailed || !authoritative) jobFailures = true
            activeJobs = activeJobs.filter(job => !pendingDeletes.some(entry => matchesDeletedEntry(job, entry)))
            unclaimedJobs = unclaimedJobs.filter(job =>
                !claimedIds.has(job.id)
                && (mismatchedIds.has(job.id) || !pendingDeletes.some(entry => matchesDeletedEntry(job, entry)))
            )
        }
        if (unclaimedJobs.length > 0 || activeJobs.length > 0) {
            diag(`discovery: unclaimed=${unclaimedJobs.length} active=${activeJobs.length}`)
        }
        // Sequential on purpose: slot-ins mutate the DB and a failure on one
        // job must not stop the rest. A swallowed per-job failure still counts
        // against the pass for retry purposes: the list fetch succeeding while
        // the journal read dies (network came back mid-pass) must not strand
        // the job until the next return — the exact failure mode the retry
        // exists for. Genuinely broken jobs cannot loop: the budget is bounded.
        const settledJobIds = new Set<string>()
        for (const job of unclaimedJobs) {
            try {
                const settled = await recoverTerminalQueued(job)
                if (settled) settledJobIds.add(job.id)
                else jobFailures = true
            } catch (err) {
                jobFailures = true
                console.warn('[ModelJobRecovery] recovery failed for job', job?.id, err)
            }
        }
        for (const job of activeJobs) {
            if (findPendingDeletedChat(job.chatId, job.ownerCharId)) continue
            try {
                attachRunningJob(job)
            } catch (err) {
                jobFailures = true
                console.warn('[ModelJobRecovery] reattach failed for job', job?.id, err)
            }
        }
        // Pending sends AFTER the job passes: their slot-ins/attachments feed
        // the concluded-checks in evaluatePendingSend.
        const jobEvidence: PendingSendJobEvidence[] = [
            ...unclaimedJobs.map((job) => ({
                id: job.id,
                chatId: job.chatId,
                ownerCharId: job.ownerCharId,
                generationId: job.generationId,
                status: job.status,
                settled: settledJobIds.has(job.id),
            })),
            ...activeJobs.map((job) => ({
                id: job.id,
                chatId: job.chatId,
                ownerCharId: job.ownerCharId,
                generationId: job.generationId,
                status: job.status,
                settled: false,
            })),
        ]
        if (authoritative) {
            const { newNames, failed: pendingFailed } = await discoverPendingSends(jobEvidence)
            if (pendingFailed) jobFailures = true
            if (newNames.length > 0) {
                // NEWLY flagged only — repeated discovery passes (every tab
                // return) must not re-toast flags the user already saw. Not gated
                // on showRequestStatus: this explains a generation that will start
                // by itself, which is functional, not cosmetic. The flagged chat
                // resumes when opened (DefaultChatScreen's effect).
                safeStatus(() => notifyInfo(
                    language.pendingSendNotice.replace('{chars}', newNames.join(', '))))
            }
        } else {
            jobFailures = true
        }
        if (jobFailures) {
            scheduleRetryIfBudgeted()
        } else if (retryGeneration === retryGenAtStart) {
            discoveryRetries = 0
            clearDiscoveryRetry()
        }
    } catch (err) {
        console.warn('[ModelJobRecovery] discovery failed', err)
        scheduleRetryIfBudgeted()
    }
}

function scheduleRetryIfBudgeted(): void {
    if (discoveryRetries >= DISCOVERY_RETRY_MAX) return
    retryGeneration += 1
    scheduleDiscoveryRetry(DISCOVERY_RETRY_BASE_MS * 2 ** discoveryRetries)
    discoveryRetries += 1
}

let triggersInstalled = false

// Bootstrap hook (called from bootstrap.ts loadData). Runs discovery now and on
// every RETURN afterwards, not just at page load.
//
// Why the extra triggers: a page load is not the only way a client comes back.
// A tab that stays alive while the network drops (screen lock, wifi↔cellular —
// the dominant remote-mobile pattern) loses the journal tail while the job keeps
// running server-side. With boot-only discovery that response would sit
// unclaimed until the user manually reloaded the app; the transport already
// supports reattaching (§1 ③ replay + live tail), only the trigger was missing.
export function initModelJobRecovery(): void {
    if (triggersInstalled) return
    triggersInstalled = true
    // Each real return grants a fresh retry budget: an earlier exhausted
    // backoff (network stayed down) must not mute the retries of a later,
    // unrelated return.
    document.addEventListener('visibilitychange', () => {
        if (document.visibilityState !== 'visible') return
        discoveryRetries = 0
        void recoverModelJobs()
    })
    window.addEventListener('online', () => {
        discoveryRetries = 0
        void recoverModelJobs()
    })
    void recoverModelJobs()
}
