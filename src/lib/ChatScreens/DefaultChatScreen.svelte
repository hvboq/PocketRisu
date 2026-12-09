<script lang="ts">
    import { getActiveHypaV3Preset } from "src/ts/process/memory/memoryPresets";

    import Suggestion from './Suggestion.svelte';
    import { AlertTriangle, CameraIcon, ChevronUpIcon, ChevronDownIcon, ChevronsUpIcon, ChevronsDownIcon, DatabaseIcon, GlobeIcon, ImagePlusIcon, LanguagesIcon, Laugh, MenuIcon, MicOffIcon, PackageIcon, Plus, RefreshCcwIcon, ReplyIcon, Send, StepForwardIcon, XIcon, BrainIcon, ArrowDown, ZapIcon, Maximize2, Minimize2 } from "@lucide/svelte";
    import ShDropdownMenu from 'src/lib/UI/GUI/ShDropdownMenu.svelte';
    import ShDropdownMenuTrigger from 'src/lib/UI/GUI/ShDropdownMenuTrigger.svelte';
    import ShDropdownMenuContent from 'src/lib/UI/GUI/ShDropdownMenuContent.svelte';
    import ShDropdownMenuItem from 'src/lib/UI/GUI/ShDropdownMenuItem.svelte';
    import { selectedCharID, PlaygroundStore, createSimpleCharacter, hypaV3ModalOpen, ScrollToMessageStore, additionalChatMenu, additionalFloatingActionButtons, chatDeselected, chatPanelStore, alertStore, holdChatEditorOverlay } from "../../ts/stores.svelte";
    import { tick, untrack } from 'svelte';
    import Chat from "./Chat.svelte";
    import { getAdditionalChatLoadPages, getInitialChatLoadPages } from 'src/ts/chatLoadPages';
    import { type Chat as ChatData, type Message, loadTogglesFromChat, snapshotToggleValues } from "../../ts/storage/database.svelte";
    import { DBState } from 'src/ts/stores.svelte';
    import { getCharImage } from "../../ts/characters";
    import { sendChat } from "../../ts/process/index.svelte";
    import { getPreparingSend, type PreparingSend, generationStates, getCharacterGeneration, getGenerationStage, type GenState } from "../../ts/process/generationState";
    import { rememberReplyBeforeEdit, syncSelectedSwipe } from "../../ts/process/continueMessage";
    import { shouldDeferForEditor } from "src/ts/process/request/jobRecovery"
    import { claimPendingSend, hasResumable, resumableSends, takeResumable } from "../../ts/process/request/pendingSends";
    import { chatLoadFailures, ensureCurrentChatReady, fetchChatFromServer, suspendChatAutosave } from "../../ts/storage/chatStorage";
    import { sleep } from "../../ts/util";
    import { language } from "../../lang";
    import { isExpTranslator, translate } from "../../ts/translator/translator";
    import { alertConfirm, alertError, alertWait, notifySuccess, notifyError, notifyInfo } from "../../ts/alert";
    import { playNotificationSound } from '../../ts/notificationSound'
    import { isMobile, isNodeServer } from 'src/ts/platform'
    import { processScript } from "src/ts/process/scripts";
    import CreatorQuote from "./CreatorQuote.svelte";
    import { stopTTS } from "src/ts/process/tts";
    import MainMenu from '../UI/MainMenu.svelte';
    import AssetInput from './AssetInput.svelte';
    import { scrollWithinContainer } from './scrollWithin';
    import { aiLawApplies, chatFoldedState, chatFoldedStateMessageIndex, downloadFile, flushSaves, trackChatForSave } from 'src/ts/globalApi.svelte';
    import { runTrigger } from 'src/ts/process/triggers';
    import { v4 } from 'uuid';
    import { processMultiCommand } from 'src/ts/process/command';
    import { postChatFile } from 'src/ts/process/files/multisend';
    import { getInlayAsset, postInlayAsset } from 'src/ts/process/files/inlays';
    import { quickMenu } from 'src/ts/hotkey';
    import { getComposerDraft, type ComposerDraft } from './composerDraft.svelte'
    import { captureSendTarget, resolveChatTarget, saveSendTargetIfHidden, type ChatTarget } from 'src/ts/process/sendTarget'
    import { activityLabels, showConversation, stopConversation, mutationBlocked, reservePreparation, finishPreparation, preparationChanges } from '../UI/GUI/conversationActivity'
    import { unreadReplies, getUnreadReply, markReplyViewed, recordReplyReady } from 'src/ts/status/replyActivity'
    import { chatSyncConflicts, getChatSyncConflict } from 'src/ts/status/chatSyncConflict'
    import { exportConflictedChatBackup, repairChatSyncConflictInPlace, retryChatSyncConflict, saveConflictCopyAndResync } from '../UI/GUI/chatConflictRecovery'
    import { activityPanelOpen, settingsOpen, openCharacterManager, DynamicGUI, sideBarStore, MobileSideBar, chatEditorOverlay, openPresetList, openModelPresetList, openModelProfileBrowser, openPersonaList, openMemoryPresetList, openThemePresetList, bookmarkListOpen, popUpEditorStore, popupStore } from 'src/ts/stores.svelte'
    import { onMount } from 'svelte'

    import Chats from './Chats.svelte';
    import Button from '../UI/GUI/Button.svelte';
    import PluginDefinedIcon from '../Others/PluginDefinedIcon.svelte';

    const loadPlaygroundMenu = () => import('../Playground/PlaygroundMenu.svelte').then(m => m.default);

    // Whether an Enter keydown should send (vs insert a newline), based on the
    // per-platform send-key mode. Mobile uses sendKeyMobile, desktop sendKeyPC.
    function shouldSendOnEnter(e: KeyboardEvent): boolean {
        const mode = isMobile ? DBState.db.sendKeyMobile : DBState.db.sendKeyPC;
        // Match the configured combo EXACTLY — every other modifier must be absent,
        // so e.g. Alt+Enter or Ctrl+Shift+Enter inserts a newline instead of sending.
        switch (mode) {
            case 'enter': return !e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey;
            case 'ctrl-enter': return (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey;
            case 'shift-enter': return e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey;
            default: return false; // 'button'
        }
    }

    interface Props {
        openModuleList?: boolean;
        openChatList?: boolean;
        customStyle?: string;
    }

    let openMenu = $state(false)
    let loadPages = $state(getInitialChatLoadPages(DBState.db))
    let lastBlockedSendToastAt = 0
    const BLOCKED_SEND_STOP_OFFER_MS = 180_000
    let toggleStickers:boolean = $state(false)
    let showNewMessageButton = $state(false)
    let showScrollNav = $state(false)
    let scrollNavTimer: ReturnType<typeof setTimeout> | null = null
    let chatsInstance: any = $state()
    let isScrollingToMessage = $state(false)
    let scrollSerial = 0
    let { openModuleList = $bindable(false), openChatList = $bindable(false), customStyle = '' }: Props = $props();
    let currentCharacter = $derived(DBState.db.characters[$selectedCharID])
    let currentChatSlot = $derived(currentCharacter?.chats[currentCharacter.chatPage])
    let currentChatReady = $derived(!!currentChatSlot && !currentChatSlot._placeholder)
    let currentChat = $derived(currentChatReady ? currentChatSlot.message : [])
    let currentChatFmIndex = $derived(currentChatReady ? (currentChatSlot.fmIndex ?? -1) : -1)

    // ─── Per-chat composer draft ────────────────────────────────────────────
    // The message input is kept per chat, stored outside the chat body, so it
    // survives unmounting the chat view (e.g. accidentally opening Settings while
    // composing a long message). Keyed by character + chat id.
    let draftChaId = $derived(currentCharacter?.chaId ?? '')
    let draftChatId = $derived(currentChatSlot?.id ?? '')
    const draft = $derived.by(() => {
        const target = { chaId: draftChaId, chatId: draftChatId }
        return getComposerDraft(target.chaId, target.chatId, async () => {
            const location = resolveChatTarget(target)
            if (!location) return new Set()
            const chat = await fetchChatFromServer(target.chaId, location.chatIdx, target.chatId)
            const ids = new Set<string>()
            for (const message of chat?.message ?? []) {
                if (message.role === 'user' && message.chatId) ids.add(message.chatId)
            }
            return ids
        })
    })
    $effect(() => draft.retain())
    const persistDraftNow = () => draft.flush()

    const syncConflict = $derived(
        draftChaId && draftChatId
            ? getChatSyncConflict($chatSyncConflicts, { chaId: draftChaId, chatId: draftChatId })
            : undefined
    )
    let conflictActionBusy = $state(false)
    async function runConflictAction(fn: (target: ChatTarget) => Promise<boolean>) {
        if (conflictActionBusy || !draftChaId || !draftChatId) return
        conflictActionBusy = true
        try {
            await fn({ chaId: draftChaId, chatId: draftChatId })
        } finally {
            conflictActionBusy = false
        }
    }

    let composerFullscreen = $state(false)
    let heading: HTMLElement = $state()
    let tabVisible = $state(document.visibilityState === 'visible')
    onMount(() => {
        const visibility = () => { tabVisible = document.visibilityState === 'visible' }
        const reveal = () => { composerFullscreen = false; openMenu = false }
        document.addEventListener('visibilitychange', visibility)
        window.addEventListener('reveal-conversation', reveal)
        return () => {
            document.removeEventListener('visibilitychange', visibility)
            window.removeEventListener('reveal-conversation', reveal)
        }
    })
    const canView = $derived(currentChatReady && !$chatDeselected && tabVisible && !$settingsOpen && !$openCharacterManager &&
        !$activityPanelOpen && !openChatList && !openModuleList && !composerFullscreen && !chatEditorOverlay.count &&
        !$MobileSideBar && !($DynamicGUI && $sideBarStore) && $alertStore.type === 'none' && !$openPresetList && !$openModelPresetList &&
        !$openModelProfileBrowser && !$openPersonaList && !$openMemoryPresetList && !$openThemePresetList && !$bookmarkListOpen &&
        !$hypaV3ModalOpen && !popUpEditorStore.open && !popupStore.children)
    $effect(() => {
        const receipt = getUnreadReply($unreadReplies, { chaId: draftChaId, chatId: draftChatId })
        if (!canView || !receipt || receipt.chaId !== draftChaId) return
        const rendered = heading
        if (!rendered) return
        let active = true
        let observer: MutationObserver
        const acknowledge = () => {
            if (!active || !rendered.isConnected || !canView || document.visibilityState !== 'visible' ||
                draftChaId !== receipt.chaId || draftChatId !== receipt.chatId) return
            if (document.querySelector('dialog[open], [role="dialog"][data-state="open"], [aria-modal="true"]:not([data-state="closed"])')) {
                if (!observer) {
                    observer = new MutationObserver(acknowledge)
                    observer.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['open', 'data-state', 'aria-modal'] })
                }
                return
            }
            observer?.disconnect()
            markReplyViewed(receipt, receipt.runId)
        }
        void tick().then(acknowledge)
        return () => { active = false; observer?.disconnect() }
    })

    // Best-effort persist on tab hide / unload (refresh, app switch): the
    // unmount cleanup above does not fire on a hard page teardown.
    $effect(() => {
        const onHide = () => { if (document.visibilityState === 'hidden') persistDraftNow() }
        const onPageHide = () => persistDraftNow()
        document.addEventListener('visibilitychange', onHide)
        window.addEventListener('pagehide', onPageHide)
        return () => {
            document.removeEventListener('visibilitychange', onHide)
            window.removeEventListener('pagehide', onPageHide)
        }
    })

    /** Await hydration of active chat. Returns full Chat or null on failure. */
    async function ensureActiveChatReady(target = captureSendTarget()): Promise<ChatData | null> {
        const loc = resolveChatTarget(target)
        if (!loc) return null
        if (loc.chat._placeholder) await ensureCurrentChatReady(loc.char.chats, loc.chatIdx, loc.char.chaId)
        const live = resolveChatTarget(target)?.chat
        return live && !live._placeholder ? live : null
    }

    // The load that failed never applied this chat's saved toggles (the
    // select/change paths do that only on success), so apply them here.
    async function retryChatLoad() {
        const char = DBState.db.characters[$selectedCharID]
        const chatId = char?.chats[char.chatPage]?.id
        const hydrated = await ensureActiveChatReady().catch(() => null)
        const now = DBState.db.characters[$selectedCharID]
        if (hydrated && now?.chaId === char?.chaId && now?.chats[now.chatPage]?.id === chatId) {
            loadTogglesFromChat(hydrated)
        }
    }

    function scrollToBottom() {
        chatsInstance?.scrollToLatestMessage();
    }

    function bumpScrollNav() {
        showScrollNav = true
        if (scrollNavTimer) clearTimeout(scrollNavTimer)
        scrollNavTimer = setTimeout(() => { showScrollNav = false }, 1500)
    }

    function getLoadedMessages(container: HTMLElement) {
        return Array.from(container.querySelectorAll('[data-chat-index]'))
            .map(el => ({ el: el as HTMLElement, idx: parseInt(el.getAttribute('data-chat-index')!) }))
            .sort((a, b) => a.idx - b.idx)
    }

    // Top of currently loaded messages (no force-load of older pages).
    function scrollToLoadedTop() {
        const container = document.querySelector('.default-chat-screen') as HTMLElement | null
        if (!container) return
        const messages = getLoadedMessages(container)
        if (messages.length === 0) return
        scrollWithinContainer(messages[0].el, container, { block: 'start', behavior: 'smooth' })
    }

    // Literal bottom of the scroll (end of the latest message).
    function scrollToLoadedBottom() {
        const container = document.querySelector('.default-chat-screen') as HTMLElement | null
        if (!container) return
        const messages = getLoadedMessages(container)
        if (messages.length === 0) return
        scrollWithinContainer(messages[messages.length - 1].el, container, { block: 'end', behavior: 'smooth' })
    }

    function navigateMessage(direction: 'prev' | 'next') {
        const container = document.querySelector('.default-chat-screen') as HTMLElement | null
        if (!container) return
        const messages = Array.from(container.querySelectorAll('[data-chat-index]'))
            .map(el => ({ el: el as HTMLElement, idx: parseInt(el.getAttribute('data-chat-index')!) }))
            .sort((a, b) => a.idx - b.idx)
        if (messages.length === 0) return

        const containerRect = container.getBoundingClientRect()
        const threshold = 30

        // Find the message currently at the top of the viewport
        let current = messages[0]
        for (const msg of messages) {
            const rect = msg.el.getBoundingClientRect()
            if (rect.bottom > containerRect.top + threshold) {
                current = msg
                break
            }
        }

        const currentRect = current.el.getBoundingClientRect()

        if (direction === 'prev') {
            const topVisible = currentRect.top >= containerRect.top - threshold
            if (!topVisible) {
                // Current message top is hidden → scroll to its start
                scrollWithinContainer(current.el, container, { block: 'start', behavior: 'smooth' })
            } else {
                // Already at top → go to previous message start
                const prev = messages.find(m => m.idx === current.idx - 1)
                if (prev) {
                    scrollWithinContainer(prev.el, container, { block: 'start', behavior: 'smooth' })
                }
            }
        } else {
            const bottomVisible = currentRect.bottom <= containerRect.bottom + threshold
            if (!bottomVisible) {
                // Current message bottom is hidden → scroll to its end
                scrollWithinContainer(current.el, container, { block: 'end', behavior: 'smooth' })
            } else {
                // Already see the end → go to next message start
                const next = messages.find(m => m.idx === current.idx + 1)
                if (next) {
                    scrollWithinContainer(next.el, container, { block: 'start', behavior: 'smooth' })
                }
            }
        }
    }
    $effect(() => {
        if(ScrollToMessageStore.value !== -1){
            const index = ScrollToMessageStore.value
            ScrollToMessageStore.value = -1
            scrollToMessage(index)
        }
    })

    async function scrollToMessage(index: number){
        const serial = ++scrollSerial
        const origin = draft
        const stillHere = () => serial === scrollSerial && draft === origin && heading?.isConnected
        // Forces the loading of past messages not rendered on the screen
        isScrollingToMessage = true
        try {
            const totalMessages = currentChat.length
            const neededLoadPages = totalMessages - index + 5

            if(loadPages < neededLoadPages){
                loadPages = neededLoadPages
                await tick()
            }

            let element: Element | null = null;
            // Poll for element existence (max 5 seconds)
            for(let i = 0; i < 50; i++){
                if (!stillHere()) return
                element = document.querySelector(`[data-chat-index="${index}"]`)
                if(element) break;
                await sleep(100)
            }

            const chatContainer = document.querySelector('.default-chat-screen') as HTMLElement | null;
            if (!stillHere()) return
            const preIndex = Math.max(0, index - 3)
            const preElement = document.querySelector(`[data-chat-index="${preIndex}"]`)
            // Scroll within the chat container only — raw scrollIntoView climbs to
            // documentElement and, if the root is inflated, shoves the whole page up.
            if(chatContainer && preElement){
                scrollWithinContainer(preElement as HTMLElement, chatContainer, { block: 'start', behavior: 'instant' })
            } else if(chatContainer && element){
                scrollWithinContainer(element as HTMLElement, chatContainer, { block: 'start', behavior: 'instant' })
            }
            await sleep(50)

            if(element && stillHere()){
                // Wait for images to load to prevent layout shift
                if(chatContainer) {
                    const images = Array.from(chatContainer.querySelectorAll('img'));
                    const promises = images.map(img => {
                        if (img.complete) return Promise.resolve();
                        return new Promise(resolve => {
                            img.onload = () => resolve(null);
                            img.onerror = () => resolve(null);
                        });
                    });
                    // Wait for all images or timeout after 4 seconds
                    await Promise.race([
                        Promise.all(promises),
                        sleep(4000)
                    ]);
                }

                if (!stillHere()) return
                if(chatContainer){
                    scrollWithinContainer(element as HTMLElement, chatContainer, { block: 'start', behavior: 'instant' })
                    // Small delay and scroll again to ensure position is correct after any final layout adjustments
                    await sleep(50)
                    if (!stillHere()) return
                    scrollWithinContainer(element as HTMLElement, chatContainer, { block: 'start', behavior: 'instant' })
                }

                element.classList.add('ring-2', 'ring-blue-500')
                setTimeout(() => {
                    element.classList.remove('ring-2', 'ring-blue-500')
                }, 2000)
            }
        } finally {
            if (serial === scrollSerial) isScrollingToMessage = false
        }
    }

    async function send(){
        return sendMain(false)
    }
    async function sendContinue(){
        return sendMain(true)
    }

    const labels = $derived(activityLabels())
    async function sendMain(continueResponse: boolean, suggestion?: string) {
        const fromDraft = !continueResponse && suggestion === undefined
        if (fromDraft && inputTranslationBlocked) return
        const { chaId: targetChaId, chatId: targetChatId } = captureSendTarget()
        if (!targetChaId || !targetChatId) return
        const target = { chaId: targetChaId, chatId: targetChatId }
        const origin = draft
        const sentInput = fromDraft ? origin.text : suggestion ?? ''
        const sentTranslation = fromDraft ? origin.translation : ''
        const sentFiles = fromDraft ? [...origin.files] : []
        const draftRev = origin.editRevision
        const toggleSnapshot = snapshotToggleValues(DBState.db)
        const hydrating = !currentChatReady
        if (currentCharGenEntry) {
            const [chatKey, owner] = currentCharGenEntry
            if ($alertStore.type !== 'none' || Date.now() - lastBlockedSendToastAt <= 1000) return
            lastBlockedSendToastAt = Date.now()
            if (chatKey !== targetChatId && Date.now() - owner.startedAt > BLOCKED_SEND_STOP_OFFER_MS) {
                if (await alertConfirm(language.errors.otherChatGenerationStopConfirm)) stopConversation(chatKey, owner)
            } else notifyInfo(chatKey === targetChatId ? language.errors.chatStillGenerating : language.errors.otherChatGenerating)
            return
        }
        const token = reservePreparation(target)
        if (!token) return
        const releaseDraft = continueResponse ? undefined : origin.retain()
        const owns = () => getPreparingSend(targetChaId) === token && !token.controller.signal.aborted
        function commitText(messageId?: string) {
            const unchanged = fromDraft && origin.editRevision === draftRev && origin.text === sentInput
            if (isNodeServer && messageId) {
                trackChatForSave(targetChaId, targetChatId)
                const superseded = unchanged ? undefined : { m: sentInput, t: sentTranslation }
                void origin.clearAfterSubmission(messageId, flushSaves({ persistOnDisk: true }), superseded, sentFiles)
            } else {
                if (messageId) origin.clearFiles(file => sentFiles.includes(file))
                if (unchanged) {
                    origin.setText('')
                    origin.setText('', true)
                }
            }
            origin.flush()
        }
        try {
            const ready = await ensureActiveChatReady(target)
            if (!ready || !owns()) return
            if (hydrating && !DBState.db.disableToggleBinding && ready.savedToggleValues) {
                for (const key of ready.savedToggleUnsetKeys ?? []) delete toggleSnapshot[key]
                Object.assign(toggleSnapshot, ready.savedToggleValues)
            }
            if (continueResponse) {
                if (ready.message.at(-1)?.role === 'char') await sendChatMain(true, token, false, toggleSnapshot)
                return
            }
            if (sentInput.startsWith('/')) {
                // Multisend admits each line through its own send lifecycle.
                const multi = /(?:^|\|)\s*\/multisend\b/i.test(sentInput)
                if (multi) finishPreparation(token)
                const handled = await processMultiCommand(sentInput, target, token.controller.signal)
                if (handled !== false) { commitText(); return }
                if (multi || !owns()) return
            }
            const loc = resolveChatTarget(target)
            if (!loc || loc.chat._placeholder || !owns()) return
            const input = sentInput + sentFiles.map(f => '{{inlayed::' + f.id + '}}').join('')
            const history = JSON.stringify(loc.chat.message)
            let triggered: Message[] | undefined
            let data = input
            if (input && loc.char.type === 'character') {
                const result = await runTrigger(loc.char, 'input', { chat: loc.chat, signal: token.controller.signal, toggleSnapshot })
                if (!owns()) return
                triggered = result?.chat.message
                const live = resolveChatTarget(target)
                if (!live || live.chat._placeholder) return
                data = await processScript(live.char, input, 'editinput', undefined, { chat: live.chat, signal: token.controller.signal, toggleSnapshot })
            }
            const live = resolveChatTarget(target)
            if (!owns() || !live || live.chat._placeholder || JSON.stringify(live.chat.message) !== history) return
            if (triggered) live.chat.message = triggered
            let messageId: string | undefined
            if (input || (DBState.db.useSayNothing && live.chat.message.at(-1)?.role !== 'user')) {
                messageId = v4()
                live.chat.message.push({ role: 'user', data: input ? data : '*says nothing*', time: Date.now(), chatId: messageId })
            }
            commitText(messageId)
            saveSendTargetIfHidden(target)
            await sendChatMain(false, token, false, toggleSnapshot)
        } finally {
            finishPreparation(token)
            releaseDraft?.()
        }
    }

    // Fullscreen compose mode: the same messageInput, just shown in a full-screen
    // editor. Enter inserts a newline (no send); sending is via the Send button.
    let fullscreenEle:HTMLTextAreaElement = $state()
    // Lift the chat layer above the docked sidebar while the editor is open (see ChatScreen).
    $effect(() => {
        if (composerFullscreen) return holdChatEditorOverlay()
    })
    $effect(() => {
        if (composerFullscreen && fullscreenEle) {
            const el = fullscreenEle
            requestAnimationFrame(() => {
                el.focus()
                el.selectionStart = el.selectionEnd = el.value.length
            })
        }
    })
    async function exitFullscreen(){
        composerFullscreen = false
        persistDraftNow()   // checkpoint the draft on return from the expanded composer
        await tick()   // let the inline composer re-measure with the latest text
        updateInputSizeAll()
        if (!inputTranslationBlocked) updateInputTranslation(false)
    }
    function sendFullscreen(){
        if (currentCharGenerating || !!preparation || !!sibling || inputTranslationBlocked) return
        composerFullscreen = false
        void send()
    }

    // With an empty input (and no attachments) and the last message being the
    // user's, pressing send doesn't add a new message — it regenerates a reply
    // to that last message. Surface that as a reroll affordance.
    const willResend = $derived.by(() => {
        if (draft.text !== '' || draft.files.length > 0) return false
        const cha = DBState.db.characters[$selectedCharID]
        if (!cha) return false
        const msgs = cha.chats?.[cha.chatPage]?.message
        if (!msgs || msgs.length === 0) return false
        return msgs[msgs.length - 1].role === 'user'
    })

    function getLastCharMsg(msgs = DBState.db.characters[$selectedCharID]?.chats[DBState.db.characters[$selectedCharID].chatPage]?.message) {
        if (!msgs || msgs.length === 0) return null
        for (let i = msgs.length - 1; i >= 0; i--) {
            if (msgs[i].role === 'char' && !msgs[i].isComment && !msgs[i].disabled) return msgs[i]
        }
        return null
    }

    async function reroll() {
        const { chaId, chatId } = captureSendTarget()
        if (!chaId || !chatId) return
        const target = { chaId, chatId }
        const initial = resolveChatTarget(target)
        if (!initial || initial.chat._placeholder) return
        const token = reservePreparation(target)
        if (!token) return
        const autosave = suspendChatAutosave(chaId, chatId)
        const resumeAutosave = () => {
            if (autosave.resume()) trackChatForSave(chaId, chatId)
        }
        let superseded = false
        let rollback: (() => void) | undefined
        const unsubscribe = generationStates.subscribe(map => {
            const owner = map.get(chatId)
            if (owner && owner.runId !== token.runId) superseded = true
            if (!owner && token.controller.signal.aborted && !superseded) rollback?.()
        })
        try {
            // A queued save must finish reading the original reply before reroll changes the chat.
            await autosave.idle
            const loc = resolveChatTarget(target)
            if (!loc || loc.chat._placeholder || token.controller.signal.aborted || getPreparingSend(chaId) !== token) return
            const messages = loc.chat.message
            const previous = getLastCharMsg(messages)
            if (!previous) return
            for (const message of messages) message.chatId ??= v4()
            const cha = [...messages]
            const trailing: Message[] = []
            while (cha.length && (cha.at(-1).isComment || cha.at(-1).disabled)) trailing.unshift(cha.pop())
            if (!cha.length || cha.at(-1) !== previous) return
            syncSelectedSwipe(previous)
            const savedSwipes = [...(previous.swipes ?? [previous.data])]
            const saying = previous.saying
            let remaining = 2
            while (cha.length > 0 && cha.at(-1).role !== 'user') {
                if (cha.at(-1).saying === saying && --remaining === 0) break
                cha.pop()
            }
            const length = cha.length
            const removed = messages.slice(length)
            const prefixIds = cha.map(message => message.chatId)
            const belongs = (m: Message) => (m.generationInfo as { runId?: string })?.runId === token.runId || m.chatId === token.runId
            let restored = false
            rollback = () => {
                const live = resolveChatTarget(target)?.chat
                if (!live || live._placeholder || restored || superseded) return
                const current = live.message
                // Prompt preparation can change the text of a retained message.
                if (!prefixIds.every((id, index) => current[index]?.chatId === id) || !current.slice(length).every(belongs)) return
                current.splice(length, current.length - length, ...removed)
                restored = true
                resumeAutosave()
                saveSendTargetIfHidden(target)
            }
            loc.chat.message = cha
            openMenu = false
            let finalized = false
            let finalizedReplyId: string | undefined
            let replySaveFailed = false
            const generated = await sendChatMain(false, token, true, undefined, ({ chat }) => {
                if (chat._placeholder || restored || superseded || token.controller.signal.aborted) return false
                const added = chat.message.slice(length)
                const reply = added.findLast(m => m.role === 'char' && belongs(m) && m.data && m.chatId)
                if (!reply || !added.every(m => belongs(m) || m.isComment)) return false
                chat.message.push(...trailing)
                reply.swipes = [...savedSwipes, reply.data]
                reply.swipeId = reply.swipes.length - 1
                finalized = true
                finalizedReplyId = reply.chatId
                resumeAutosave()
                return true
            }, () => { replySaveFailed = true })
            const live = resolveChatTarget(target)?.chat
            const preparing = getPreparingSend(chaId)
            if (generated && finalized && finalizedReplyId && live && !live._placeholder && !restored && !superseded && (!preparing || preparing === token) && !$generationStates.has(chatId) && !token.controller.signal.aborted) {
                saveSendTargetIfHidden(target)
                if (!replySaveFailed) {
                    recordReplyReady({ ...target, runId: token.runId, messageId: finalizedReplyId, completedAt: Date.now() })
                }
            } else rollback()
        } finally {
            resumeAutosave()
            unsubscribe()
            finishPreparation(token)
        }
    }

    function moveSwipe(step: -1 | 1) {
        if (mutationBlocked({ chaId: draftChaId, chatId: draftChatId })) return
        const lastMsg = getLastCharMsg()
        if (!lastMsg?.swipes || lastMsg.swipes.length < 2) return
        const selected = syncSelectedSwipe(lastMsg)
        if (selected === undefined) return

        const count = lastMsg.swipes.length
        rememberReplyBeforeEdit(lastMsg)
        lastMsg.swipeId = (selected + step + count) % count
        lastMsg.data = lastMsg.swipes[lastMsg.swipeId]
        DBState.db.characters[$selectedCharID].reloadKeys += 1
    }

    function deleteSwipe() {
        if (mutationBlocked({ chaId: draftChaId, chatId: draftChatId })) return
        const lastMsg = getLastCharMsg()
        if (!lastMsg || !lastMsg.swipes || lastMsg.swipes.length <= 1) return

        const idx = lastMsg.swipeId ?? 0
        rememberReplyBeforeEdit(lastMsg)
        lastMsg.swipes.splice(idx, 1)

        if (idx >= lastMsg.swipes.length) {
            lastMsg.swipeId = lastMsg.swipes.length - 1
        }
        lastMsg.swipeId ??= 0
        lastMsg.data = lastMsg.swipes[lastMsg.swipeId]

        if (lastMsg.swipes.length === 1) {
            delete lastMsg.swipes
            delete lastMsg.swipeId
        }
        DBState.db.characters[$selectedCharID].reloadKeys += 1
    }

    // Stop affordance & spinner stage are per-chat; send blocking is per-character
    // so multiple characters can generate in parallel while each character keeps
    // at most one active request.
    let currentChatOwner = $derived($generationStates.get(draftChatId))
    let currentChatGenerating = $derived(!!currentChatOwner)
    let currentChatStage = $derived(getGenerationStage(draftChatId, $generationStates))
    let currentCharGenEntry = $derived(
        getCharacterGeneration(
            currentCharacter?.chaId,
            $generationStates,
            currentCharacter?.chats?.map(c => c.id),
        ),
    )
    let currentCharGenerating = $derived(!!currentCharGenEntry)

    const preparation = $derived.by(() => {
        void $preparationChanges
        void $generationStates
        return getPreparingSend(draftChaId)
    })
    const sibling = $derived.by(() => {
        for (const [chatId, owner] of $generationStates) {
            if (chatId !== draftChatId && (owner.charId === draftChaId || (!owner.charId && currentCharacter?.chats.some(c => c.id === chatId))))
                return { chatId, owner }
        }
        if (preparation && preparation.chatId !== draftChatId)
            return { chatId: preparation.chatId, owner: { runId: preparation.runId, generationId: preparation.runId, charId: draftChaId } }
        return null
    })

    async function sendChatMain(
        continued: boolean,
        token: PreparingSend,
        deferReplyReady = false,
        toggleSnapshot?: Record<string, string>,
        beforeClaim?: (ctx: { chat: ChatData, runId: string, messageId?: string }) => boolean | void,
        onReplySaveFailed?: () => void,
    ) {
        try {
            let replySaveFailed = false
            const generated = await sendChat(-1, { continue: continued, targetChaId: token.chaId, targetChatId: token.chatId,
                preparingToken: token, signal: token.controller.signal, deferReplyReady, toggleSnapshot, beforeClaim,
                onReplySaveFailed: () => {
                    replySaveFailed = true
                    onReplySaveFailed?.()
                },
            })
            if (generated && !replySaveFailed && !token.controller.signal.aborted && DBState.db.playMessage) {
                playNotificationSound(DBState.db.messageSound, DBState.db.messageSoundVolume)
            }
            return generated
        } catch (error) {
            console.error(error)
            alertError(error)
            return false
        }
    }

    async function resumeInterruptedSend(target: ChatTarget) {
        if (shouldDeferForEditor(target.chaId, target.chatId)) return
        const loc = resolveChatTarget(target)
        if (!loc || loc.chat._placeholder) return
        const token = reservePreparation(target)
        if (!token) return
        try {
            const rec = takeResumable(target.chatId, target.chaId)
            const last = loc.chat.message.at(-1)
            if (!rec || rec.ownerCharId !== target.chaId || !rec.userMessageId || last?.role !== 'user' || last.chatId !== rec.userMessageId) return
            const messageId = last.chatId
            if (!await claimPendingSend(target.chatId, rec.generationId ?? '', target.chaId, rec.userMessageId, rec.createdAt)) return
            const tail = resolveChatTarget(target)?.chat.message?.at(-1)
            if (getPreparingSend(target.chaId) === token && tail?.chatId === messageId && tail.role === 'user') await sendChatMain(false, token)
        } finally { finishPreparation(token) }
    }

    $effect(() => {
        const target = { chaId: draftChaId, chatId: draftChatId }
        if (!currentChatReady || !hasResumable($resumableSends, target.chatId, target.chaId) || currentCharGenerating || preparation) return
        const timer = setTimeout(() => { void resumeInterruptedSend(target) }, 0)
        return () => clearTimeout(timer)
    })

    function abortChat() {
        const owner = $generationStates.get(draftChatId) ?? (preparation?.chatId === draftChatId ? { runId: preparation.runId, generationId: preparation.runId, charId: draftChaId } : null)
        if (owner) stopConversation(draftChatId, owner)
    }

    let { userIconPortrait, currentUsername, userIcon } = $derived.by(() => {
        const bindedPersona = DBState?.db?.characters?.[$selectedCharID]?.chats?.[DBState?.db?.characters?.[$selectedCharID]?.chatPage]?.bindedPersona

        if(bindedPersona){
            const persona = DBState.db.personas.find((p) => p.id === bindedPersona)
            if(persona){
                return {
                    currentUsername: persona.name,
                    userIconPortrait: persona.largePortrait,
                    userIcon: persona.icon
                }
            }
        }

        const selectedPersonaIndex = DBState.db.selectedPersona
        return {
            currentUsername: DBState.db.username,
            userIconPortrait: DBState.db.personas[selectedPersonaIndex].largePortrait,
            userIcon: DBState.db.personas[selectedPersonaIndex].icon
        }
    })

    let inputHeight = $state("44px")
    let multiline = $state(false)
    let inputOverflow = $state(false)
    let inputEle:HTMLTextAreaElement = $state()
    let inputTranslateHeight = $state("44px")
    let inputTranslateEle:HTMLTextAreaElement = $state()

    // Standard theme: composer width follows the configured chat width (matches message cards).
    // Other themes: no width limit (original full-width behavior).
    let isStandardTheme = $derived(DBState.db.theme === '')
    let composerWidthClass = $derived(
        !isStandardTheme ? '' :
        DBState.db.nodeOnlyStandardChatWidth === 'full' ? 'max-w-full' :
        DBState.db.nodeOnlyStandardChatWidth === 'wide' ? 'max-w-6xl' :
        'max-w-3xl'
    )
    // Effective persona name for the input placeholder (chat-bound persona overrides the selected one).
    let activePersonaName = $derived.by(() => {
        const chat = DBState.db.characters[$selectedCharID]?.chats?.[DBState.db.characters[$selectedCharID]?.chatPage]
        const bound = chat?.bindedPersona ? DBState.db.personas.find(p => p.id === chat.bindedPersona) : null
        return (bound ?? DBState.db.personas[DBState.db.selectedPersona])?.name || 'User'
    })

    function updateInputSizeAll() {
        updateInputSize()
        updateInputTranslateSize()
    }

    function updateInputTranslateSize() {
        if(inputTranslateEle) {
            inputTranslateEle.style.height = "0";
            inputTranslateHeight = (inputTranslateEle.scrollHeight) + "px";
            inputTranslateEle.style.height = inputTranslateHeight
        }
    }
    // Measure the textarea's content height at a given css width (empty = current
    // flex width), restoring the override afterwards.
    function measureHeightAt(cssWidth:string):number {
        const prev = inputEle.style.width
        inputEle.style.height = "0"
        if(cssWidth) inputEle.style.width = cssWidth
        const h = inputEle.scrollHeight
        inputEle.style.width = prev
        return h
    }

    // Width the textarea would have on a single inline row (pill content minus the
    // icon buttons and gaps). Computed from layout-independent sizes — the pill is
    // always full width and the icons are fixed-size — so it does NOT depend on the
    // current `multiline` state. That's what stops the 1↔2 line flip-flop.
    function inlineColWidth():number {
        const pill = inputEle.parentElement
        if(!pill) return 0
        const cs = getComputedStyle(pill)
        const padX = (parseFloat(cs.paddingLeft) || 0) + (parseFloat(cs.paddingRight) || 0)
        const gap = parseFloat(cs.columnGap || cs.gap || '0') || 0
        let used = 0, others = 0
        for(const c of Array.from(pill.children) as HTMLElement[]){
            if(c === inputEle) continue
            used += c.offsetWidth
            others++
        }
        return pill.clientWidth - padX - used - gap * others
    }

    function updateInputSize() {
        if(inputEle){
            const col = inlineColWidth()
            const ref = col > 0 ? col + "px" : ""
            // Gemini-style hysteresis: once the text grows past one line it stays
            // multiline until the input is fully cleared. Reflow is therefore a
            // one-way latch (cleared only on empty), so the layout toggle can never
            // feed back into the width measurement and flip-flop 1↔2 lines.
            // Locals instead of re-reading the state just written: a state the
            // effect read and then changed makes it run (and measure) again.
            let isMultiline = multiline
            let inlineHeight: number | undefined
            if(draft.text === ''){
                isMultiline = false
            } else if(!isMultiline){
                inlineHeight = measureHeightAt(ref)
                if(inlineHeight > 50) isMultiline = true
            }
            multiline = isMultiline
            // Height for the width that will actually be shown; a composer that
            // stays inline already measured it above.
            const sh = isMultiline ? measureHeightAt("100%") : (inlineHeight ?? measureHeightAt(ref))
            // Cap the composer at ~60% of the viewport; beyond that it scrolls.
            const maxH = Math.round(window.innerHeight * 0.6)
            const height = Math.min(sh, maxH) + "px"
            inputHeight = height
            inputEle.style.height = height
            inputOverflow = sh > maxH
        }
    }

    // Typing reaches the composer through bind:value, so this effect is the
    // one place a keystroke measures it (an extra call in oninput measured the
    // same text twice, translate box included). It runs after the DOM update:
    // text set from code (a translation, an inserted sticker or file) is only
    // in the textarea by then, and a pre-effect measured the old text.
    $effect(() => {
        updateInputSize()
    });
    // The translate box is measured after its DOM value updates, which covers
    // both typing in it and a translation written into it.
    $effect(() => {
        draft.translation
        if(inputTranslateEle) untrack(() => updateInputTranslateSize())
    });

    let inputTranslation = $state.raw<{ controller: AbortController; reverse: boolean }>()
    const inputTranslationEnabled = $derived(DBState.db.useAutoTranslateInput && !!DBState.db.translator)
    const waitingForInputTranslation = $derived(inputTranslationEnabled && !!inputTranslation?.reverse)
    const inputTranslationBlocked = $derived(draft.needsInputTranslation === true)
    function cancelInputTranslation() {
        inputTranslation?.controller.abort()
        inputTranslation = undefined
    }
    function editMainInput(value: string) {
        if (inputTranslation?.reverse) cancelInputTranslation()
        draft.setMainInput(value)
    }
    $effect(() => {
        void draft
        void DBState.db.useAutoTranslateInput
        void DBState.db.translator
        void DBState.db.translatorType
        void DBState.db.translatorInputLanguage
        return cancelInputTranslation
    })
    async function updateInputTranslation(reverse: boolean) {
        cancelInputTranslation()
        const origin = draft
        const revision = () => reverse ? origin.textReplacementRevision : origin.editRevision
        const editRevision = revision()
        const text = reverse ? origin.translation : origin.text
        if (!DBState.db.useAutoTranslateInput || !DBState.db.translator) return
        const expensive = isExpTranslator()
        if (!text.trim() || (expensive && !reverse)) {
            if (reverse) origin.applyInputTranslation('')
            else origin.setText('', true)
            return
        }
        const request = { controller: new AbortController(), reverse }
        inputTranslation = request
        const { signal } = request.controller
        const context = { char: currentCharacter, chat: currentChatSlot, signal, throwOnFailure: reverse }
        // Restoring the saved opposite field can finish during a translation.
        const valid = () => !signal.aborted && draft === origin && revision() === editRevision && DBState.db.useAutoTranslateInput
        try {
            if (expensive) await sleep(1500)
            if (!valid()) return
            const translated = await translate(text, reverse, context)
            if (valid() && translated) {
                if (reverse) origin.applyInputTranslation(translated)
                else origin.setText(translated, true)
            }
        } catch (error) {
            if (valid()) console.error(error)
        } finally {
            if (inputTranslation === request) inputTranslation = undefined
        }
    }

    async function attachFile(origin: ComposerDraft, file: Parameters<typeof postChatFile>[0]) {
        const done = origin.retain()
        try {
            const results = await postChatFile(file)
            if (!resolveChatTarget(origin)) return
            for (const result of results || []) {
                if (result?.type === 'asset') origin.addFile(result.data)
                if (result?.type === 'text') origin.appendMainInput('{{file::' + result.name + '::' + result.data + '}}')
            }
        } finally { done() }
    }

    async function screenShot(){
        try {
            loadPages = Infinity
            const html2canvas = await import('html-to-image');
            const chats = document.querySelectorAll('.default-chat-screen .risu-chat')
            alertWait("Taking screenShot...")
            let canvases:HTMLCanvasElement[] = []

            for(const chat of chats){
                const cnv = await html2canvas.toCanvas(chat as HTMLElement)
                alertWait("Taking screenShot... "+canvases.length+"/"+chats.length)
                canvases.push(cnv)
            }

            canvases.reverse()

            alertWait("Merging images...")

            let mergedCanvas = document.createElement('canvas');
            mergedCanvas.width = 0;
            mergedCanvas.height = 0;
            let mergedCtx = mergedCanvas.getContext('2d');

            let totalHeight = 0;
            let maxWidth = 0;
            for(let i = 0; i < canvases.length; i++) {
                let canvas = canvases[i];
                totalHeight += canvas.height;
                maxWidth = Math.max(maxWidth, canvas.width);

                mergedCanvas.width = maxWidth;
                mergedCanvas.height = totalHeight;
            }

            mergedCtx.fillStyle = 'var(--risu-theme-bgcolor)'
            mergedCtx.fillRect(0, 0, maxWidth, totalHeight);
            let indh = 0
            for(let i = 0; i < canvases.length; i++) {
                let canvas = canvases[i];
                indh += canvas.height
                mergedCtx.drawImage(canvas, 0, indh - canvas.height);
                canvases[i].remove();
            }

            if(mergedCanvas){
                await downloadFile(`chat-${v4()}.png`, Buffer.from(mergedCanvas.toDataURL('png').split(',').at(-1), 'base64'))
                mergedCanvas.remove();
            }
            notifySuccess(language.screenshotSaved)
            loadPages = getInitialChatLoadPages(DBState.db)
        } catch (error) {
            console.error(error)
            notifyError("Error while taking screenshot")
        }
    }

    
