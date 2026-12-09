<script lang="ts">
    import { v4 } from "uuid";
    import Sortable from 'sortablejs/modular/sortable.core.esm.js';
    import { DownloadIcon, PencilIcon, HardDriveUploadIcon, MenuIcon, TrashIcon, SplitIcon, FolderPlusIcon, BookmarkCheckIcon, PackageIcon } from "@lucide/svelte";

    import type { Chat, character } from "src/ts/storage/database.svelte";
    import { newChatModelDefaults } from "src/ts/storage/database.svelte";
    import { ensureChatHydrated } from "src/ts/storage/chatStorage";
    import { DBState, ReloadGUIPointer } from 'src/ts/stores.svelte';
    import { selectedCharID, chatDeselected } from "src/ts/stores.svelte";

    import ConversationListRow from '../UI/GUI/ConversationListRow.svelte'
    import { mutationBlocked } from '../UI/GUI/conversationActivity'
    import { resolveChatTarget, type ChatTarget } from 'src/ts/process/sendTarget'
    import ShButton from "../UI/GUI/ShButton.svelte";
    import TextInput from "../UI/GUI/TextInput.svelte";

    import { importChat, exportAllChats } from "src/ts/characters";
    import { alertConfirm, alertError, alertSelect, alertStore, notifySuccess } from "src/ts/alert";
    import { sortableOptions } from "src/ts/util";

    import { bookmarkListOpen, openModuleListStore } from "src/ts/stores.svelte";
    import { language } from "src/lang";
    import { isNodeServer } from "src/ts/platform";
    import Toggles from "./Toggles.svelte";
    import PersonaBind from "./PersonaBind.svelte";
    import PromptBind from "./PromptBind.svelte";
    import ModelBind from "./ModelBind.svelte";
    import { changeChatTo, createChatCopyName, flushSaves, requestImmediateSave, trackCharacterForSave, trackChatForSave } from "src/ts/globalApi.svelte";
    import { reissueMessageIds } from "src/ts/chatClone";
    import MemoryBind from "./MemoryBind.svelte";

    interface Props {
        chara: character;
    }

    let { chara = $bindable() }: Props = $props();
    let editMode = $state(false)

    // Safety net: chats whose folderId references a deleted folder would
    // otherwise be invisible (excluded from both the no-folder section and
    // any folder section). Render them in the no-folder section instead.
    // The server-side fix prevents new orphans; this guard rescues existing
    // ones until boot-time normalize touches the disk.
    const validFolderIds = $derived(
        new Set((chara.chatFolders ?? []).map(f => f.id).filter(Boolean))
    )
    const isOrphanFolder = (folderId: string | null | undefined): boolean =>
        folderId != null && !validFolderIds.has(folderId)

    async function copyChat(target: ChatTarget) {
        const initial = resolveChatTarget(target)
        if (!initial || mutationBlocked(target) || !await alertConfirm(language.copyChatConfirm + initial.chat.name)) return
        const loc = resolveChatTarget(target)
        if (!loc || mutationBlocked(target)) return
        if (loc.chat._placeholder) await ensureChatHydrated(loc.char.chats, loc.chatIdx, target.chaId)
        const live = resolveChatTarget(target)
        if (!live || live.chat._placeholder) return alertError(language.errors.chatLoadFailed)
        if (mutationBlocked(target)) return
        const copy = reissueMessageIds($state.snapshot(live.chat), live.chat.message.map(m => m.chatId))
        // Creating and selecting a copy is a foreground action.
        if (DBState.db.characters[$selectedCharID]?.chaId !== target.chaId) return
        copy.name = createChatCopyName(copy.name, 'Copy')
        copy.id = v4()
        live.char.chats.unshift(copy)
        trackCharacterForSave(target.chaId)
        trackChatForSave(target.chaId, copy.id)
        changeChatTo(copy.id)
        if (await flushSaves({ persistOnDisk: isNodeServer }) && resolveChatTarget({ chaId: target.chaId, chatId: copy.id })) {
            notifySuccess(language.copyChatSuccess)
        }
    }

    let folderEles: HTMLDivElement = $state()
    let listEle: HTMLDivElement = $state()
    let sorted = $state(0)
    $effect(() => {
        const root = listEle
        const folderRoot = folderEles
        const chaId = chara.chaId
        void sorted
        void chara.chatFolders?.map(f => f.id).join()
        if (!root || !folderRoot) return
        let dragOwner: string
        const onStart = () => { dragOwner = chaId }
        const onEnd = () => {
            const char = DBState.db.characters[$selectedCharID]
            if (char?.chaId !== dragOwner || !root.isConnected) return
            const byId = new Map(char.chats.map(c => [c.id, c]))
            const byFolder = new Map((char.chatFolders ?? []).map(f => [f.id, f]))
            const folders = [...folderRoot.querySelectorAll<HTMLElement>('[data-folder-id]')].map(el => byFolder.get(el.dataset.folderId))
            const rows = [...root.querySelectorAll<HTMLElement>('[data-risu-chat-id]')]
            const newChats = rows.map(el => byId.get(el.dataset.risuChatId))
            // A sync or a navigation may change the list during a drag.
            if (newChats.length !== char.chats.length || new Set(newChats).size !== newChats.length || newChats.some(c => !c) ||
                folders.length !== byFolder.size || new Set(folders).size !== folders.length || folders.some(f => !f)) {
                sorted++
                return
            }
            const selectedId = char.chats[char.chatPage]?.id
            newChats.forEach((chat, i) => { chat.folderId = rows[i].closest<HTMLElement>('[data-folder-id]')?.dataset.folderId ?? null })
            char.chatFolders = folders
            char.chats = newChats
            const nextPage = newChats.findIndex(chat => chat.id === selectedId)
            if (nextPage >= 0) char.chatPage = nextPage
            // Do NOT call changeChatTo(selectedId) when the active chat stayed the same:
            // changeChatTo bumps ReloadGUIPointer and disrupts active streaming.
            sorted++
            void requestImmediateSave()
        }
        const lists = [...root.querySelectorAll<HTMLElement>('.risu-chat')].map(el =>
            Sortable.create(el, { ...sortableOptions, group: 'chats', draggable: '[data-risu-chat-id]', onStart, onEnd }))
        lists.push(Sortable.create(folderRoot, { ...sortableOptions, group: 'folders', onStart, onEnd }))
        return () => lists.forEach(list => list.destroy())
    })
