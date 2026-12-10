<script lang="ts">
	import { requestChatData } from "src/ts/process/request/request";
    import { type OpenAIChat } from "../../ts/process/index.svelte";
    import { chatGenKey, generationStates } from "../../ts/process/generationState";
    import { resolveSendTarget } from "../../ts/process/sendContext";
    import { type character, type Message } from "../../ts/storage/database.svelte";
	import { DBState } from 'src/ts/stores.svelte';
    import { selectedCharID } from "../../ts/stores.svelte";
    import { translate } from "src/ts/translator/translator";
    import { CopyIcon, LanguagesIcon, RefreshCcwIcon } from "@lucide/svelte";
    import { alertConfirm } from "src/ts/alert";
    import { language } from "src/lang";
    import { getUserName, replacePlaceholders } from "../../ts/util";
    import { onDestroy } from 'svelte';
    import { ParseMarkdown } from "src/ts/parser/parser.svelte";
    import {defaultAutoSuggestPrompt} from "../../ts/storage/defaultPrompts.js";

    interface Props {
        send: () => any;
        messageInput: (string:string) => any;
    }

    let { send, messageInput }: Props = $props();
    let suggestMessages:string[] = $state(DBState.db.characters[$selectedCharID]?.chats[DBState.db.characters[$selectedCharID].chatPage]?.suggestMessages)
    let suggestMessagesTranslated:string[] = $state()
    let toggleTranslate:boolean = $state(DBState.db.autoTranslate)
    let progress:boolean = $state();
    let progressChatPage=-1;
    let abortController:AbortController;
    let chatPage:number = $state()

    let currentCharObj = $derived($selectedCharID > -1 ? DBState.db.characters[$selectedCharID] : undefined)
    let currentChatObj = $derived(currentCharObj?.chats?.[currentCharObj.chatPage])
    let currentChatGenerating = $derived(!!currentChatObj && $generationStates.has(chatGenKey(currentChatObj.id)))

    const updateSuggestions = () => {
        if($selectedCharID > -1 && !currentChatGenerating) {
            if(progressChatPage > 0 && progressChatPage != chatPage){
                progress=false
                abortController?.abort()
            }
            let currentChar = DBState.db.characters[$selectedCharID];
            suggestMessages = currentChar?.chats?.[currentChar.chatPage]?.suggestMessages
        }
    }

    const generateSuggestions = () => {
        if($selectedCharID < 0 || currentChatGenerating || (suggestMessages && suggestMessages.length > 0) || progress){
            return
        }
        let currentChar:character = DBState.db.characters[$selectedCharID];
        const targetChat = currentChar?.chats?.[currentChar.chatPage];
        if(!currentChar || !targetChat){
            return
        }
        let messages:Message[] = [...targetChat.message];
        let lastMessages:Message[] = messages.slice(Math.max(messages.length - 10, 0));
        if(lastMessages.length === 0)
            return
        const prompt = DBState.db.autoSuggestPrompt && DBState.db.autoSuggestPrompt.length > 0 ? DBState.db.autoSuggestPrompt : defaultAutoSuggestPrompt
        let promptbody:OpenAIChat[] = [
        {
            role:'system',
            content: replacePlaceholders(prompt, currentChar.name)
        }
        ,{
            role: 'user', 
            content: lastMessages.map(b=>(b.role==='char'? currentChar.name : getUserName())+":"+b.data).reduce((a,b)=>a+','+b)
        }
        ]

        if(DBState.db.subModel === "textgen_webui" || DBState.db.subModel === 'mancer' || DBState.db.subModel.startsWith('local_')){
            promptbody = [
                {
                    role: 'system',
                    content: replacePlaceholders(DBState.db.autoSuggestPrompt, currentChar.name)
                },
                ...lastMessages.map(({ role, data }) => ({
                    role: role === "user" ? "user" as const : "assistant" as const,
                    content: data,
                })),
            ]
        }

        const capturedChaId = currentChar.chaId
        const capturedChatId = targetChat.id
        progress = true
        progressChatPage = chatPage
        abortController = new AbortController()
        requestChatData({
            formated: promptbody,
            bias: {},
            currentChar: currentChar as character,
            targetChat,
        }, 'submodel', abortController.signal).then(rq2=>{
            if(rq2.type !== 'fail' && rq2.type !== 'streaming' && rq2.type !== 'multiline' && progress){
                var suggestMessagesNew = rq2.result.split('\n').filter(msg => msg.startsWith('-')).map(msg => msg.replace('-','').trim())
                const target = capturedChaId && capturedChatId
                    ? resolveSendTarget({ chaId: capturedChaId, chatId: capturedChatId })
                    : null
                if(target){
                    target.chat.suggestMessages = suggestMessagesNew
                }else if($selectedCharID > -1){
                    DBState.db.characters[$selectedCharID].chats[currentChar.chatPage].suggestMessages = suggestMessagesNew
                }
                const liveChar = $selectedCharID > -1 ? DBState.db.characters[$selectedCharID] : undefined
                if(!capturedChaId || (liveChar?.chaId === capturedChaId && liveChar?.chats?.[liveChar.chatPage]?.id === capturedChatId)){
                    suggestMessages = suggestMessagesNew
                }
            }
            progress = false
        })
    }

    let wasGenerating = false
    $effect(() => {
        const gen = currentChatGenerating
        if(gen && !wasGenerating){
            progress = false
            abortController?.abort()
            suggestMessages = []
        }else if(!gen && wasGenerating){
            generateSuggestions()
        }
        wasGenerating = gen
    })

    const translateSuggest = async (toggle, messages)=>{
        // The translate button is hidden while Translator Language is Disabled (''),
        // so a toggle started from autoTranslate must not send requests either.
        if(toggle && DBState.db.translator !== '' && messages && messages.length > 0) {
            suggestMessagesTranslated = []
            for(let i = 0; i < suggestMessages.length; i++){
                let msg = suggestMessages[i]
                let translated = await translate(msg, false)
                suggestMessagesTranslated[i] = translated
            }
        }
    }

    onDestroy(() => {
        abortController?.abort()
    })

    $effect.pre(() => {
        $selectedCharID
        //FIXME add selectedChatPage for optimize render
        chatPage = DBState.db.characters[$selectedCharID]?.chatPage ?? -1
        updateSuggestions()
    });
    $effect.pre(() => {translateSuggest(toggleTranslate, suggestMessages)});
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
                onclick={() => {
                    alertConfirm(language.askReRollAutoSuggestions).then((result) => {
                        if(result) {
                            suggestMessages = []
                            generateSuggestions()
                        }
                    })
                }}
            >
                <RefreshCcwIcon/>
            </button>
        </div>
        {#each suggestMessages??[] as suggest, i}
            <div class="flex mr-2 mb-2">
                <button class="bg-textcolor2 hover:bg-darkbutton text-textcolor font-bold py-2 px-4 rounded-sm" onclick={() => {
                    suggestMessages = []
                    messageInput(suggest)
                    send()
                }}>
                {#await ParseMarkdown((DBState.db.translator !== '' && toggleTranslate && suggestMessagesTranslated && suggestMessagesTranslated.length > 0) ? suggestMessagesTranslated[i]??suggest : suggest) then md}
                    {@html md}
                {/await}
                </button>
                <button class="bg-textcolor2 hover:bg-darkbutton text-textcolor font-bold py-2 px-4 rounded-sm ml-1" onclick={() => {
                    messageInput(suggest)
                }}>
                    <CopyIcon/>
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

