<script lang="ts">
    import { Activity } from '@lucide/svelte'
    import { activityPanelOpen } from 'src/ts/stores.svelte'
    import { totalRunningChats, totalUnreadChats } from 'src/ts/status/replyActivity'
    import { totalSyncConflicts } from 'src/ts/status/chatSyncConflict'
    import ConversationActivityBadge from './ConversationActivityBadge.svelte'
    import { activityDescription, activityLabels } from './conversationActivity'
    let { summary = false }: { summary?: boolean } = $props()
    const summaryText = $derived(
        activityDescription($totalRunningChats, $totalUnreadChats, $totalSyncConflicts)
            || activityLabels().runningCount.replace('{n}', String($totalRunningChats))
    )
</script>

<button
    type="button"
    class="relative inline-flex min-h-11 min-w-11 shrink-0 items-center justify-center rounded-md text-textcolor hover:bg-selected focus-visible:ring-2 focus-visible:ring-primary"
    class:summary
    title={activityLabels().activity}
    aria-haspopup="dialog"
    aria-expanded={$activityPanelOpen}
    aria-controls="conversation-activity-dialog"
    onclick={() => activityPanelOpen.update((v) => !v)}
>
    <Activity size={20} /><span class:sr-only={!summary}>{activityLabels().activity}</span>
    {#if summary}<span class="text-xs text-textcolor2 truncate">{summaryText}</span>{/if}
    <span class:absolute={!summary} class="bottom-0 right-0">
        <ConversationActivityBadge running={$totalRunningChats} unread={$totalUnreadChats} conflicts={$totalSyncConflicts} />
    </span>
</button>

<style>
    .summary { width: 100%; gap: .75rem; padding: .5rem 1rem; background: var(--risu-theme-darkbg); border: 1px solid var(--risu-theme-darkborderc); }
</style>
