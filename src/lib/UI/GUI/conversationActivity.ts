import { tick } from 'svelte'
import { get, writable } from 'svelte/store'
import { language } from 'src/lang'
import { languageEnglish } from 'src/lang/en'
import { languageKorean } from 'src/lang/ko'
import { alertConfirm, notifyError, notifyInfo, notifyWarning } from 'src/ts/alert'
import { openChatTarget } from 'src/ts/characters'
import { changeChatTo, flushSaves, trackCharacterForSave } from 'src/ts/globalApi.svelte'
import { isNodeServer } from 'src/ts/platform'
import { beginPreparingSend, getPreparingSend, releasePreparingSend, type PreparingSend, isCharacterInMaintenance, isChatGenerating, requestStop, type GenState } from 'src/ts/process/generationState'
import { clearPendingSend } from 'src/ts/process/request/pendingSends'
import { releaseJobsForDeletedChat } from 'src/ts/process/request/jobRecovery'
import { resolveChatTarget, type ChatTarget } from 'src/ts/process/sendTarget'
import { forgetChat, replyKey, type ReplyReceipt } from 'src/ts/status/replyActivity'
import { clearChatSyncConflict, type ChatSyncConflict } from 'src/ts/status/chatSyncConflict'
import type { RequestStatusEntry } from 'src/ts/status/requestStatus'
import { loadChatDraft } from 'src/ts/storage/chatDraft'
import { draftIndicators, forgetComposerDraft } from 'src/lib/ChatScreens/composerDraft.svelte'
import { activityPanelOpen, alertStore, DBState, DynamicGUI, chatDeselected, folderSettingsTarget, modelPresetSelectCallback, presetSelectCallback, MobileSideBar, openCharacterManager, selectedCharID, settingsOpen, sideBarStore, openModuleListStore, openPresetList, openModelPresetList, openModelProfileBrowser, openPersonaList, personaSelectCallback, openMemoryPresetList, memoryPresetSelectCallback, openThemePresetList, bookmarkListOpen, hypaV3ModalOpen } from 'src/ts/stores.svelte'

export function activityLanguage() {
    if (DBState.db?.language === 'ko') return languageKorean
    if (DBState.db?.language === 'en') return languageEnglish
    return language
}

export function activityLabels() {
    return activityLanguage().requestStatus
}

export function activityDescription(running: number, unread: number, conflicts = 0) {
    const labels = activityLabels()
    return [
        conflicts && labels.conflictCount.replace('{n}', String(conflicts)),
        running && labels.runningCount.replace('{n}', String(running)),
        unread && labels.unreadCount.replace('{n}', String(unread)),
    ].filter(Boolean).join(', ')
}

export function selectNextAttentionTarget(opts: {
    unread: ReadonlyMap<string, ReplyReceipt>
    conflicts: ReadonlyMap<string, ChatSyncConflict>
    statuses: ReadonlyMap<string, RequestStatusEntry>
    generations: ReadonlyMap<string, GenState>
    current?: Partial<ChatTarget>
}): ChatTarget | null {
    // Priority: 1) oldest unread reply, 2) oldest sync conflict,
    // 3) stalled/failed request with target, 4) next running chat (round-robin past current).
    const unreadSorted = [...opts.unread.values()].sort((a, b) => a.completedAt - b.completedAt)
    if (unreadSorted.length > 0) return { chaId: unreadSorted[0].chaId, chatId: unreadSorted[0].chatId }

    const conflictSorted = [...opts.conflicts.values()].sort((a, b) => a.detectedAt - b.detectedAt)
    if (conflictSorted.length > 0) return { chaId: conflictSorted[0].chaId, chatId: conflictSorted[0].chatId }

    const troubled = [...opts.statuses.values()]
        .filter((e) => (e.phase === 'stalled' || e.phase === 'failed') && e.chaId && e.chatId)
        .sort((a, b) => a.startedAt - b.startedAt)
    if (troubled.length > 0) return { chaId: troubled[0].chaId!, chatId: troubled[0].chatId! }

    const running = [...opts.generations.entries()]
        .filter(([, g]) => !!g.charId)
        .map(([chatId, g]) => ({ chaId: g.charId!, chatId, startedAt: g.startedAt }))
        .sort((a, b) => a.startedAt - b.startedAt)
    if (running.length === 0) return null
    const curIdx = opts.current
        ? running.findIndex((r) => r.chaId === opts.current!.chaId && r.chatId === opts.current!.chatId)
        : -1
    const next = running[(curIdx + 1) % running.length]
    return { chaId: next.chaId, chatId: next.chatId }
}

