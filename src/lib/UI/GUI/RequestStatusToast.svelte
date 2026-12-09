<script lang="ts">
    // Body of a single request-status toast. Rendered as a sonner custom toast
    // (one per generationId). Subscribes to the shared store and reads its own
    // entry by id, so it re-renders live on each timer tick without the driver
    // re-issuing the toast. Final left-bar design — see
    // .agent/notes/request-status-toast-infra.md and the workspace mockup.
    //
    // Layout (left color bar = phase):
    //   row1: ●dot  phase(bold)  [kind chip]  elapsed ........ output N (right)
    //   row2: model · think N · tok/s   (dim detail; 0/empty hidden)
    //   row3+: cache/search/tool badges (future)
    import { onMount } from 'svelte'
    import { toast } from 'svelte-sonner'
    import { requestStatuses, clearStatus, isTerminalPhase, type RequestPhase } from 'src/ts/status/requestStatus'
    import { alertStore } from 'src/ts/stores.svelte'
    import { generationStates } from 'src/ts/process/generationState'
    import { resolveChatTarget } from 'src/ts/process/sendTarget'
    import { activityLanguage, showConversation, stopConversation } from './conversationActivity'
    import { RotateCwIcon, XIcon } from '@lucide/svelte'

    let { id, pause }: { id: string, pause: (id: string, paused: boolean) => void } = $props()

    const entry = $derived($requestStatuses.get(id))
    const locale = $derived(activityLanguage())
    const rs = $derived(locale.requestStatus)
    const chaId = $derived(entry?.chaId)
    const chatId = $derived(entry?.chatId)
    const target = $derived(chaId && chatId ? { chaId, chatId } : null)
    const loc = $derived(target && resolveChatTarget(target))
    const owner = $derived(target && $generationStates.get(target.chatId))
    const stopFailed = $derived(!!owner?.stopFailedAt)
    const stopping = $derived(!!owner?.stopRequestedAt && !stopFailed)
    const canStop = $derived(owner && entry.kind === 'main' && !isTerminalPhase(entry.phase) && owner.generationId === entry.id && (!entry.runId || owner.runId === entry.runId) && (owner.abortController || owner.kind === 'live'))
    let hovered = false
    let focused = false

    // Live elapsed clock: tick while the entry is non-terminal.
    let now = $state(Date.now())
    onMount(() => {
        const t = setInterval(() => { now = Date.now() }, 200)
        return () => clearInterval(t)
    })

    const KIND_LABEL = $derived({ main: rs.kindMain, translate: rs.kindTranslate, memory: rs.kindMemory, emotion: rs.kindEmotion, sub: rs.kindSub })

    // Accent bar / phase text color by phase.
    function accentClass(phase: RequestPhase): string {
        if (phase === 'done') return 'rs-accent-success'
        if (phase === 'failed') return 'rs-accent-danger'
        if (phase === 'stalled' || phase === 'aborted') return 'rs-accent-muted'
        return 'rs-accent-primary'
    }
    function phaseColor(phase: RequestPhase): string {
        if (phase === 'done') return 'text-success'
        if (phase === 'failed') return 'text-draculared'
        if (phase === 'stalled' || phase === 'aborted') return 'text-textcolor2'
        return 'text-primary'
    }

    function fmt(n: number): string {
        if (n >= 1000) return (n / 1000).toFixed(1).replace(/\.0$/, '') + 'k'
        return String(n)
    }
    function elapsedStr(e: NonNullable<typeof entry>): string {
        // Once terminal, freeze at the recorded end time (endStatus sets endedAt);
        // otherwise tick live. lastChunkAt is NOT used — non-streaming paths never
        // update it, which made completed elapsed read 0.
        const end = isTerminalPhase(e.phase) ? (e.endedAt ?? now) : now
        return ((Math.max(0, end - e.startedAt)) / 1000).toFixed(1) + 's'
    }

    // Right-side single number: output tokens once any arrive, else thinking.
    const right = $derived.by(() => {
        const e = entry
        if (!e) return null
        if (e.responseTokens > 0) return { label: rs?.outputTokens ?? 'out', value: fmt(e.responseTokens) }
        if (e.thinkingTokens > 0) return { label: rs?.thinkingTokensLabel ?? 'think', value: fmt(e.thinkingTokens) }
        return null
    })

    // Second-row detail: character · model · think (when both present) · tok/s. Empty parts dropped.
    const detail = $derived.by(() => {
        const e = entry
        if (!e) return ''
        const parts: string[] = []
        if (loc?.char.name || e.charName) parts.push(loc?.char.name || e.charName)
        if (loc?.chat.name || e.chatName) parts.push(loc?.chat.name || e.chatName)
        parts.push(e.label)
        if (e.responseTokens > 0 && e.thinkingTokens > 0) parts.push(`${rs?.thinkingTokensLabel ?? 'think'} ${fmt(e.thinkingTokens)}`)
        if (e.tokPerSec > 0) parts.push(`${Math.round(e.tokPerSec)} ${rs?.tokensPerSec ?? 'tok/s'}`)
        return parts.join(' · ')
    })

    const spinning = $derived(entry ? !isTerminalPhase(entry.phase) && entry.phase !== 'stalled' : false)

    // Manual dismiss: clear the store entry and the sonner toast. Late phase
    // updates for a cleared entry are no-ops in the store, so the toast is not
    // re-issued after closing.
    function dismiss(): void {
        clearStatus(id)
        toast.dismiss(`req:${id}`)
    }