</script>

{#snippet chatRow(chat: Chat)}
    {@const i = chara.chats.indexOf(chat)}
    <ConversationListRow {chat} chaId={chara.chaId} index={i} selected={i === chara.chatPage && !$chatDeselected}
        editing={editMode} onCopy={copyChat} onEdit={() => { editMode = !editMode }} />
{/snippet}
<div class="flex flex-col w-full">
    <ShButton className="relative bottom-2 w-full" onclick={() => {
        const len = chara.chats.length
        let chats = chara.chats
        const newChat = {
            message:[] as any[], note:'', name:`New Chat ${len + 1}`, localLore:[] as any[], fmIndex: -1, id: v4(),
            ...newChatModelDefaults()
        }
        chats.unshift(newChat)
        chara.chats = chats
        changeChatTo(0)
        void requestImmediateSave()
        $ReloadGUIPointer += 1
    }}>{language.newChat}</ShButton>

    {#key sorted}
    <div class="flex flex-col mt-2 overflow-y-auto max-h-80" bind:this={listEle}>
        <!-- folder div -->
        <div class="flex flex-col" bind:this={folderEles}>
            <!-- chat folder -->
            {#each chara.chatFolders as folder, i (folder.id)}
            <div data-folder-id={folder.id}
                class="flex flex-col mb-2 border-solid border-1 border-darkborderc cursor-pointer rounded-md">
                <!-- folder header -->
                <div
                    class="flex items-center text-textcolor border-solid border-0 border-darkborderc p-2 rounded-md"
                    class:bg-red-900={folder.color === 'red'}
                    class:bg-yellow-900={folder.color === 'yellow'}
                    class:bg-green-900={folder.color === 'green'}
                    class:bg-blue-900={folder.color === 'blue'}
                    class:bg-indigo-900={folder.color === 'indigo'}
                    class:bg-purple-900={folder.color === 'purple'}
                    class:bg-pink-900={folder.color === 'pink'}
                >
                    {#if editMode}
                        <TextInput bind:value={chara.chatFolders[i].name} className="grow min-w-0" padding={false}/>
                    {:else}
                        <button
                            type="button"
                            class="flex-1 min-w-0 text-left truncate cursor-pointer"
                            aria-expanded={!folder.folded}
                            onclick={() => {
                                chara.chatFolders[i].folded = !folder.folded
                                $ReloadGUIPointer += 1
                            }}
                        >
                            <span>{folder.name}</span>
                        </button>
                    {/if}
                    <div class="flex shrink-0 items-center gap-1 ml-1">
                        <button
                            type="button"
                            aria-label={language.changeFolderColor}
                            class="text-textcolor2 hover:text-primary cursor-pointer"
                            onclick={async () => {
                                const sel = parseInt(await alertSelect([language.changeFolderColor, language.cancel]))
                                switch (sel) {
                                    case 0:
                                        const colors = ["red","green","blue","yellow","indigo","purple","pink","default"]
                                        const sel = parseInt(await alertSelect(colors))
                                        folder.color = colors[sel]
                                        break
                                }
                            }}
                        >
                            <MenuIcon size={18}/>
                        </button>
                        <button
                            type="button"
                            aria-label={language.edit}
                            class="text-textcolor2 hover:text-primary cursor-pointer"
                            onclick={() => {
                                editMode = !editMode
                            }}
                        >
                            <PencilIcon size={18}/>
                        </button>
                        <button
                            type="button"
                            aria-label={language.remove}
                            class="text-textcolor2 hover:text-red-400 cursor-pointer"
                            onclick={async () => {
                                const owner = chara.chaId, folderId = folder.id
                                const d = await alertConfirm(language.removeConfirm + folder.name)
                                if (d && chara.chaId === owner && chara.chatFolders.some(f => f.id === folderId)) {
                                    $ReloadGUIPointer += 1
                                    const folders = chara.chatFolders
                                    folders.splice(folders.findIndex(f => f.id === folderId), 1)
                                    chara.chats.forEach(chat => {
                                        if (chat.folderId == folder.id) {
                                            chat.folderId = null
                                        }
                                    })
                                    chara.chatFolders = folders
                                }
                            }}
                        >
                            <TrashIcon size={18}/>
                        </button>
                    </div>
                </div>
                <!-- chats in folder -->
                <div class="risu-chat flex flex-col w-full text-textcolor border-solid border-0 border-darkborderc p-2 cursor-pointer rounded-md {folder.folded ? 'hidden' : ''}">
                    {#if chara.chats.filter(chat => chat.folderId == chara.chatFolders[i].id).length == 0}
                    <span class="no-sort flex justify-center text-textcolor2">{language.none}</span>
                    <div></div>
                    {:else}
                    {#each chara.chats.filter(chat => chat.folderId === folder.id) as chat (chat.id ?? chat)}
                        {@render chatRow(chat)}
                    {/each}
                    {/if}
                </div>
            </div>
            {/each}
        </div>
        <!-- chat without folder div -->
        <div class="risu-chat flex flex-col">
            {#each chara.chats.filter(chat => !chat.folderId || isOrphanFolder(chat.folderId)) as chat (chat.id ?? chat)}
                {@render chatRow(chat)}
            {/each}
        </div>
    </div>
    {/key}

    <div class="border-t border-selected mt-2">
        <div class="flex mt-2 ml-2 items-center">
            <button type="button" aria-label={language.a11yExportAllChats} class="text-textcolor2 hover:text-primary mr-2 cursor-pointer" onclick={() => {
                exportAllChats()
            }}>
                <DownloadIcon size={18}/>
            </button>
            <button type="button" aria-label={language.a11yImportChat} class="text-textcolor2 hover:text-primary mr-2 cursor-pointer" onclick={() => {
                importChat()
            }}>
                <HardDriveUploadIcon size={18}/>
            </button>
            <button type="button" aria-label={language.edit} class="text-textcolor2 hover:text-primary mr-2 cursor-pointer" onclick={() => {
                editMode = !editMode
            }}>
                <PencilIcon size={18}/>
            </button>
            <button type="button" aria-label={language.branch} class="text-textcolor2 hover:text-primary mr-2 cursor-pointer" onclick={() => {
                alertStore.set({
                  type: "branches",
                  msg: ""
                })
            }}>
                <SplitIcon size={18}/>
            </button>
            <button type="button" aria-label={language.bookmarks} class="text-textcolor2 hover:text-primary mr-2 cursor-pointer" onclick={() => {
                $bookmarkListOpen = true;
            }}>
                <BookmarkCheckIcon size={18}/>
            </button>
            <button type="button" aria-label={language.folderNew} class="ml-auto text-textcolor2 hover:text-primary mr-2 cursor-pointer" onclick={() => {
                if (!chara.chatFolders) {
                    chara.chatFolders = []
                }
                const folders = chara.chatFolders
                const length = chara.chatFolders.length
                folders.unshift({
                    id: v4(),
                    name: `New Folder ${length + 1}`,
                    folded: false,
                })
                chara.chatFolders = folders
                $ReloadGUIPointer += 1
            }}>
                <FolderPlusIcon size={18}/>
            </button>
        </div>

        {#if DBState.db.characters[$selectedCharID]?.chaId !== '§playground' && !$chatDeselected}
            {#if DBState.db.showModelInSidebar}
                <ModelBind />
            {/if}
            {#if DBState.db.showPresetInSidebar}
                <PromptBind />
            {/if}
            {#if DBState.db.showPersonaInSidebar}
                <PersonaBind />
            {/if}
            <MemoryBind />
            <Toggles bind:chara={chara} noContainer />
            <ShButton className="w-full mt-2" onclick={() => {
                const char = DBState.db.characters[$selectedCharID]
                if (!char) return
                char.chats[char.chatPage].modules ??= []
                openModuleListStore.set(true)
            }}>
                <PackageIcon size={16} class="shrink-0" />
                <span class="truncate">{language.modules}</span>
            </ShButton>
        {/if}
    </div>
</div>
