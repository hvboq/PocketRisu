<script lang="ts">
    import { language } from 'src/lang'
    import { activityPanelOpen } from 'src/ts/stores.svelte'
    import {
        getUnreadReply,
        markAllRepliesViewed,
        replyKey,
        totalUnreadChats,
        unreadReplies,
    } from 'src/ts/status/replyActivity'
    import { chatSyncConflicts, type ChatSyncConflict } from 'src/ts/status/chatSyncConflict'
    import { chatLoadFailures, type ChatLoadFailure } from 'src/ts/storage/chatStorage'
    import { generationStates, type GenState } from 'src/ts/process/generationState'
    import { resolveChatTarget, type ChatTarget } from 'src/ts/process/sendTarget'
    import {
        requestStatuses,
        isTerminalPhase,
        type RequestStatusEntry,
    } from 'src/ts/status/requestStatus'
    import {
        activityLanguage,
        activityLabels,
        showConversation,
        stopConversation,
    } from './conversationActivity'
    import {
        repairChatSyncConflictInPlace,
        retryChatSyncConflict,
        saveConflictCopyAndResync,
    } from './chatConflictRecovery'
    import ShDialog from './ShDialog.svelte'
    import ConversationActivityBadge from './ConversationActivityBadge.svelte'

    const locale = $derived(activityLanguage())
    const labels = $derived(activityLabels())

    // Live 1s telemetry clock — active ONLY while the panel is open.
    let now = $state(Date.now())
    $effect(() => {
        if (!$activityPanelOpen) return
        now = Date.now()
        const timer = setInterval(() => {
            now = Date.now()
        }, 1000)
        return () => clearInterval(timer)
    })

    let busyActionKey = $state<string | null>(null)
    async function runConflictAction(key: string, fn: (target: ChatTarget) => Promise<boolean>, target: ChatTarget) {
        if (busyActionKey) return
        busyActionKey = key
        try {
            await fn(target)
        } finally {
            busyActionKey = null
        }
    }

    type PanelSection = 'attention' | 'unread' | 'running'
    interface PanelRow {
        key: string
        section: PanelSection
        target: { chaId: string | undefined; chatId: string }
        owner?: GenState
        receipt?: ReturnType<typeof getUnreadReply>
        conflict?: ChatSyncConflict
        loadFailure?: ChatLoadFailure
        status?: RequestStatusEntry
        character: string
        chat: string
        sortTime: number
    }

    function fmtTokens(n: number): string {
        if (n >= 1000) return (n / 1000).toFixed(1).replace(/\.0$/, '') + 'k'
        return String(n)
    }

    function formatTelemetry(row: PanelRow, currentNow: number): string {
        const parts: string[] = []
        if (row.conflict) {
            parts.push(
                row.conflict.kind === 'unresolved-ref'
                    ? labels.conflictUnresolvedRef
                    : row.conflict.kind === 'conflicting-append'
                        ? labels.conflictAppend
                        : labels.conflictRetryExhausted,
            )
        }
        if (row.loadFailure) {
            parts.push(row.loadFailure === 'missing' ? locale.errors.chatBodyMissing : locale.errors.chatLoadFailed)
        }
        if (row.receipt) {
            parts.push(labels.replyReady)
        }
        const status = row.status
        if (row.owner) {
            const stopFailed = !!row.owner.stopFailedAt
            const stopping = !!row.owner.stopRequestedAt && !stopFailed
            const phase = stopFailed
                ? labels.stopFailed
                : stopping
                    ? labels.stopping
                    : status && !isTerminalPhase(status.phase)
                        ? labels[status.phase]
                        : row.owner.kind === 'background'
                            ? labels.background
                            : [labels.starting, labels.preparing, labels.memory, labels.generating, labels.finishing][row.owner.stage ?? 0]
            if (phase) parts.push(phase)

            const startedAt = status?.startedAt ?? row.owner.startedAt
            if (startedAt) {
                const elapsedSec = Math.max(0, Math.round((currentNow - startedAt) / 1000))
                parts.push(`${elapsedSec}s`)
            }
            if (status) {
                if (status.responseTokens > 0) {
                    parts.push(`${labels.outputTokens} ${fmtTokens(status.responseTokens)}`)
                } else if (status.thinkingTokens > 0) {
                    parts.push(`${labels.thinkingTokensLabel} ${fmtTokens(status.thinkingTokens)}`)
                }
                if (status.tokPerSec > 0) {
                    parts.push(`${Math.round(status.tokPerSec)} ${labels.tokensPerSec}`)
                }
            }
        } else if (status) {
            parts.push(labels[status.phase])
            if (status.error) parts.push(status.error)
        }
        if (status?.error && row.owner) {
            parts.push(status.error)
        }
        parts.push(labels.openChat)
        return parts.filter(Boolean).join(' · ')
    }

    const groupedRows = $derived.by(() => {
        if (!$activityPanelOpen) {
            return { attention: [] as PanelRow[], unread: [] as PanelRow[], running: [] as PanelRow[], total: 0 }
        }
        const byKey = new Map<string, {
            target: { chaId: string | undefined; chatId: string }
            owner?: GenState
            receipt?: ReturnType<typeof getUnreadReply>
            conflict?: ChatSyncConflict
            loadFailure?: ChatLoadFailure
            status?: RequestStatusEntry
        }>()

        const getOrCreate = (chaId: string | undefined, chatId: string) => {
            const key = chaId ? replyKey({ chaId, chatId }) : `\0${chatId}`
            let entry = byKey.get(key)
            if (!entry) {
                entry = { target: { chaId, chatId } }
                byKey.set(key, entry)
            }
            return entry
        }

        for (const conflict of $chatSyncConflicts.values()) {
            getOrCreate(conflict.chaId, conflict.chatId).conflict = conflict
        }
        for (const [rawKey, failure] of $chatLoadFailures) {
            const sep = rawKey.indexOf('/')
            if (sep > 0) {
                const chaId = rawKey.slice(0, sep)
                const chatId = rawKey.slice(sep + 1)
                if (chaId && chatId) getOrCreate(chaId, chatId).loadFailure = failure
            }
        }
        for (const receipt of $unreadReplies.values()) {
            getOrCreate(receipt.chaId, receipt.chatId).receipt = receipt
        }
        for (const [chatId, owner] of $generationStates) {
            const entry = getOrCreate(owner.charId, chatId)
            entry.owner = owner
            const st = $requestStatuses.get(owner.generationId)
            if (st) entry.status = st
        }
        for (const st of $requestStatuses.values()) {
            if (!st.chaId || !st.chatId) continue
            if (st.phase === 'stalled' || st.phase === 'failed') {
                const entry = getOrCreate(st.chaId, st.chatId)
                if (!entry.status || st.startedAt >= entry.status.startedAt) {
                    entry.status = st
                }
            }
        }

        const attention: PanelRow[] = []
        const unread: PanelRow[] = []
        const running: PanelRow[] = []

        for (const [key, entry] of byKey.entries()) {
            const loc = resolveChatTarget(entry.target)
            const character = loc?.char.name ?? entry.status?.charName ?? language.character
            const chat = loc?.chat.name ?? entry.status?.chatName ?? language.Chat
            const needsAttention = Boolean(
                entry.conflict
                || entry.loadFailure
                || entry.owner?.stopFailedAt
                || entry.status?.phase === 'stalled'
                || entry.status?.phase === 'failed',
            )
            if (needsAttention) {
                attention.push({
                    key,
                    section: 'attention',
                    target: entry.target,
                    owner: entry.owner,
                    receipt: entry.receipt,
                    conflict: entry.conflict,
                    loadFailure: entry.loadFailure,
                    status: entry.status,
                    character,
                    chat,
                    sortTime: entry.conflict?.detectedAt ?? entry.status?.startedAt ?? entry.owner?.startedAt ?? 0,
                })
            } else if (entry.receipt) {
                unread.push({
                    key,
                    section: 'unread',
                    target: entry.target,
                    owner: entry.owner,
                    receipt: entry.receipt,
                    status: entry.status,
                    character,
                    chat,
                    sortTime: entry.receipt.completedAt,
                })
            } else if (entry.owner) {
                running.push({
                    key,
                    section: 'running',
                    target: entry.target,
                    owner: entry.owner,
                    status: entry.status,
                    character,
                    chat,
                    sortTime: entry.owner.startedAt,
                })
            }
        }

        attention.sort((a, b) => a.sortTime - b.sortTime)
        unread.sort((a, b) => b.sortTime - a.sortTime)
        running.sort((a, b) => a.sortTime - b.sortTime)

        return {
            attention,
            unread,
            running,
            total: attention.length + unread.length + running.length,
        }
    })

    const sections = $derived(
        [
            { id: 'attention', label: labels.needsAttention, rows: groupedRows.attention },
            { id: 'unread', label: labels.unreadSection, rows: groupedRows.unread },
            { id: 'running', label: labels.runningSection, rows: groupedRows.running },
        ].filter((s) => s.rows.length > 0),
    )

    function handleListKeydown(e: KeyboardEvent) {
        const targetEl = e.target as HTMLElement | null
        if (targetEl && (targetEl.tagName === 'INPUT' || targetEl.tagName === 'TEXTAREA' || targetEl.isContentEditable)) {
            return
        }
        const root = e.currentTarget as HTMLElement
        const openButtons = Array.from(root.querySelectorAll<HTMLButtonElement>('[data-activity-open]'))
        if (openButtons.length === 0) return

        if (!e.ctrlKey && !e.altKey && !e.metaKey && /^[1-9]$/.test(e.key)) {
            const idx = Number(e.key) - 1
            if (idx < openButtons.length) {
                e.preventDefault()
                openButtons[idx].click()
            }
            return
        }

        const activeEl = document.activeElement as HTMLElement | null
        const currentIdx = openButtons.findIndex((btn) => btn === activeEl || btn.closest('li')?.contains(activeEl))

        if (e.key === 'ArrowDown') {
            e.preventDefault()
            const next = currentIdx < 0 ? 0 : (currentIdx + 1) % openButtons.length
            openButtons[next].focus()
        } else if (e.key === 'ArrowUp') {
            e.preventDefault()
            const prev = currentIdx < 0 ? openButtons.length - 1 : (currentIdx - 1 + openButtons.length) % openButtons.length
            openButtons[prev].focus()
        } else if (e.key === 'Home') {
            e.preventDefault()
            openButtons[0].focus()
        } else if (e.key === 'End') {
            e.preventDefault()
            openButtons[openButtons.length - 1].focus()
        }
    }
