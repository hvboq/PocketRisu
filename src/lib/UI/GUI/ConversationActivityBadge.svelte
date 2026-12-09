<script lang="ts">
    import { AlertTriangle, Mail } from '@lucide/svelte'
    import { activityDescription } from './conversationActivity'
    let { running = 0, unread = 0, conflicts = 0 }: { running?: number, unread?: number, conflicts?: number } = $props()
    const description = $derived(activityDescription(running, unread, conflicts))
</script>

{#if running || unread || conflicts}
    <span class="inline-flex shrink-0 items-center gap-1 align-middle" title={description}>
        <span class="sr-only">{description}</span>
        {#if conflicts}
            <span aria-hidden="true" class="inline-flex items-center gap-0.5 rounded-full bg-draculared px-1.5 py-0.5 text-[10px] font-bold leading-none text-white">
                <AlertTriangle size={10} />{conflicts}
            </span>
        {/if}
        {#if running}
            <span aria-hidden="true" class="running size-3.5 rounded-full border-2 border-primary border-t-transparent bg-darkbg"></span>
        {/if}
        {#if unread}
            <span aria-hidden="true" class="inline-flex items-center gap-0.5 rounded-full bg-primary px-1.5 py-0.5 text-[10px] font-bold leading-none text-white">
                <Mail size={10} />{unread}
            </span>
        {/if}
    </span>
{/if}

<style>
    @media (prefers-reduced-motion: no-preference) {
        .running { animation: turn 1.4s linear infinite; }
        @keyframes turn { to { transform: rotate(360deg); } }
    }
</style>
