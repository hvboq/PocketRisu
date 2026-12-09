<script lang="ts">
    // Driver that bridges the request-status store to sonner. Mounted once
    // (next to <Toaster/> in App.svelte), renders no DOM of its own. For each
    // request entry it issues ONE persistent sonner custom toast keyed by
    // `req:<generationId>` and dismisses it after a short retention once the
    // request reaches a terminal phase. The toast body (RequestStatusToast)
    // subscribes to the store itself, so live updates need no re-issue here —
    // this driver only manages create / dismiss lifecycle.
    //
    // The `req:` id namespace keeps these separate from confirm/error toasts
    // (notify*), so they never collide even on the same Toaster. See
    // .agent/notes/request-status-toast-infra.md §4-3.
    import { derived, get } from 'svelte/store'
    import { SizeStore, DBState } from 'src/ts/stores.svelte'
    import { totalRunningChats } from 'src/ts/status/replyActivity'
    import ConversationActivityButton from './ConversationActivityButton.svelte'
    import { onDestroy } from 'svelte'
    import { toast } from 'svelte-sonner'
    import { requestStatuses, isTerminalPhase, clearStatus } from 'src/ts/status/requestStatus'
    import RequestStatusToast from './RequestStatusToast.svelte'

    // How long a finished toast lingers so the user can read the final
    // tokens / cache savings before it disappears.
    const RETENTION_MS = 4000

    // genIds we've issued a toast for, and pending dismissal timers.
    const shown = new Set<string>()
    const dismissTimers = new Map<string, ReturnType<typeof setTimeout>>()

    function toastId(id: string): string {
        return `req:${id}`
    }

    const paused = new Set<string>()
    function pause(id: string, value: boolean) {
        if (value) {
            paused.add(id)
            clearTimeout(dismissTimers.get(id))
            dismissTimers.delete(id)
        } else {
            paused.delete(id)
            const entry = get(requestStatuses).get(id)
            if (entry && isTerminalPhase(entry.phase)) scheduleDismiss(id)
        }
    }

    function scheduleDismiss(id: string): void {
        if (paused.has(id) || dismissTimers.has(id)) return
        const terminal = get(requestStatuses).get(id)
        const t = setTimeout(() => {
            dismissTimers.delete(id)
            const current = get(requestStatuses).get(id)
            if (!current || !isTerminalPhase(current.phase) || paused.has(id)) return
            if (current.startedAt !== terminal?.startedAt || current.endedAt !== terminal?.endedAt) {
                scheduleDismiss(id)
                return
            }
            shown.delete(id)
            toast.dismiss(toastId(id))
            // Drop the store entry too so the map doesn't grow unbounded.
            clearStatus(id)
        }, RETENTION_MS)
        dismissTimers.set(id, t)
    }

    // Compact phone telemetry uses the same activity panel as the rail.
    // Expiration still runs for terminal rows while their cards are collapsed.
    let summaryShown = false
    const compact = derived([SizeStore, totalRunningChats], ([size, running]) => size.w > 0 && size.w < 640 && running >= 2)
    $effect(() => {
        const map = $requestStatuses
        const enabled = DBState.db?.showRequestStatus !== false
        const summary = $compact && enabled && map.size > 0
        if (summary !== summaryShown) {
            summaryShown = summary
            if (summary) toast.custom(ConversationActivityButton, { id: 'req:summary', duration: Infinity, componentProps: { summary: true } })
            else toast.dismiss('req:summary')
        }
        for (const [id, entry] of map) {
            if ((!enabled || summary) && shown.delete(id)) {
                toast.dismiss(toastId(id))
                paused.delete(id)
            }
            if (enabled && !summary && !shown.has(id)) {
                shown.add(id)
                toast.custom(RequestStatusToast, {
                    id: toastId(id),
                    duration: Infinity,
                    componentProps: { id, pause },
                    onDismiss: () => clearStatus(id),
                })
            }
            if (isTerminalPhase(entry.phase)) {
                scheduleDismiss(id)
            } else if (dismissTimers.has(id)) {
                // Revived (e.g. fallback/retry reuses the same generationId): the
                // entry went terminal, scheduled a dismiss, then restarted. Cancel
                // the pending dismiss so the now-live toast isn't cleared mid-flight.
                clearTimeout(dismissTimers.get(id))
                dismissTimers.delete(id)
            }
        }
        // Entries removed from the store while still shown (e.g. cleared early):
        // dismiss their toasts.
        for (const id of [...shown]) {
            if (!map.has(id)) {
                paused.delete(id)
                clearTimeout(dismissTimers.get(id))
                dismissTimers.delete(id)
                shown.delete(id)
                toast.dismiss(toastId(id))
            }
        }
    })

    onDestroy(() => {
        if (summaryShown) toast.dismiss('req:summary')
        for (const id of shown) toast.dismiss(toastId(id))
        for (const t of dismissTimers.values()) clearTimeout(t)
        dismissTimers.clear()
    })
</script>