</script>

{#if entry}
    <!-- sonner skips its default chrome for custom-component toasts
         (data-styled=false), so apply the app toast look + left accent bar. -->
    <div class="rs-card {accentClass(entry.phase)}" role="group"
        onpointerenter={() => { hovered = true; pause(id, true) }}
        onpointerleave={() => { hovered = false; pause(id, focused) }}
        onfocusin={() => { focused = true; pause(id, true) }}
        onfocusout={e => { focused = e.currentTarget.contains(e.relatedTarget as Node); pause(id, focused || hovered) }}>
        {#snippet content()}
            <div class="rs-row1">
                <span class="rs-dot" class:rs-dot-success={entry.phase === 'done'}
                      class:rs-dot-danger={entry.phase === 'failed'}
                      class:rs-dot-muted={entry.phase === 'stalled' || entry.phase === 'aborted'}
                      class:rs-breathe={spinning}></span>

                {#if entry.phase === 'retrying'}
                    <RotateCwIcon size={14} class="text-primary rs-spin shrink-0" />
                {/if}

                <span class="rs-phase {phaseColor(entry.phase)}">{rs[entry.phase]}</span>
                <span class="rs-chip">{KIND_LABEL[entry.kind]}</span>
                <span class="rs-elapsed">{elapsedStr(entry)}</span>

                {#if entry.retryAttempt}
                    <span class="rs-retry">#{entry.retryAttempt}</span>
                {/if}
                <span class="rs-actions">
                    {#if right}<span class="rs-right">{right.label} <b>{right.value}</b></span>{/if}
                </span>
            </div>

            {#if entry.error}
                <div class="rs-detail rs-error truncate">{entry.error} · {detail}</div>
            {:else if detail}
                <div class="rs-detail truncate">{detail}</div>
            {/if}

            {#each entry.badges as badge (badge.key)}
                <div class="rs-badge-row"
                     class:rs-badge-success={badge.tone === 'success'}
                     class:rs-badge-warn={badge.tone === 'warn'}>
                    {badge.text}
                </div>
            {/each}
        {/snippet}
        {#if target}
            <button class="rs-body text-left" type="button" disabled={$alertStore.type !== 'none'} aria-label={rs.openTarget.replace('{character}', loc?.char.name ?? entry.charName ?? '').replace('{chat}', loc?.chat.name ?? entry.chatName ?? '')} onclick={() => showConversation(target)}>{@render content()}</button>
        {:else}
            <div class="rs-body">{@render content()}</div>
        {/if}
        {#if canStop}
            <button type="button" class="px-2 min-w-11" disabled={stopping} aria-label={rs.stopTarget.replace('{chat}', loc?.chat.name ?? entry.chatName ?? '')} onclick={() => stopConversation(target.chatId, { runId: entry.runId, generationId: id, charId: target.chaId })}>{stopFailed ? rs.retryStop : stopping ? rs.stopping : rs.stop}</button>
        {/if}
        <button class="rs-close" type="button" aria-label={locale.close} onclick={dismiss}><XIcon size={16} /></button>
    </div>
{/if}

<style>
    .rs-card {
        display: flex;
        width: 100%;
        background: var(--risu-theme-darkbg);
        color: var(--risu-theme-textcolor);
        border: 1px solid var(--risu-theme-darkborderc);
        border-radius: 0.5rem;
        overflow: hidden;
        font-size: 0.875rem;
    }
    /* left accent bar via left border */
    .rs-card { border-left-width: 4px; }
    .rs-accent-primary { border-left-color: var(--risu-theme-primary); }
    .rs-accent-success { border-left-color: var(--risu-theme-success); }
    .rs-accent-danger  { border-left-color: var(--risu-theme-draculared); }
    .rs-accent-muted   { border-left-color: var(--risu-theme-textcolor2); }

    .rs-body { flex: 1; min-width: 0; padding: 10px 13px; }
    .rs-row1 { display: flex; align-items: center; gap: 8px; }

    .rs-dot { width: 8px; height: 8px; border-radius: 50%; flex-shrink: 0;
        background: var(--risu-theme-primary); }
    .rs-dot-success { background: var(--risu-theme-success); }
    .rs-dot-danger  { background: var(--risu-theme-draculared); }
    .rs-dot-muted   { background: var(--risu-theme-textcolor2); }
    .rs-breathe { animation: rs-breathe 1.5s ease-in-out infinite; }
    @keyframes rs-breathe {
        0%,100% { transform: scale(.7); opacity: .5; }
        50% { transform: scale(1.15); opacity: 1; }
    }
    :global(.rs-spin) { animation: rs-spin 1s linear infinite; }
    @keyframes rs-spin { to { transform: rotate(360deg); } }

    .rs-phase { font-weight: 600; }
    .rs-chip {
        font-size: 11px; padding: 1px 7px; border-radius: 999px; flex-shrink: 0;
        background: var(--risu-theme-selected); color: var(--risu-theme-textcolor);
    }
    .rs-elapsed { font-size: 12px; color: var(--risu-theme-textcolor2); font-variant-numeric: tabular-nums; }
    .rs-retry { font-size: 12px; color: var(--risu-theme-textcolor2); }
    .rs-actions { margin-left: auto; display: flex; align-items: center; gap: 6px; }
    .rs-right { font-size: 12px; color: var(--risu-theme-textcolor2); white-space: nowrap; }
    .rs-right b { color: var(--risu-theme-textcolor); font-weight: 600; font-variant-numeric: tabular-nums; }
    .rs-close { display: grid; place-items: center; min-width: 44px; min-height: 44px; border-radius: 5px;
        color: var(--risu-theme-textcolor2); transition: color .15s ease, background .15s ease; }
    .rs-close:hover { color: var(--risu-theme-textcolor); background: var(--risu-theme-selected); }
    .rs-card button:focus-visible { outline: 2px solid var(--risu-theme-primary); outline-offset: -2px; }

    .rs-detail { font-size: 12px; color: var(--risu-theme-textcolor2); margin-top: 3px; }
    .rs-error { color: var(--risu-theme-draculared); }
    .truncate { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

    .rs-badge-row { font-size: 12px; color: var(--risu-theme-textcolor2); margin-top: 5px; }
    .rs-badge-success { color: #4ade80; }
    .rs-badge-warn { color: #facc15; }
    @media (prefers-reduced-motion: reduce) {
        .rs-breathe, :global(.rs-spin) { animation: none; }
    }
</style>
