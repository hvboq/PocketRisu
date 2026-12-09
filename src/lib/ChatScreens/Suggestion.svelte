<script lang="ts">
	import { requestChatData } from "src/ts/process/request/request";
    import { classicModelIdFor, resolveChatModelBinding } from "src/ts/process/request/modelPresetBinding";
    import { modelPresetCacheKey } from "src/ts/preset/adapter/wireInvariants";
    import { type OpenAIChat } from "../../ts/process/index.svelte";
    import { generationStates } from "../../ts/process/generationState";
    import { type character, type Chat } from "../../ts/storage/database.svelte";
	import { DBState } from 'src/ts/stores.svelte';
    import { selectedCharID } from "../../ts/stores.svelte";
    import { translate } from "src/ts/translator/translator";
    import { ClipboardPasteIcon, LanguagesIcon, RefreshCcwIcon } from "@lucide/svelte";
    import { alertConfirm } from "src/ts/alert";
    import { language } from "src/lang";
    import { getSuggestionHistory, getUserName, parseSuggestionList, replacePlaceholders } from "../../ts/util";
    import { hash64 } from 'src/ts/storage/chatFingerprint'
    import { untrack } from 'svelte'
    import { v4 } from 'uuid'
    import { resolveChatTarget, saveSendTargetIfHidden } from 'src/ts/process/sendTarget'
    import { ParseMarkdown } from "src/ts/parser/parser.svelte";
    import {defaultAutoSuggestPrompt} from "../../ts/storage/defaultPrompts.js";

    interface Props {
        send: (message: string) => Promise<void>;
        insert: (message: string) => void;
    }

    let { send, insert }: Props = $props();
    type SuggestionChat = Chat & { suggestReplyId?: string, suggestGenerationId?: string, suggestContextKey?: string }
    const currentChar = $derived(DBState.db.characters[$selectedCharID])
    const targetChat = $derived(currentChar?.chats[currentChar.chatPage] as SuggestionChat | undefined)
    const currentChatGenerating = $derived($generationStates.has(targetChat?.id))
    const reply = $derived(getSuggestionHistory(targetChat?.message, 1)[0])
    const replyId = $derived(reply?.role === 'char' ? reply.chatId : undefined)
    const generationId = $derived(reply?.generationInfo?.generationId)
    const suggestionPrompt = $derived(currentChar && targetChat && replyId && !targetChat._placeholder && !currentChatGenerating
        ? buildSuggestionPrompt(currentChar, targetChat) : undefined)
    const contextKey = $derived(suggestionPrompt?.key)
    const suggestMessages = $derived(contextKey && targetChat?.suggestContextKey === contextKey &&
        targetChat.suggestReplyId === replyId && targetChat.suggestGenerationId === generationId && Array.isArray(targetChat.suggestMessages)
        ? targetChat.suggestMessages.filter(option => typeof option === 'string' && option.trim()) : undefined)
    let suggestMessagesTranslated: string[] = $state([])
    let toggleTranslate = $state(DBState.db.autoTranslate)
    let progress = $state(false)
    let requestStatus = $state<'failed' | 'empty' | null>(null)
    let refresh = $state.raw<{ chat: SuggestionChat; id: string; leg?: string; key: string }>()
    let handledRefresh: typeof refresh

    function buildSuggestionPrompt(currentChar: character, targetChat: Chat) {
        const db = DBState.db
        const binding = resolveChatModelBinding(targetChat, 'submodel', undefined, db)
        const classicModel = binding.kind === 'classic' ? classicModelIdFor(binding, 'submodel', db) : undefined
        const modelKey = binding.kind === 'modelPreset' ? modelPresetCacheKey(binding.preset) : classicModel
        const lastMessages = getSuggestionHistory(targetChat.message)
        const system: OpenAIChat = {
            role: 'system',
            content: replacePlaceholders(db.autoSuggestPrompt || defaultAutoSuggestPrompt, currentChar.name, currentChar, targetChat),
        }
        const local = classicModel === 'textgen_webui' || classicModel === 'mancer' || classicModel?.startsWith('local_')
        const userName = getUserName(targetChat)
        const turns: OpenAIChat[] = local
            ? lastMessages.map(m => ({ role: m.role === 'user' ? 'user' : 'assistant', content: m.data }))
            : [{ role: 'user', content: lastMessages.map(m => (m.role === 'char' ? currentChar.name : userName) + ':' + m.data).join(',') }]
        const messages = [system, ...turns]
        return { messages, local, key: hash64(JSON.stringify([modelKey, messages])) }
    }

    function suggestionText(message: string) {
        return suggestionPrompt?.local && DBState.db.autoSuggestClean
            ? message.replace(/ +\(.+?\) *$| - [^"'*]*?$/, '')
            : message
    }

    async function requestAutoSuggestions(
        currentChar: character, requestedChat: SuggestionChat, id: string, leg: string | undefined,
        prompt: ReturnType<typeof buildSuggestionPrompt>, reqAbort: AbortController,
    ) {
        const target = { chaId: currentChar.chaId, chatId: requestedChat.id }
        const response = await requestChatData({
            formated: prompt.messages,
            bias: {},
            currentChar,
            currentChat: requestedChat,
            useStreaming: false,
            noMultiGen: true,
        }, 'submodel', reqAbort.signal).catch(error => {
            if (!reqAbort.signal.aborted) console.error(error)
            return undefined
        })
        if (reqAbort.signal.aborted) return

        const live = resolveChatTarget(target)
        if (!live || live.chat._placeholder) return
        const tail = getSuggestionHistory(live.chat.message, 1)[0]
        if (tail?.chatId !== id || tail.generationInfo?.generationId !== leg ||
            buildSuggestionPrompt(live.char, live.chat).key !== prompt.key) return

        if (response?.type !== 'success') {
            if (live.chat === targetChat) requestStatus = 'failed'
            return
        }

        const options = parseSuggestionList(response.result)
        if (!options.length && live.chat === targetChat && suggestMessages?.length) {
            requestStatus = 'empty'
            return
        }

        const chat = live.chat as SuggestionChat
        chat.suggestMessages = options
        chat.suggestReplyId = id
        chat.suggestGenerationId = leg
        chat.suggestContextKey = prompt.key
        saveSendTargetIfHidden(target)
    }

    $effect(() => {
        const char = currentChar, chat = targetChat, id = replyId, leg = generationId, key = contextKey
        const requested = refresh
        const reroll = requested && requested !== handledRefresh && requested.chat === chat &&
            requested.id === id && requested.leg === leg && requested.key === key
        handledRefresh = requested
        progress = false
        requestStatus = null
        if (!char || !chat || chat._placeholder || currentChatGenerating || reply?.role !== 'char') return
        if (!id) { reply.chatId = v4(); return }
        const prompt = untrack(() => suggestionPrompt)
        if (!key || !prompt || (suggestMessages && !reroll)) return
        const controller = new AbortController()
        progress = true
        void untrack(() => requestAutoSuggestions(char, chat, id, leg, prompt, controller)).catch(console.error).finally(() => {
            if (!controller.signal.aborted) progress = false
        })
        return () => controller.abort()
    })

    $effect(() => {
        const messages = suggestMessages, char = currentChar, chat = targetChat
        suggestMessagesTranslated = []
        if (!toggleTranslate || !DBState.db.translator || !messages?.length) return
        const controller = new AbortController()
        const { signal } = controller
        const source = [...messages]
        void (async () => {
            for (const [i, msg] of source.entries()) {
                const result = await translate(msg, false, { char, chat, signal })
                if (signal.aborted || suggestMessages !== messages || targetChat !== chat) return
                suggestMessagesTranslated[i] = result
            }
        })().catch(error => {
            if (!signal.aborted) console.error(error)
        })
        return () => controller.abort()
    })
</script>

<div class="ml-4 flex flex-wrap">
    {#if progress}
        <div class="flex bg-textcolor2 p-2 rounded-lg items-center">
            <div class="loadmove mx-2"></div>
            <div>{language.creatingSuggestions}</div>
        </div>        
    {:else if !currentChatGenerating}
        {#if DBState.db.translator !== ''}
            <div class="flex mr-2 mb-2">
                <button class={"bg-textcolor2 hover:bg-darkbutton font-bold py-2 px-4 rounded-sm " + (toggleTranslate ? 'text-green-500' : 'text-textcolor')}
                    aria-label={language.translateAutoSuggestions}
                    aria-pressed={toggleTranslate}
                    onclick={() => {
                        toggleTranslate = !toggleTranslate
                    }}
                >
                    <LanguagesIcon/>
                </button>
            </div>    
        {/if}
        

        <div class="flex mr-2 mb-2">
            <button class="bg-textcolor2 hover:bg-darkbutton font-bold py-2 px-4 rounded-sm text-textcolor"
                aria-label={language.askReRollAutoSuggestions}
                onclick={() => {
                    const origin = targetChat, id = replyId, leg = generationId, key = contextKey
                    alertConfirm(language.askReRollAutoSuggestions).then((result) => {
                        if(result && origin && id && key && targetChat === origin && id === replyId && leg === generationId && key === contextKey && !currentChatGenerating) {
                            refresh = { chat: origin, id, leg, key }
                        }
                    })
                }}
            >
                <RefreshCcwIcon/>
            </button>
        </div>
        {#if requestStatus || suggestMessages?.length === 0}
            <span class="self-center px-2 text-sm text-textcolor2" role="status">
                {requestStatus === 'failed' ? language.autoSuggestionsFailed : language.noAutoSuggestions}
            </span>
        {/if}
        {#each suggestMessages??[] as suggest, i}
            <div class="flex mr-2 mb-2">
                <button class="bg-textcolor2 hover:bg-darkbutton text-textcolor font-bold py-2 px-4 rounded-sm" onclick={() => send(suggestionText(suggest))}>
                {#await ParseMarkdown((DBState.db.translator !== '' && toggleTranslate && suggestMessagesTranslated && suggestMessagesTranslated.length > 0) ? suggestMessagesTranslated[i]??suggest : suggest) then md}
                    {@html md}
                {/await}
                </button>
                <button
                    class="bg-textcolor2 hover:bg-darkbutton text-textcolor font-bold py-2 px-4 rounded-sm ml-1"
                    aria-label={language.insertSuggestionIntoDraft}
                    onclick={() => insert(suggestionText(suggest))}
                >
                    <ClipboardPasteIcon/>
                </button>
            </div>
        {/each}
        
    {/if}
</div>

<style>
    
    .loadmove {
        animation: spin 1s linear infinite;
        border-radius: 50%;
        border: 0.4rem solid rgba(0,0,0,0);
        width: 1rem;
        height: 1rem;
        border-top: 0.4rem solid var(--risu-theme-textcolor);
        border-left: 0.4rem solid var(--risu-theme-textcolor);
    }

    @keyframes spin {
        0% { transform: rotate(0deg); }
        100% { transform: rotate(360deg); }
    }
</style>