</script>

{#snippet inputTranslationStatus(id: string)}
    {#if inputTranslationBlocked}
        <div class="flex flex-wrap items-baseline gap-x-2 text-xs text-textcolor2">
            <span {id} role="status">{waitingForInputTranslation ? language.translating : language.inputTranslationIncomplete}</span>
            {#if !waitingForInputTranslation && inputTranslationEnabled}
                <button type="button" class="underline" onclick={() => updateInputTranslation(true)}>{language.retryInputTranslation}</button>
            {/if}
        </div>
    {/if}
{/snippet}


{#snippet conflictBanner()}
    {#if syncConflict && currentChatReady}
        {@const conflictDesc = syncConflict.kind === 'unresolved-ref'
            ? labels.conflictUnresolvedRef
            : syncConflict.kind === 'conflicting-append'
                ? labels.conflictAppend
                : labels.conflictRetryExhausted}
        <div role="alert" class="mb-2 flex flex-col gap-2 rounded-md border border-draculared/60 bg-darkbg p-3 text-sm text-textcolor">
            <div class="flex items-start gap-2">
                <AlertTriangle size={18} class="mt-0.5 shrink-0 text-draculared" aria-hidden="true" />
                <div class="min-w-0 flex-1">
                    <div class="font-semibold">{labels.conflictTitle.replace('{chat}', currentChatSlot?.name || language.Chat)}</div>
                    <p class="mt-0.5 text-xs text-textcolor2">{conflictDesc}</p>
                </div>
            </div>
            <div class="flex flex-wrap gap-2">
                {#if syncConflict.kind !== 'retry-exhausted'}
                    <button type="button" disabled={conflictActionBusy} class="min-h-11 rounded-md bg-primary px-3 text-xs font-medium text-white hover:bg-primary/90 disabled:opacity-50"
                            onclick={() => void runConflictAction(repairChatSyncConflictInPlace)}>{labels.conflictAutoRepair}</button>
                {:else}
                    <button type="button" disabled={conflictActionBusy} class="min-h-11 rounded-md bg-primary px-3 text-xs font-medium text-white hover:bg-primary/90 disabled:opacity-50"
                            onclick={() => void runConflictAction(retryChatSyncConflict)}>{labels.conflictRetry}</button>
                {/if}
                <button type="button" disabled={conflictActionBusy} class="min-h-11 rounded-md border border-darkborderc px-3 text-xs font-medium text-textcolor hover:bg-selected disabled:opacity-50"
                        onclick={() => void runConflictAction(saveConflictCopyAndResync)}>{labels.conflictSaveCopy}</button>
                <button type="button" disabled={conflictActionBusy} class="min-h-11 rounded-md border border-darkborderc px-3 text-xs font-medium text-textcolor hover:bg-selected disabled:opacity-50"
                        onclick={() => void runConflictAction(exportConflictedChatBackup)}>{labels.conflictExportJson}</button>
            </div>
        </div>
    {/if}
{/snippet}

{#snippet siblingBanner(id: string)}
    {#if sibling}
        {@const { chatId, owner } = sibling}
        {@const target = { chaId: draftChaId, chatId }}
        {@const stopFailed = !!(owner as GenState).stopFailedAt}
        {@const stopping = !!(owner as GenState).stopRequestedAt && !stopFailed}
        <div id={id} class="mb-2 flex flex-wrap items-center gap-x-3 rounded-md border border-darkborderc bg-darkbg px-3 text-sm text-textcolor">
            <span class="min-w-0 flex-1">{labels.otherChatRunning.replace('{chat}', resolveChatTarget(target)?.chat.name || language.Chat)}</span>
            <button type="button" class="min-h-11 text-primary" onclick={() => showConversation(target)}>{labels.openChat}</button>
            <button type="button" class="min-h-11" disabled={stopping} onclick={() => { stopConversation(chatId, owner) }}>{stopFailed ? labels.retryStop : stopping ? labels.stopping : labels.stop}</button>
        </div>
    {/if}
{/snippet}

<div class="w-full h-full relative" style={customStyle}>
    
    {#if DBState.db.nodeOnlyScrollButtonType !== 'off' && currentChat.length > 0}
        <div
            class="absolute right-3 bottom-16 z-40 flex flex-col rounded-lg bg-bgcolor/70 backdrop-blur-sm border border-darkborderc border-opacity-30 shadow-lg overflow-hidden transition-opacity duration-300"
            class:opacity-0={!showScrollNav}
            class:pointer-events-none={!showScrollNav}
        >
            {#if DBState.db.nodeOnlyScrollButtonType === 'four'}
                <button
                    type="button"
                    aria-label={language.a11yScrollTop}
                    class="w-9 h-9 text-textcolor2 hover:text-textcolor hover:bg-darkbg/50 flex items-center justify-center transition-colors"
                    onclick={() => { bumpScrollNav(); scrollToLoadedTop() }}
                >
                    <ChevronsUpIcon size={18} />
                </button>
                <div class="border-t border-darkborderc border-opacity-30"></div>
            {/if}
            <button
                type="button"
                aria-label={language.a11yPrevMessage}
                class="w-9 h-9 text-textcolor2 hover:text-textcolor hover:bg-darkbg/50 flex items-center justify-center transition-colors"
                onclick={() => { bumpScrollNav(); navigateMessage('prev') }}
            >
                <ChevronUpIcon size={18} />
            </button>
            <div class="border-t border-darkborderc border-opacity-30"></div>
            <button
                type="button"
                aria-label={language.a11yNextMessage}
                class="w-9 h-9 text-textcolor2 hover:text-textcolor hover:bg-darkbg/50 flex items-center justify-center transition-colors"
                onclick={() => { bumpScrollNav(); navigateMessage('next') }}
            >
                <ChevronDownIcon size={18} />
            </button>
            {#if DBState.db.nodeOnlyScrollButtonType === 'four'}
                <div class="border-t border-darkborderc border-opacity-30"></div>
                <button
                    type="button"
                    aria-label={language.a11yScrollBottom}
                    class="w-9 h-9 text-textcolor2 hover:text-textcolor hover:bg-darkbg/50 flex items-center justify-center transition-colors"
                    onclick={() => { bumpScrollNav(); scrollToLoadedBottom() }}
                >
                    <ChevronsDownIcon size={18} />
                </button>
            {/if}
        </div>
    {/if}

    {#if showNewMessageButton}
        {#if (DBState.db.newMessageButtonStyle === 'bottom-center' || !DBState.db.newMessageButtonStyle)}
            <button class="absolute bottom-16 left-1/2 -translate-x-1/2 bg-primary text-white px-4 py-2 rounded-full shadow-lg z-50 flex items-center gap-2 hover:bg-primary/90 transition-colors" onclick={scrollToBottom}>
                <ArrowDown size={16} />
                <span>{language.newMessage}</span>
            </button>
        {/if}

        {#if DBState.db.newMessageButtonStyle === 'bottom-right'}
            <button class="absolute bottom-20 right-4 bg-primary text-white px-4 py-2 rounded-full shadow-lg z-50 flex items-center gap-2 hover:bg-primary/90 transition-colors" onclick={scrollToBottom}>
                <ArrowDown size={16} />
                <span>{language.newMessage}</span>
            </button>
        {/if}

        {#if DBState.db.newMessageButtonStyle === 'bottom-left'}
            <button class="absolute bottom-20 left-4 bg-primary text-white px-4 py-2 rounded-full shadow-lg z-50 flex items-center gap-2 hover:bg-primary/90 transition-colors" onclick={scrollToBottom}>
                <ArrowDown size={16} />
                <span>{language.newMessage}</span>
            </button>
        {/if}

        {#if DBState.db.newMessageButtonStyle === 'floating-circle'}
            <button type="button" class="absolute bottom-36 right-4 bg-primary text-white w-12 h-12 rounded-full shadow-lg z-50 flex items-center justify-center hover:bg-primary/90 transition-colors" onclick={scrollToBottom} title={language.newMessage} aria-label={language.newMessage}>
                <ArrowDown size={20} />
            </button>
        {/if}

        {#if DBState.db.newMessageButtonStyle === 'right-center'}
            <button class="absolute top-1/2 right-2 -translate-y-1/2 bg-primary text-white px-2 py-3 rounded-l-lg shadow-lg z-50 flex flex-col items-center gap-1 hover:bg-primary/90 transition-colors" onclick={scrollToBottom}>
                <ArrowDown size={14} />
                <span class="text-xs writing-mode-vertical">{language.newMessage}</span>
            </button>
        {/if}

        {#if DBState.db.newMessageButtonStyle === 'top-bar'}
            <button class="absolute top-2 left-1/2 -translate-x-1/2 bg-primary text-white px-6 py-1.5 rounded-full shadow-lg z-50 flex items-center gap-2 hover:bg-primary/90 transition-colors text-sm" onclick={scrollToBottom}>
                <ArrowDown size={14} />
                <span>{language.newMessage}</span>
            </button>
        {/if}
    {/if}
    {#if isScrollingToMessage}
        <div class="absolute inset-0 z-50 flex items-center justify-center bg-black/50 text-white text-xl font-bold backdrop-blur-sm">
            Loading...
        </div>
    {/if}
    {#if $selectedCharID < 0}
        {#if $PlaygroundStore === 0}
            <MainMenu />
        {:else}
            {#await loadPlaygroundMenu() then PlaygroundMenu}
                <PlaygroundMenu />
            {/await}
        {/if}
    {:else if $chatDeselected}
        <div class="h-full w-full flex items-center justify-center text-textcolor2">
            <span>{language.selectChatToView}</span>
        </div>
    {:else}
        <h1 bind:this={heading} class="sr-only" tabindex="-1" data-conversation-heading={draftChatId}>{currentCharacter.name} · {currentChatSlot?.name}</h1>
        {#snippet attachmentPreview(id: string, remove?: () => void)}
            <div class="relative">
                {#await getInlayAsset(id) then asset}
                    {#if asset?.type === 'image'}
                        <img src={asset.data} alt="Inlay" class="max-w-48 max-h-48 border border-darkborderc">
                    {:else if asset?.type === 'video'}
                        <video controls class="max-w-48 max-h-48 border border-darkborderc">
                            <source src={asset.data} type="video/mp4" />
                            <track kind="captions" />
                        </video>
                    {:else if asset?.type === 'audio'}
                        <audio controls class="max-w-48 max-h-24 border border-darkborderc">
                            <source src={asset.data} type="audio/mpeg" />
                        </audio>
                    {:else}
                        <div class="max-w-48 break-all">{asset?.name || id}</div>
                    {/if}
                {:catch}
                    <div class="max-w-48 break-all">{id}</div>
                {/await}
                {#if remove}
                    <button type="button" aria-label={language.a11yRemoveAttachment} class="absolute -right-1 -top-1 p-1 bg-darkbg text-textcolor rounded-md transition-colors hover:text-draculared focus:text-draculared" onclick={remove}>
                        <XIcon size={18} />
                    </button>
                {/if}
            </div>
        {/snippet}
        {#snippet composerCluster()}
            <div
                    class="{DBState.db.fixedChatTextarea ? 'sticky pt-2 pb-2 right-0 bottom-0 bg-bgcolor' : 'mt-2 mb-2'} w-full"
                    style="{DBState.db.fixedChatTextarea ? 'z-index:29;' : ''}"
            >
              <div class="mx-auto w-full {composerWidthClass} px-2">
                {#if !composerFullscreen}{@render conflictBanner()}{@render siblingBanner("sibling-generation")}{/if}
                {#if !composerFullscreen}
                    {#each draft.recovered as recovered (recovered.messageId)}
                        <details class="mb-2 rounded border border-borderc p-2 text-sm">
                            <summary class="cursor-pointer">{language.requestStatus.unsentDraft}</summary>
                            {#if recovered.m}<p class="mt-2 whitespace-pre-wrap break-words select-text">{recovered.m}</p>{/if}
                            {#if recovered.t}<p class="mt-2 whitespace-pre-wrap break-words select-text">{recovered.t}</p>{/if}
                            {#each recovered.files ?? [] as id (id)}{@render attachmentPreview(id)}{/each}
                            <div class="mt-2 flex gap-3">
                                <button type="button" class="underline disabled:opacity-50" disabled={draft.restoring} onclick={async () => {
                                    if (!await draft.restoreRecovered(recovered.messageId)) notifyError(language.errors.persistFailureTitle)
                                }}>{language.restore}</button>
                                <button type="button" class="underline disabled:opacity-50" disabled={draft.restoring} onclick={() => draft.dismissRecovered(recovered.messageId)}>{language.remove}</button>
                            </div>
                        </details>
                    {/each}
                {/if}
                <!-- "plugin-compat-items-stretch" is a compat hook (not a Tailwind class):
                     plugins that locate the composer via div[class*="items-stretch"] (e.g. gemini-cache-keeper)
                     relied on the pre-redesign container class. Keep it so they can still find/anchor their UI,
                     and it scopes the timer re-flow rules in <style> below. -->
                <div class="flex flex-wrap items-center gap-1 rounded-3xl border border-darkborderc bg-bgcolor px-2 py-1.5 transition-colors focus-within:border-textcolor plugin-compat-items-stretch">
                {#if DBState.db.characters[$selectedCharID]?.chaId !== '§playground'}
                    <ShDropdownMenu bind:open={openMenu}>
                        <ShDropdownMenuTrigger>
                            {#snippet child({ props })}
                                <button {...props}
                                        type="button"
                                        aria-label={language.menu}
                                        class="shrink-0 flex justify-center items-center w-9 h-9 rounded-full text-textcolor hover:bg-primary/20 transition-colors">
                                    <MenuIcon size={20} />
                                </button>
                            {/snippet}
                        </ShDropdownMenuTrigger>
                        <ShDropdownMenuContent side="top" align="start" class="min-w-48 max-h-[70vh] overflow-y-auto">
                            {#if DBState.db.characters[$selectedCharID].ttsMode === 'webspeech' || DBState.db.characters[$selectedCharID].ttsMode === 'elevenlab'}
                                <ShDropdownMenuItem onSelect={() => stopTTS()}>
                                    <MicOffIcon /><span>{language.ttsStop}</span>
                                </ShDropdownMenuItem>
                            {/if}
                            <ShDropdownMenuItem
                                disabled={currentCharGenerating || !!preparation || currentChat.length < 2 || currentChat.at(-1)?.role !== 'char'} aria-describedby={sibling ? "sibling-generation" : undefined} onSelect={() => sendContinue()}>
                                <StepForwardIcon /><span>{language.continueResponse}</span>
                            </ShDropdownMenuItem>
                            {#if DBState.db.showMenuChatList}
                                <ShDropdownMenuItem onSelect={() => { openChatList = true }}>
                                    <DatabaseIcon /><span>{language.chatList}</span>
                                </ShDropdownMenuItem>
                            {/if}
                            {#each additionalChatMenu as menu}
                                <ShDropdownMenuItem onSelect={() => { menu.callback() }}>
                                    <PluginDefinedIcon ico={menu} /><span>{menu.name}</span>
                                </ShDropdownMenuItem>
                            {/each}
                            {#if DBState.db.showMenuHypaMemoryModal && getActiveHypaV3Preset(DBState.db, DBState.db.characters[$selectedCharID], DBState.db.characters[$selectedCharID]?.chats?.[DBState.db.characters[$selectedCharID]?.chatPage])}
                                <ShDropdownMenuItem onSelect={() => { $hypaV3ModalOpen = true }}>
                                    <BrainIcon /><span>{language.hypaMemoryV3Modal}</span>
                                </ShDropdownMenuItem>
                            {/if}
                            {#if DBState.db.translator !== ''}
                                <ShDropdownMenuItem class={DBState.db.useAutoTranslateInput ? 'text-green-500' : ''} onSelect={() => { DBState.db.useAutoTranslateInput = !DBState.db.useAutoTranslateInput }}>
                                    <GlobeIcon /><span>{language.autoTranslateInput}</span>
                                </ShDropdownMenuItem>
                            {/if}
                            <ShDropdownMenuItem onSelect={() => { screenShot() }}>
                                <CameraIcon /><span>{language.screenshot}</span>
                            </ShDropdownMenuItem>
                            <ShDropdownMenuItem onSelect={async () => {
                                await attachFile(draft, draft.text)
                            }}>
                                <ImagePlusIcon /><span>{language.postFile}</span>
                            </ShDropdownMenuItem>
                            <ShDropdownMenuItem class={DBState.db.useAutoSuggestions ? 'text-green-500' : ''} onSelect={() => { DBState.db.useAutoSuggestions = !DBState.db.useAutoSuggestions }}>
                                <ReplyIcon /><span>{language.autoSuggest}</span>
                            </ShDropdownMenuItem>
                            <ShDropdownMenuItem onSelect={() => {
                                DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage].modules ??= []
                                openModuleList = true
                            }}>
                                <PackageIcon /><span>{language.modules}</span>
                            </ShDropdownMenuItem>
                            {#if DBState.db.sideMenuRerollButton}
                                <ShDropdownMenuItem disabled={currentCharGenerating || !!preparation} aria-describedby={sibling ? "sibling-generation" : undefined} onSelect={() => { reroll() }}>
                                    <RefreshCcwIcon /><span>{language.reroll}</span>
                                </ShDropdownMenuItem>
                            {/if}
                            <ShDropdownMenuItem onSelect={() => { quickMenu() }}>
                                <ZapIcon /><span>{language.hotkeyDesc.quickMenu}</span>
                            </ShDropdownMenuItem>
                        </ShDropdownMenuContent>
                    </ShDropdownMenu>
                {:else}
                    <button type="button"
                         aria-label={language.add}
                         onclick={(e) => {
                        if (mutationBlocked({ chaId: draftChaId, chatId: draftChatId })) return
                        DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage].message.push({
                            role: 'char',
                            data: ''
                        })
                        DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage] = DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage]
                    }}
                         class="shrink-0 flex justify-center items-center w-9 h-9 rounded-full bg-transparent border-0 p-0 text-textcolor hover:bg-primary/20 transition-colors cursor-pointer"
                    >
                        <Plus size={20} />
                    </button>
                {/if}

                {#if DBState.db.useChatSticker}
                    <button type="button"
                         aria-label={language.a11yStickers}
                         onclick={()=>{toggleStickers = !toggleStickers}}
                         class={"shrink-0 flex justify-center items-center w-9 h-9 rounded-full bg-transparent border-0 p-0 hover:bg-primary/20 transition-colors cursor-pointer "+(toggleStickers ? 'text-green-500':'text-textcolor')}>
                        <Laugh size={20}/>
                    </button>
                {/if}

                <textarea class="text-input-area outline-hidden text-textcolor px-2 py-1.5 min-w-0 bg-transparent input-text text-base resize-none overflow-x-hidden max-w-full"
                          class:flex-1={!multiline}
                          class:basis-full={multiline}
                          class:order-first={multiline}
                          class:overflow-y-auto={inputOverflow}
                          class:overflow-y-hidden={!inputOverflow}
                          placeholder={willResend ? language.resendLastMessage : language.enterMessageToPersona(activePersonaName)}
                          bind:value={() => draft.text, editMainInput}
                          bind:this={inputEle}
                          onkeydown={(e) => {
                        if(e.key.toLocaleLowerCase() === "enter" && !e.isComposing){
                            if(shouldSendOnEnter(e)){
                                send()
                                e.preventDefault()
                            }
                        }
                        if(e.key.toLocaleLowerCase() === "m" && (e.ctrlKey)){
                            reroll()
                            e.preventDefault()
                        }
                    }}
                          onpaste={(e) => {
                        const items = e.clipboardData?.items
                        if(!items){
                            return
                        }
                        let canceled = false

                        for(const item of items){
                            if(item.kind === 'file' && item.type.startsWith('image')){
                                if(!canceled){
                                    e.preventDefault()
                                    canceled = true
                                }
                                const file = item.getAsFile()
                                if(file){
                                    const origin = draft
                                    const done = origin.retain()
                                    void file.arrayBuffer().then(data => postInlayAsset({ name: file.name, data: new Uint8Array(data) }, origin))
                                        .then(id => { if (id && resolveChatTarget(origin)) origin.addFile(id) })
                                        .catch(alertError).finally(done)
                                }
                            }
                        }
                    }}
                          oninput={() => queueMicrotask(() => updateInputTranslation(false))}
                          onblur={persistDraftNow}
                          style:height={inputHeight}
                ></textarea>

                <button
                        type="button"
                        onclick={() => composerFullscreen = true}
                        aria-label={language.chatInputExpandTitle}
                        class="composer-expand-btn order-1 shrink-0 flex justify-center items-center w-9 h-9 rounded-full text-textcolor hover:bg-primary/20 transition-colors"
                        class:ml-auto={multiline}
                >
                    <Maximize2 size={18} />
                </button>

                {#if currentChatGenerating || preparation?.chatId === draftChatId}
                    {@const currentStopFailed = !!currentChatOwner?.stopFailedAt}
                    {@const currentStopping = !!currentChatOwner?.stopRequestedAt && !currentStopFailed}
                    <button
                            type="button"
                            disabled={currentStopping}
                            aria-label={currentStopFailed ? labels.retryStop : currentStopping ? labels.stopping : labels.stop}
                            title={currentStopFailed ? labels.retryStop : currentStopping ? labels.stopping : labels.stop}
                            class="order-2 shrink-0 flex justify-center items-center w-9 h-9 rounded-full text-textcolor hover:bg-primary/20 transition-colors"
                            class:opacity-50={currentStopping}
                            onclick={abortChat}
                    >
                        <div class="loadmove chat-process-stage-{currentChatStage}"></div>
                    </button>
                {:else}
                    <button
                            type="button"
                            disabled={!!sibling || inputTranslationBlocked}
                            class:opacity-50={!!sibling || inputTranslationBlocked}
                            aria-describedby={inputTranslationBlocked ? "input-translation-status" : sibling ? "sibling-generation" : undefined}
                            onclick={send}
                            aria-label={willResend ? language.reroll : language.send}
                            class="order-2 shrink-0 flex justify-center items-center w-9 h-9 rounded-full bg-primary text-white hover:bg-primary/80 transition-colors button-icon-send"
                    >
                        {#if willResend}
                            <RefreshCcwIcon size={18} />
                        {:else}
                            <Send size={18} />
                        {/if}
                    </button>
                {/if}
                </div>
              </div>
            </div>
            {#if DBState.db.useAutoTranslateInput && DBState.db.translator !== '' && DBState.db.characters[$selectedCharID]?.chaId !== '§playground'}
                <div class="flex items-center mt-2 mb-2">
                    <label for='messageInputTranslate' class="text-textcolor ml-4">
                        <LanguagesIcon />
                    </label>
                    <textarea id = 'messageInputTranslate' class="text-textcolor rounded-md p-2 min-w-0 bg-transparent input-text text-xl grow ml-4 mr-2 border-darkbutton resize-none focus:bg-selected overflow-y-hidden overflow-x-hidden max-w-full"
                              bind:value={() => draft.translation, v => draft.setTranslationInput(v)}
                              bind:this={inputTranslateEle}
                              onkeydown={(e) => {
                            if(e.key.toLocaleLowerCase() === "enter" && !e.isComposing){
                                if(shouldSendOnEnter(e)){
                                    send()
                                    e.preventDefault()
                                }
                            }
                            if(e.key.toLocaleLowerCase() === "m" && (e.ctrlKey)){
                                reroll()
                                e.preventDefault()
                            }
                        }}
                              oninput={() => queueMicrotask(() => updateInputTranslation(true))}
                              placeholder={language.enterMessageToTranslate}
                              style:height={inputTranslateHeight}
                    ></textarea>
                </div>
            {/if}
            {#if inputTranslationBlocked}
                <div class="mx-4">{@render inputTranslationStatus("input-translation-status")}</div>
            {/if}

            {#if draft.files.length > 0}
                <div class="flex items-center ml-4 flex-wrap p-2 m-2 border-darkborderc border rounded-md">
                    {#each draft.files as attachment, i (attachment.id)}
                        {@render attachmentPreview(attachment.id, () => {
                            draft.removeFileAt(i)
                            updateInputSizeAll()
                        })}
                    {/each}
                </div>

            {/if}

            {#if toggleStickers}
                <div class="ml-4 flex flex-wrap">
                    <AssetInput currentCharacter={currentCharacter} onSelect={(additionalAsset)=>{
                        let fileType = 'img'
                        if(additionalAsset.length > 2 && additionalAsset[2]) {
                            const fileExtension = additionalAsset[2]
                            if(fileExtension === 'mp4' || fileExtension === 'webm')
                                fileType = 'video'
                            else if(fileExtension === 'mp3' || fileExtension === 'wav')
                                fileType = 'audio'
                        }
                        draft.appendMainInput(`<span class='notranslate' translate='no'>{{${fileType}::${additionalAsset[0]}}}</span> *${additionalAsset[0]} added*`)
                        updateInputSizeAll()
                    }}/>
                </div>
            {/if}

            {#if DBState.db.useAutoSuggestions}
                <Suggestion
                    send={(msg) => sendMain(false, msg)}
                    insert={(msg) => draft.appendMainInput(msg, '\n\n')}
                />
            {/if}
        {/snippet}

        <!-- overscroll-y-contain: without it, repeated overscroll at the chat's end chains the
             gesture to the viewport; mobile Chrome then collapses its URL bar, the visual viewport
             resizes, and the sticky composer inside this col-reverse scroller gets misanchored
             (bar floats up with a gap below). PWA/standalone has no URL bar, hence unaffected. -->
        <div class="h-full w-full flex flex-col-reverse overflow-y-auto overscroll-y-contain relative default-chat-screen"
            class:nodeonly-standard={DBState.db.theme === ''}
            class:no-chat-width-wide={DBState.db.theme === '' && DBState.db.nodeOnlyStandardChatWidth === 'wide'}
            class:no-chat-width-full={DBState.db.theme === '' && DBState.db.nodeOnlyStandardChatWidth === 'full'}
            onscroll={(e) => {
            if (DBState.db.nodeOnlyScrollButtonType !== 'off') {
                bumpScrollNav()
            }
            //@ts-expect-error scrollHeight/clientHeight/scrollTop don't exist on EventTarget, but target is HTMLElement here
            const scrolled = (e.target.scrollHeight - e.target.clientHeight + e.target.scrollTop)
            if(scrolled < 100 && currentChat.length > loadPages){
                loadPages += getAdditionalChatLoadPages(DBState.db)
            }
            const chatTarget = e.target as HTMLElement;
            const chatsContainer = (DBState.db.fixedChatTextarea && chatTarget.children[1]) ? chatTarget.children[1] : chatTarget.children[0];
            const lastEl = chatsContainer?.firstElementChild;
            const isAtBottom = lastEl ? lastEl.getBoundingClientRect().top <= chatTarget.getBoundingClientRect().bottom + 100 : true;
            if(isAtBottom){
                showNewMessageButton = false;
            }
        }}>
            {@render composerCluster()}

            {#if chatPanelStore.length > 0}
                <div class="mx-4 my-2 flex flex-col gap-2">
                    {#each chatPanelStore as panel (panel.id)}
                        <section class={`rounded-md border border-darkborderc bg-darkbg/80 p-3 text-textcolor ${panel.className ?? ''}`} data-plugin-chat-panel={panel.id}>
                            {@html panel.html}
                        </section>
                    {/each}
                </div>
            {/if}

            {#if !currentChatReady}
                {@const loadFailure = $chatLoadFailures.get(`${currentCharacter?.chaId}/${currentChatSlot?.id}`)}
                {#if loadFailure}
                    <div role="alert" class="w-full flex flex-col items-center gap-2 text-textcolor2 mb-12 px-4 text-center">
                        <span>{loadFailure === 'missing' ? language.errors.chatBodyMissing : language.errors.chatLoadFailed}</span>
                        <Button size="sm" onclick={() => { void retryChatLoad() }}>
                            {language.errors.chatLoadRetry}
                        </Button>
                    </div>
                {:else}
                    <div class="w-full flex justify-center text-textcolor2 italic mb-12">
                        {language.loadingChatData}
                    </div>
                {/if}
            {:else}

            {#if chatFoldedStateMessageIndex.index !== -1}
                <button class="w-full flex justify-center max-w-full p-4">
                    <Button className="max-w-xl w-full" onclick={() => {
                        loadPages += chatFoldedStateMessageIndex.index + 1
                        chatFoldedState.data = null
                    }}>
                        {language.loadMore}
                    </Button>
                </button>
            {/if}
            
            {#key JSON.stringify([draftChaId, draftChatId])}
            <Chats
                bind:this={chatsInstance}
                messages={currentChat}
                loadPages={loadPages}
                onReroll={reroll}
                onNextSwipe={() => moveSwipe(1)}
                onDeleteSwipe={deleteSwipe}
                unReroll={() => moveSwipe(-1)}
                currentCharacter={currentCharacter}
                currentUsername={currentUsername}
                userIcon={userIcon}
                userIconPortrait={userIconPortrait}
                bind:hasNewUnreadMessage={showNewMessageButton}
            />

            {/key}
            {#if currentChat.length <= loadPages}
                {#key JSON.stringify([draftChaId, draftChatId, currentChatFmIndex])}
                <Chat
                    character={createSimpleCharacter(DBState.db.characters[$selectedCharID])}
                    name={DBState.db.characters[$selectedCharID].name}
                    message={currentChatFmIndex === -1 ? DBState.db.characters[$selectedCharID].firstMessage :
                        DBState.db.characters[$selectedCharID].alternateGreetings[currentChatFmIndex]}
                    role='char'
                    img={getCharImage(DBState.db.characters[$selectedCharID].image, 'css')}
                    room={{ chaId: draftChaId, chatId: draftChatId }}
                    idx={-1}
                    totalLength={currentChat.length}
                    altGreeting={DBState.db.characters[$selectedCharID].alternateGreetings.length > 0}
                    disabled={DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage].firstMessageDisabled === true}
                    largePortrait={DBState.db.characters[$selectedCharID].largePortrait}
                    firstMessage={true}
                    onReroll={() => {
                        const cha = DBState.db.characters[$selectedCharID]
                        const chat = DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage]
                        if (chat._placeholder) return
                        const cur = Number.isFinite(chat.fmIndex as number) ? (chat.fmIndex as number) : -1
                        chat.fmIndex = (cur >= cha.alternateGreetings.length - 1) ? -1 : cur + 1
                        DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage] = chat
                    }}
                    unReroll={() => {
                        const cha = DBState.db.characters[$selectedCharID]
                        const chat = DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage]
                        if (chat._placeholder) return
                        const cur = Number.isFinite(chat.fmIndex as number) ? (chat.fmIndex as number) : -1
                        chat.fmIndex = (cur === -1) ? cha.alternateGreetings.length - 1 : cur - 1
                        DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage] = chat
                    }}
                    isLastMemory={false}
                    currentPage={(Number.isFinite(DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage].fmIndex as number) ? (DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage].fmIndex as number) : -1) + 2}
                    totalPages={DBState.db.characters[$selectedCharID].alternateGreetings.length + 1}

                />
                {/key}
                {#if (aiLawApplies() && DBState.db.characters[$selectedCharID].chats[DBState.db.characters[$selectedCharID].chatPage].message.length === 0)}
                    <div class="ml-auto mr-auto mt-4 text-textcolor2 italic max-w-2/3 wrap-break-word text-center">
                        {language.aiGenerationWarning}
                    </div>
                {/if}
                {#if !DBState.db.characters[$selectedCharID].removedQuotes && DBState.db.characters[$selectedCharID].creatorNotes.length >= 2}
                    <CreatorQuote quote={DBState.db.characters[$selectedCharID].creatorNotes} onRemove={() => {
                        const cha = DBState.db.characters[$selectedCharID]
                        cha.removedQuotes = true
                        DBState.db.characters[$selectedCharID] = cha
                    }} />
                {/if}
            {/if}

            {/if}

        </div>

    {/if}
</div>

{#if additionalFloatingActionButtons.length > 0}
    <div class="fixed top-4 right-4 flex flex-col gap-3 z-50">
        {#each additionalFloatingActionButtons as button}
            <button class="bg-primary text-white px-4 py-2 rounded-full shadow-lg flex items-center gap-2 hover:bg-primary/90 transition-colors" onclick={() => {
                button.callback()
            }}>
                <PluginDefinedIcon ico={button} />
            </button>
        {/each}
    </div>
{/if}

{#if composerFullscreen}
    <div
        role="dialog"
        aria-modal="true"
        aria-label={language.chatInputExpandTitle}
        tabindex="-1"
        onkeydown={(e) => {
            if (e.key === 'Escape') {
                e.preventDefault()
                e.stopPropagation()
                void exitFullscreen()
            }
        }}
        class="fixed inset-0 z-50 bg-bgcolor flex flex-col p-4"
    >
        <div class="mx-auto w-full max-w-3xl flex flex-col flex-1 min-h-0">
            <div class="flex items-center justify-between mb-2">
                <span class="text-textcolor text-sm">{language.chatInputExpandTitle}</span>
                <button type="button" onclick={exitFullscreen} aria-label={language.a11yMinimizeComposer}
                        class="shrink-0 flex justify-center items-center w-9 h-9 rounded-full text-textcolor hover:bg-primary/20 transition-colors">
                    <Minimize2 size={18} />
                </button>
            </div>
            <textarea
                    bind:value={() => draft.text, editMainInput}
                    bind:this={fullscreenEle}
                    onblur={persistDraftNow}
                    placeholder={language.enterMessageToPersona(activePersonaName)}
                    class="flex-1 min-h-0 w-full resize-none rounded-md border border-darkborderc bg-transparent p-3 text-textcolor text-base outline-hidden overflow-y-auto focus:border-textcolor transition-colors"
            ></textarea>
            {@render conflictBanner()}
            {@render siblingBanner("fullscreen-sibling-generation")}
            {@render inputTranslationStatus("fullscreen-input-translation-status")}
            <div class="flex justify-end mt-3">
                {#if currentChatGenerating || preparation?.chatId === draftChatId}
                    {@const fsStopFailed = !!currentChatOwner?.stopFailedAt}
                    {@const fsStopping = !!currentChatOwner?.stopRequestedAt && !fsStopFailed}
                    <button
                        type="button"
                        disabled={fsStopping}
                        class:opacity-50={fsStopping}
                        onclick={abortChat}
                        aria-label={fsStopFailed ? labels.retryStop : fsStopping ? labels.stopping : labels.stop}
                        class="flex items-center gap-2 px-4 h-10 rounded-full border border-darkborderc bg-darkbg text-textcolor hover:bg-selected transition-colors"
                    >
                        <div class="loadmove chat-process-stage-{currentChatStage}"></div>
                        <span>{fsStopFailed ? labels.retryStop : fsStopping ? labels.stopping : labels.stop}</span>
                    </button>
                {:else}
                    <button type="button" disabled={!!sibling || inputTranslationBlocked}
                            class:opacity-50={!!sibling || inputTranslationBlocked}
                            aria-describedby={inputTranslationBlocked ? "fullscreen-input-translation-status" : sibling ? "fullscreen-sibling-generation" : undefined}
                            onclick={sendFullscreen} aria-label={willResend ? language.reroll : language.send}
                            class="flex items-center gap-1 px-4 h-10 rounded-full bg-primary text-white hover:bg-primary/80 transition-colors">
                        {#if willResend}
                            <RefreshCcwIcon size={18} />
                        {:else}
                            <Send size={18} />
                        {/if}
                        <span>{language.send}</span>
                    </button>
                {/if}
            </div>
        </div>
    </div>
{/if}
<style>

    .chat-process-stage-1{
        border-top: 0.4rem solid #60a5fa;
        border-left: 0.4rem solid #60a5fa;
    }

    .chat-process-stage-2{
        border-top: 0.4rem solid #db2777;
        border-left: 0.4rem solid #db2777;
    }

    .chat-process-stage-3{
        border-top: 0.4rem solid #34d399;
        border-left: 0.4rem solid #34d399;
    }

    .chat-process-stage-4{
        border-top: 0.4rem solid #8b5cf6;
        border-left: 0.4rem solid #8b5cf6;
    }


    @keyframes spin {

        0% { transform: rotate(0deg); }
        100% { transform: rotate(360deg); }
    }

    /* gemini-cache-keeper compat: the plugin injects #gck-cache-timer into the composer
       (found via the .plugin-compat-items-stretch hook) and absolutely positions it over
       the send button — which now overlaps the expand button and floats at the composer's
       vertical center. Re-flow it as an in-line flex item: order:0 (default, appended last)
       places it just left of the expand button (order-1) and send button (order-2). */
    :global(.plugin-compat-items-stretch #gck-cache-timer) {
        position: relative !important;  /* stay a positioned ancestor so the popup still anchors to it */
        inset: auto !important;         /* clear the plugin's top/right offsets */
        transform: none !important;     /* clear translateY(-50%) */
        margin-left: auto;              /* right-align the trailing cluster when the composer wraps (multiline) */
    }
    /* when the timer is present it owns the auto margin, so drop the expand button's own
       ml-auto to avoid a double gap splitting the timer away from the buttons */
    :global(.plugin-compat-items-stretch:has(#gck-cache-timer) .composer-expand-btn) {
        margin-left: 0;
    }
</style>
