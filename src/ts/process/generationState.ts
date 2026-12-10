import { derived, get, writable, type Readable } from "svelte/store"

// Per-chat generation state, keyed by the REAL chat id (chat.id) — not the
// per-request generationId that flows through request args as `chatId` (see
// .agent/notes/generation-state-keying.md §1-bis). Keyed-Map pattern modeled
// on status/requestStatus.ts.
//
// Compatibility layer: the historical global stores `doingChat` /
// `chatProcessStage` live here (re-exported from process/index.svelte for
// existing consumers) and are fed from the map, so with a single active
// generation behavior is unchanged. All lifecycle writes go through the
// helpers below so the stores and the map never diverge.
//
// Non-persistent, memory only: never touches db/localStorage/.bin.

export interface GenState {
    generationId: string
    chaId?: string
    // 'live' = a send running in this client (feeds the global doingChat
    // compat store). 'background' = a server-side job reattached by
    // jobRecovery: it holds the per-chat send guard but must NOT flip the
    // global doingChat (that would lock every send UI and character switching
    // for up to the job-poll deadline).
    kind: 'live' | 'background'
    abortController?: AbortController
    stage: number
    startedAt: number
}

export const generationStates = writable<Map<string, GenState>>(new Map())

// Compat stores. Kept writable: Suggestion.svelte pulses doingChat true→false
// to retrigger its subscriber (only while nothing is generating, so the pulse
// cannot diverge from the map).
export const doingChat = writable(false)
export const chatProcessStage = writable(0)

export const isAnyGenerating: Readable<boolean> = derived(generationStates, (m) => m.size > 0)
export const generatingCharacterIds: Readable<Set<string>> = derived(generationStates, (m) => {
    const ids = new Set<string>()
    for (const entry of m.values()) {
        if (entry.chaId) ids.add(entry.chaId)
    }
    return ids
})

// Abort controllers registered by the UI before sendChat creates the map entry
// (the screen creates the controller, then sendChat registers the generation).
// Entries are copied — not moved — into the generation and survive the
// end/restart churn of auto-continue/resend (those endGeneration calls pass
// keepPendingAbort) so the Stop button can still reach the controller
// mid-send. A terminal endGeneration deletes the entry so a later unrelated
// generation cannot adopt a stale controller. Overwritten by the next
// registerAbort for the chat.
const pendingAborts = new Map<string, AbortController>()

// Legacy chats can lack chat.id; those share one fallback key so the guard and
// cleanup still pair up (same single-generation behavior as before).
export function chatGenKey(chatId: string | undefined): string {
    return chatId ?? 'nochat'
}

// Global compat store = "any LIVE generation running". Background entries hold
// only the per-chat guard. Exported so the Suggestion.svelte pulse can
// re-converge the store with the map after its true→false toggle.
export function syncDoingChat(): void {
    let anyLive = false
    for (const entry of get(generationStates).values()) {
        if (entry.kind === 'live') {
            anyLive = true
            break
        }
    }
    doingChat.set(anyLive)
}

// Counts BOTH kinds: a chat with a background job must still block a new send.
export function isChatGenerating(chatKey: string): boolean {
    return get(generationStates).has(chatKey)
}

export function getCharacterGeneration(chaId: string | undefined): { chatKey: string, state: GenState } | null {
    if (!chaId) return null
    for (const [chatKey, state] of get(generationStates)) {
        if (state.chaId === chaId) return { chatKey, state }
    }
    return null
}

export function isCharacterGenerating(chaId: string | undefined): boolean {
    return getCharacterGeneration(chaId) !== null
}

export function getChatGenerationStage(chatKey: string): number {
    return get(generationStates).get(chatKey)?.stage ?? 0
}

export function startGeneration(
    chatKey: string,
    generationId: string,
    kindOrOpts: 'live' | 'background' | { kind?: 'live' | 'background', chaId?: string } = 'live'
): void {
    const kind = typeof kindOrOpts === 'string' ? kindOrOpts : (kindOrOpts.kind ?? 'live')
    const chaId = typeof kindOrOpts === 'string' ? undefined : kindOrOpts.chaId
    const abortController = pendingAborts.get(chatKey)
    generationStates.update((m) => {
        const next = new Map(m)
        next.set(chatKey, { generationId, chaId, kind, abortController, stage: 0, startedAt: Date.now() })
        return next
    })
    syncDoingChat()
}

// Updates both the per-chat stage inside `generationStates` and the global
// compat store (`chatProcessStage`) for legacy consumers.
export function setGenerationStage(chatKey: string, stage: number): void {
    generationStates.update((m) => {
        const cur = m.get(chatKey)
        if (!cur || cur.stage === stage) return m
        const next = new Map(m)
        next.set(chatKey, { ...cur, stage })
        return next
    })
    chatProcessStage.set(stage)
}

