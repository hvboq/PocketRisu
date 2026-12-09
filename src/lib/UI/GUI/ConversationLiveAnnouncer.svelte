<script lang="ts">
    import { onDestroy } from 'svelte'
    import { DBState, chatDeselected, selectedCharID } from 'src/ts/stores.svelte'
    import { unreadReplies } from 'src/ts/status/replyActivity'
    import { chatSyncConflicts } from 'src/ts/status/chatSyncConflict'
    import { requestStatuses } from 'src/ts/status/requestStatus'
    import { resolveChatTarget } from 'src/ts/process/sendTarget'
    import { activityLanguage } from './conversationActivity'
    import {
        createActivitySnapshot,
        diffActivityAnnouncements,
        type ActivityAnnouncementSnapshot,
    } from './activityAnnouncer'

    let politeText = $state('')
    let assertiveText = $state('')
    let prevSnapshot: ActivityAnnouncementSnapshot | null = null
    let politeTimer: ReturnType<typeof setTimeout> | undefined
    let assertiveTimer: ReturnType<typeof setTimeout> | undefined

    onDestroy(() => {
        clearTimeout(politeTimer)
        clearTimeout(assertiveTimer)
    })

    $effect(() => {
        const unread = $unreadReplies
        const conflicts = $chatSyncConflicts
        const statuses = $requestStatuses
        const locale = activityLanguage()
        const rs = locale.requestStatus

        if (!prevSnapshot) {
            prevSnapshot = createActivitySnapshot(unread, conflicts, statuses)
            return
        }

        const activeChar = !$chatDeselected ? DBState.db?.characters?.[$selectedCharID] : undefined
        const activeChat = activeChar?.chats?.[activeChar.chatPage]
        const activeTarget = activeChar?.chaId && activeChat?.id && document.visibilityState === 'visible'
            ? { chaId: activeChar.chaId, chatId: activeChat.id }
            : null

        const { polite, assertive, snapshot } = diffActivityAnnouncements(
            prevSnapshot,
            {
                unread,
                conflicts,
                statuses,
                activeTarget,
                resolveNames: (target) => {
                    const loc = resolveChatTarget(target)
                    return { character: loc?.char.name, chat: loc?.chat.name }
                },
            },
            {
                announceReplyReady: rs.announceReplyReady,
                announceStalled: rs.announceStalled,
                announceFailed: rs.announceFailed,
                announceConflict: rs.announceConflict,
                fallbackCharacter: locale.character,
                fallbackChat: locale.Chat,
            },
        )
        prevSnapshot = snapshot

        if (polite.length > 0) {
            politeText = polite.join('. ')
            clearTimeout(politeTimer)
            politeTimer = setTimeout(() => {
                politeText = ''
            }, 5000)
        }
        if (assertive.length > 0) {
            assertiveText = assertive.join('. ')
            clearTimeout(assertiveTimer)
            assertiveTimer = setTimeout(() => {
                assertiveText = ''
            }, 5000)
        }
    })
</script>

<div class="sr-only" role="status" aria-live="polite" aria-atomic="true">{politeText}</div>
<div class="sr-only" role="alert" aria-live="assertive" aria-atomic="true">{assertiveText}</div>