</script>

<ShDialog
    bind:open={$activityPanelOpen}
    closeOnEscape
    contentId="conversation-activity-dialog"
    dataActivityPanel={true}
    contentClass="max-sm:inset-x-0 max-sm:top-auto max-sm:bottom-0 max-sm:w-full max-sm:max-w-full max-sm:translate-0 max-sm:rounded-b-none max-sm:pb-[max(1rem,env(safe-area-inset-bottom))]"
>
    {#snippet title()}
        <span class="flex items-center justify-between gap-2">
            <span>{labels.activity}</span>
            {#if $totalUnreadChats > 1}
                <button
                    type="button"
                    class="rounded border border-darkborderc px-2 py-1 text-xs font-medium text-textcolor2 hover:bg-selected hover:text-textcolor"
                    onclick={() => markAllRepliesViewed()}
                >
                    {labels.markAllRead}
                </button>
            {/if}
        </span>
    {/snippet}

    {#if groupedRows.total === 0}
        <div class="py-4 text-sm text-textcolor2">{labels.noActivity}</div>
    {:else}
        <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
        <div class="flex flex-col gap-3" onkeydown={handleListKeydown} role="region" aria-label={labels.activity}>
            {#each sections as section (section.id)}
                <div>
                    <h3 class="mb-1 px-2 text-xs font-semibold uppercase tracking-wide text-textcolor2">
                        {section.label}
                    </h3>
                    <ul role="list" class="divide-y divide-darkborderc">
                        {#each section.rows as row (row.key)}
                            {@const isTroubled = Boolean(row.conflict || row.loadFailure || row.owner?.stopFailedAt || row.status?.phase === 'failed' || row.status?.phase === 'stalled')}
                            {@const canRecover = Boolean(row.conflict && row.target.chaId && row.target.chatId)}
                            {@const stopFailed = !!row.owner?.stopFailedAt}
                            {@const stopping = !!row.owner?.stopRequestedAt && !stopFailed}
                            <li class="flex flex-col gap-1 py-1">
                                <div class="flex items-center gap-2">
                                    <button
                                        type="button"
                                        data-activity-open
                                        class="flex min-h-11 min-w-0 flex-1 flex-col items-start rounded px-2 py-1 text-left hover:bg-selected focus-visible:outline-2 focus-visible:outline-primary"
                                        onclick={() => showConversation(row.target as ChatTarget)}
                                        aria-label={labels.openTarget.replace('{character}', row.character ?? '').replace('{chat}', row.chat ?? '')}
                                    >
                                        <span class="flex max-w-full items-center gap-2">
                                            <b class="truncate">{row.character} · {row.chat}</b>
                                            <ConversationActivityBadge
                                                running={Number(!!row.owner)}
                                                unread={Number(!!row.receipt)}
                                                conflicts={Number(!!row.conflict)}
                                            />
                                        </span>
                                        <span
                                            class="line-clamp-2 text-xs"
                                            class:text-draculared={isTroubled}
                                            class:text-textcolor2={!isTroubled}
                                        >
                                            {formatTelemetry(row, now)}
                                        </span>
                                    </button>
                                    {#if row.owner && (row.owner.abortController || row.owner.kind === 'live')}
                                        <button
                                            type="button"
                                            class="min-h-11 shrink-0 rounded px-3 text-xs font-medium hover:bg-selected disabled:opacity-50"
                                            disabled={stopping}
                                            aria-label={labels.stopTarget.replace('{chat}', row.chat ?? '')}
                                            onclick={() => stopConversation(row.target.chatId, row.owner!)}
                                        >
                                            {stopFailed ? labels.retryStop : stopping ? labels.stopping : labels.stop}
                                        </button>
                                    {/if}
                                </div>
                                {#if canRecover && row.conflict}
                                    {@const target = { chaId: row.target.chaId!, chatId: row.target.chatId }}
                                    <div class="flex flex-wrap gap-1.5 px-2 pb-1">
                                        {#if row.conflict.kind !== 'retry-exhausted'}
                                            <button
                                                type="button"
                                                disabled={busyActionKey !== null}
                                                class="min-h-9 rounded bg-primary px-2.5 text-xs font-medium text-white hover:bg-primary/90 disabled:opacity-50"
                                                onclick={() => void runConflictAction(`${row.key}:repair`, repairChatSyncConflictInPlace, target)}
                                            >
                                                {labels.conflictAutoRepair}
                                            </button>
                                        {:else}
                                            <button
                                                type="button"
                                                disabled={busyActionKey !== null}
                                                class="min-h-9 rounded bg-primary px-2.5 text-xs font-medium text-white hover:bg-primary/90 disabled:opacity-50"
                                                onclick={() => void runConflictAction(`${row.key}:retry`, retryChatSyncConflict, target)}
                                            >
                                                {labels.conflictRetry}
                                            </button>
                                        {/if}
                                        <button
                                            type="button"
                                            disabled={busyActionKey !== null}
                                            class="min-h-9 rounded border border-darkborderc px-2.5 text-xs font-medium text-textcolor hover:bg-selected disabled:opacity-50"
                                            onclick={() => void runConflictAction(`${row.key}:copy`, saveConflictCopyAndResync, target)}
                                        >
                                            {labels.conflictSaveCopy}
                                        </button>
                                    </div>
                                {/if}
                            </li>
                        {/each}
                    </ul>
                </div>
            {/each}
        </div>
    {/if}
</ShDialog>