// keepPendingAbort: the auto-continue/resend restart paths end and immediately
// restart the generation under the same key mid-send; they keep the pending
// controller so the restarted entry re-adopts it. Terminal ends (the default)
// drop it so it cannot be adopted by a later unrelated generation.
//
// generationId / controller scope the end to its owner: a send that was
// force-released (stopGeneration) and wakes up later must not tear down the
// entry of a NEWER generation that took the same chat key meanwhile. Returns
// false when the entry belongs to someone else (nothing was touched).
export function endGeneration(chatKey: string, opts?: { keepPendingAbort?: boolean, generationId?: string, controller?: AbortController }): boolean {
    const entry = get(generationStates).get(chatKey)
    if (entry && opts?.generationId && entry.generationId !== opts.generationId) return false
    if (entry && opts?.controller && entry.abortController && entry.abortController !== opts.controller) return false
    if (!entry && opts?.controller && pendingAborts.has(chatKey) && pendingAborts.get(chatKey) !== opts.controller) return false
    if (!opts?.keepPendingAbort) {
        pendingAborts.delete(chatKey)
    }
    rebaseListeners.delete(chatKey)
    generationStates.update((m) => {
        if (!m.has(chatKey)) return m
        const next = new Map(m)
        next.delete(chatKey)
        return next
    })
    syncDoingChat()
    return true
}

export const STOP_GRACE_MS = 8000

// Stop that cannot be ignored. abortGeneration only signals the controller; a
// pipeline stuck in an await that ignores the signal (a stalled plugin stream,
// a half-open connection) never reaches its endGeneration, and the global send
// lock then held until a reload (#85). If the SAME live generation is still
// registered after graceMs, drop its entry so sending works again. The stale
// pipeline, if it ever wakes, sees its aborted signal and skips its writes;
// its own endGeneration is owner-scoped and cannot touch a newer entry.
// Background entries are left alone: their job poll loop owns the release.
// No inactivity timer on purpose: a long thinking response can stay silent
// for minutes, so only an explicit Stop escalates.
export function stopGeneration(chatKey: string, opts: { graceMs?: number, onForceReleased?: (chatKey: string, generationId: string) => void } = {}): void {
    const target = get(generationStates).get(chatKey)
    abortGeneration(chatKey)
    if (!target || target.kind !== 'live') return
    setTimeout(() => {
        const current = get(generationStates).get(chatKey)
        if (!current || current.generationId !== target.generationId) return
        if (endGeneration(chatKey, { generationId: target.generationId })) {
            opts.onForceReleased?.(chatKey, target.generationId)
        }
    }, opts.graceMs ?? STOP_GRACE_MS)
}

// Blanket reset — replaces the old external `doingChat.set(false)` cleanup
// writes (multisend / hotkey preview / DevTool / plugin apiV3) so the map and
// the compat store clear together. Does not abort: neither did the old writes.
// Background entries (reattached server-side jobs) survive: these cleanup
// writes concern the live send pipeline and must not orphan a running job's
// guard (its poll loop still needs to release it).
export function endAllGenerations(): void {
    generationStates.update((m) => {
        const next = new Map<string, GenState>()
        for (const [key, entry] of m) {
            if (entry.kind === 'background') next.set(key, entry)
        }
        return next
    })
    const survivors = get(generationStates)
    for (const key of [...pendingAborts.keys()]) {
        if (!survivors.has(key)) pendingAborts.delete(key)
    }
    for (const key of [...rebaseListeners.keys()]) {
        if (!survivors.has(key)) rebaseListeners.delete(key)
    }
    syncDoingChat()
}

// A save conflict can replace the whole database (rebase on another device's
// revision) while a send is streaming into it. The send pipeline addresses
// its target by numeric character/chat index captured at start, so it must
// re-resolve those against the new database or it would write into whatever
// now sits at the old index. Listeners live as long as the generation entry.
const rebaseListeners = new Map<string, () => void>()

export function onDatabaseRebased(chatKey: string, listener: () => void): void {
    rebaseListeners.set(chatKey, listener)
}

export function notifyDatabaseRebased(): void {
    for (const listener of [...rebaseListeners.values()]) {
        try { listener() } catch (e) { console.error('[Save] rebase listener failed', e) }
    }
}

// Called by the UI right before sendChat, while the map entry does not exist
// yet; startGeneration adopts the pending controller into the entry.
export function registerAbort(chatKey: string, controller: AbortController): void {
    const entry = get(generationStates).get(chatKey)
    if (entry) {
        generationStates.update((m) => {
            const cur = m.get(chatKey)
            if (!cur) return m
            const next = new Map(m)
            next.set(chatKey, { ...cur, abortController: controller })
            return next
        })
    } else {
        pendingAborts.set(chatKey, controller)
    }
}

// Abort THIS chat's generation (registered or still pending). Returns whether
// a not-yet-aborted controller was actually aborted — false when nothing was
// wired (or everything reachable had already been aborted).
export function abortGeneration(chatKey: string): boolean {
    const entry = get(generationStates).get(chatKey)
    const pending = pendingAborts.get(chatKey)
    let aborted = false
    for (const controller of new Set([entry?.abortController, pending])) {
        if (controller && !controller.signal.aborted) {
            controller.abort()
            aborted = true
        }
    }
    return aborted
}