export async function showConversation(target: ChatTarget) {
    const result = resolveChatTarget(target)?.char.trashTime ? 'missing' : await openChatTarget(target)
    if (result === 'missing') notifyInfo(language.requestStatus.targetMissing)
    if (result !== 'shown' && result !== 'loadFailed') return result
    const shown = DBState.db.characters[get(selectedCharID)]
    if (shown?.chaId !== target.chaId || shown.chats[shown.chatPage]?.id !== target.chatId) return 'superseded'
    for (const overlay of [activityPanelOpen, settingsOpen, openCharacterManager, openModuleListStore, openPresetList,
        openModelPresetList, openModelProfileBrowser, openPersonaList, openMemoryPresetList, openThemePresetList, bookmarkListOpen, hypaV3ModalOpen]) overlay.set(false)
    folderSettingsTarget.set(null)
    presetSelectCallback.set(null)
    modelPresetSelectCallback.set(null)
    personaSelectCallback.set(null)
    memoryPresetSelectCallback.set(null)
    MobileSideBar.set(0)
    if (get(DynamicGUI)) sideBarStore.set(false)
    window.dispatchEvent(new Event('reveal-conversation'))
    await tick()
    const screen = document.querySelector<HTMLElement>('[data-conversation-heading]')
    if (screen?.dataset.conversationHeading === target.chatId) screen.focus({ preventScroll: true })
    return result
}

// The core lease is synchronous. Notify composers across unmounts and navigation.
export const preparationChanges = writable(0)
export function reservePreparation(target: ChatTarget) {
    const loc = resolveChatTarget(target)
    if (!loc) return null
    const token = beginPreparingSend(target.chaId, target.chatId, loc.char.chats.map(c => c.id))
    if (token) preparationChanges.update(n => n + 1)
    return token
}

export function finishPreparation(token: PreparingSend) {
    if (getPreparingSend(token.chaId) !== token) return
    releasePreparingSend(token)
    preparationChanges.update(n => n + 1)
}

export function stopConversation(chatKey: string, owner: Pick<GenState, 'runId' | 'generationId' | 'charId'>) {
    const { runId, generationId, charId } = owner
    const result = requestStop({ chatKey, runId, generationId, onForceReleased: () => {
        clearPendingSend(chatKey, generationId, charId)
        notifyWarning(language.errors.generationForceReleased)
    } })
    if (result === 'requested') preparationChanges.update(n => n + 1)
    return result
}

export function mutationBlocked(target: ChatTarget) {
    if (!isChatGenerating(target.chatId) && getPreparingSend(target.chaId)?.chatId !== target.chatId && !isCharacterInMaintenance(target.chaId)) return false
    const chat = resolveChatTarget(target)?.chat
    notifyInfo(language.requestStatus.mutationBusy.replace('{chat}', chat?.name || language.Chat))
    return true
}

export async function deleteConversation(target: ChatTarget) {
    let before = resolveChatTarget(target)
    if (!before || mutationBlocked(target)) return
    if (before.char.chats.length <= 1) return notifyError(language.errors.onlyOneChat)
    const key = replyKey(target)
    let hasDraft = get(draftIndicators).has(key)
    if (!hasDraft) {
        const saved = await loadChatDraft(target.chaId, target.chatId)
        before = resolveChatTarget(target)
        if (!before || mutationBlocked(target)) return
        if (before.char.chats.length <= 1) return notifyError(language.errors.onlyOneChat)
        hasDraft = get(draftIndicators).has(key) || Boolean(
            (typeof saved?.m === 'string' && saved.m.trim()) ||
            (typeof saved?.t === 'string' && saved.t.trim()) ||
            saved?.files?.length
        )
    }
    if (get(alertStore).type !== 'none') return
    const confirmMessage = hasDraft
        ? `${language.removeConfirm}${before.chat.name}\n\n${activityLabels().deleteWithDraftWarning}`
        : language.removeConfirm + before.chat.name
    if (!await alertConfirm(confirmMessage)) return
    const loc = resolveChatTarget(target)
    if (!loc || mutationBlocked(target)) return
    const { char, chatIdx } = loc
    if (char.chats.length <= 1) return notifyError(language.errors.onlyOneChat)
    const selected = char.chats[char.chatPage]
    char.chats.splice(chatIdx, 1)
    const remembered = selected && char.chats.findIndex(c => selected.id ? c.id === selected.id : c === selected)
    char.chatPage = remembered >= 0 ? remembered : Math.min(chatIdx, char.chats.length - 1)
    if (loc.charIdx === get(selectedCharID) && selected?.id === target.chatId && !get(chatDeselected)) changeChatTo(char.chatPage)
    trackCharacterForSave(target.chaId)
    if (!await flushSaves({ persistOnDisk: isNodeServer }) || resolveChatTarget(target)) return
    if (DBState.db.nodeOnlyArchivedCharacters?.some(stub =>
        stub.chaId === target.chaId && stub.chatIds?.includes(target.chatId)
    )) return
    forgetChat(target)
    clearChatSyncConflict(target)
    forgetComposerDraft(target.chaId, target.chatId)
    void releaseJobsForDeletedChat(target.chatId, target.chaId)
}
