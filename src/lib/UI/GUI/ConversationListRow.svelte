<script lang="ts">
    import { CopyIcon, DownloadIcon, PencilIcon, TrashIcon } from '@lucide/svelte'
    import { v4 } from 'uuid'
    import { DBState, selectedCharID } from 'src/ts/stores.svelte'
    import { language } from 'src/lang'
    import { exportChat } from 'src/ts/characters'
    import { generationStates } from 'src/ts/process/generationState'
    import { resolveChatTarget } from 'src/ts/process/sendTarget'
    import { getUnreadReply, replyKey, unreadReplies } from 'src/ts/status/replyActivity'
    import { chatSyncConflicts, getChatSyncConflict } from 'src/ts/status/chatSyncConflict'
    import { draftIndicators } from 'src/lib/ChatScreens/composerDraft.svelte'
    import type { Chat } from 'src/ts/storage/database.svelte'
    import ConversationActivityBadge from './ConversationActivityBadge.svelte'
    import TextInput from './TextInput.svelte'
    import { activityLabels, deleteConversation, showConversation, stopConversation } from './conversationActivity'

    let { chaId, chat, index, selected, editing, onCopy, onEdit }: {
        chaId: string, chat: Chat, index: number, selected: boolean, editing: boolean,
        onCopy?: (target: { chaId: string, chatId: string }) => void, onEdit?: () => void
    } = $props()
    function captureTarget() {
        // Legacy rooms receive a permanent ID at the first user action.
        if (!chat.id && DBState.db.characters[$selectedCharID]?.chaId === chaId &&
            DBState.db.characters[$selectedCharID].chats.includes(chat)) chat.id = v4()
        return { chaId, chatId: chat.id }
    }
    const rawOwner = $derived($generationStates.get(chat.id))
    const owner = $derived(rawOwner && (!rawOwner.charId || rawOwner.charId === chaId) ? rawOwner : undefined)
    const receipt = $derived(getUnreadReply($unreadReplies, { chaId, chatId: chat.id }))
    const conflict = $derived(getChatSyncConflict($chatSyncConflicts, { chaId, chatId: chat.id }))
    const draftInfo = $derived(chat.id ? $draftIndicators.get(replyKey({ chaId, chatId: chat.id })) : undefined)
    const labels = $derived(activityLabels())
</script>

<div data-risu-chat-id={chat.id} data-risu-chat-idx={index} class="risu-chats flex items-center gap-0.5 rounded-md text-textcolor" class:bg-selected={selected}>
    {#if editing}
        <TextInput bind:value={chat.name} className="grow min-w-0" padding={false}/>
        <ConversationActivityBadge running={Number(!!owner)} unread={Number(receipt?.chaId === chaId)} conflicts={Number(!!conflict)} />
    {:else}
        <button type="button" class="flex min-h-11 min-w-0 flex-1 items-center gap-1.5 px-2 text-left hover:text-primary"
                onclick={() => showConversation(captureTarget())}>
            <span class="truncate">{chat.name}</span>
            {#if draftInfo && !selected}
                <span class="inline-flex shrink-0 items-center gap-0.5 text-[11px] text-textcolor2" title={labels.unsentDraft}>
                    <PencilIcon size={12} aria-hidden="true" />
                    <span class="sr-only">{labels.unsentDraft}</span>
                </span>
            {/if}
            <ConversationActivityBadge running={Number(!!owner)} unread={Number(receipt?.chaId === chaId)} conflicts={Number(!!conflict)} />
        </button>
    {/if}
    {#if owner && (owner.abortController || owner.kind === 'live')}
        {@const stopFailed = !!owner.stopFailedAt}
        {@const stopping = !!owner.stopRequestedAt && !stopFailed}
        <button type="button" class="min-h-11 px-1" disabled={stopping} aria-label={labels.stopTarget.replace('{chat}', chat.name)}
                onclick={() => stopConversation(chat.id, owner)}>{stopFailed ? labels.retryStop : stopping ? labels.stopping : labels.stop}</button>
    {/if}
    {#if onCopy}<button type="button" class="p-1 hover:text-primary" aria-label={language.copy} onclick={() => onCopy(captureTarget())}><CopyIcon size={16}/></button>{/if}
    {#if onEdit}<button type="button" class="p-1 hover:text-primary" aria-label={language.edit} onclick={onEdit}><PencilIcon size={16}/></button>{/if}
    <button type="button" class="p-1 hover:text-primary" aria-label={language.settingActionExport} onclick={() => {
        const target = captureTarget()
        const loc = resolveChatTarget(target)
        if (loc) void exportChat(loc.chatIdx, target)
    }}><DownloadIcon size={16}/></button>
    <button type="button" class="p-1 hover:text-red-400" aria-label={language.remove} onclick={() => deleteConversation(captureTarget())}><TrashIcon size={16}/></button>
</div>
