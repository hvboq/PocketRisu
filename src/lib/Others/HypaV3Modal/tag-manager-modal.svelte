<script lang="ts">
  import {
    XIcon,
    SquarePenIcon,
    Trash2Icon,
    CheckIcon,
  } from "@lucide/svelte";
  import { language } from "src/lang";
  import type { SerializableHypaV3Data } from "src/ts/process/memory/hypav3";
  import type { TagManagerState } from "./types";

  interface Props {
    tagManagerState: TagManagerState;
    hypaV3Data: SerializableHypaV3Data;
  }

  let {
    tagManagerState = $bindable(),
    hypaV3Data,
  }: Props = $props();

  const summaryIndex = $derived.by(() => {
    const target = tagManagerState.target;
    if (!target || target.memory !== hypaV3Data) return -1;
    return hypaV3Data.summaries.indexOf(target.summary);
  });
  const summary = $derived(summaryIndex >= 0 ? tagManagerState.target?.summary : null);
  const tags = $derived(summary?.tags ?? []);
  let newTagInput = $state("");
  const newTagName = $derived(newTagInput.trim());
  const editedTagName = $derived(tagManagerState.editingTag.trim());
  const duplicateNewTag = $derived(!!newTagName && tags.includes(newTagName));
  const duplicateEditedTag = $derived(!!editedTagName && tags.some(
    (tag, index) => index !== tagManagerState.editingTagIndex && tag === editedTagName
  ));

  function closeTagManager() {
    tagManagerState.target = null;
    newTagInput = "";
    cancelEditingTag();
  }

  $effect.pre(() => {
    if (tagManagerState.target && summaryIndex < 0) closeTagManager();
  });

  function addTag() {
    if (!summary || !newTagName || duplicateNewTag) return;
    summary.tags = [...tags, newTagName];
    newTagInput = "";
  }

  function removeTag(tagIndex: number) {
    if (tagIndex < 0 || tagIndex >= tags.length) return;
    tags.splice(tagIndex, 1);
    if (tagManagerState.editingTagIndex > tagIndex) {
      tagManagerState.editingTagIndex--;
    }
  }

  function startEditTag(tagIndex: number, tagName: string) {
    tagManagerState.editingTagIndex = tagIndex;
    tagManagerState.editingTag = tagName;
  }

  function saveEditingTag() {
    const index = tagManagerState.editingTagIndex;
    if (index < 0 || index >= tags.length || !editedTagName || duplicateEditedTag) return;
    tags[index] = editedTagName;
    cancelEditingTag();
  }

  function cancelEditingTag() {
    tagManagerState.editingTag = "";
    tagManagerState.editingTagIndex = -1;
  }

  function handleEditTagKeydown(e: KeyboardEvent) {
    if (e.isComposing) return;
    if (e.key === 'Enter') {
      saveEditingTag();
    } else if (e.key === 'Escape') {
      cancelEditingTag();
    }
  }

  function handleAddTagKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter' && !e.isComposing) {
      addTag();
    }
  }
</script>

<!-- Tag Manager Modal -->
{#if summary}
  <div class="fixed inset-0 z-50 p-4 bg-black/70 flex items-center justify-center">
    <div class="bg-zinc-900 rounded-lg p-6 w-full max-w-md">
      <div class="flex justify-between items-center mb-6">
        <h2 class="text-lg font-semibold text-zinc-300">
          {language.hypaV3Modal.tagManagerTitle.replace("{0}", (summaryIndex + 1).toString())}
        </h2>
        <button
          class="p-2 text-zinc-400 hover:text-zinc-200 transition-colors"
          aria-label={language.close}
          onclick={closeTagManager}
        >
          <XIcon class="w-5 h-5" />
        </button>
      </div>

      <!-- Add New Tag -->
      <div class="mb-4">
        <div class="flex gap-2">
          <input
            type="text"
            class="flex-1 px-3 py-2 text-sm rounded-sm border border-zinc-600 bg-zinc-900 text-zinc-200 focus:outline-hidden focus:ring-2 focus:ring-blue-500"
            placeholder={language.hypaV3Modal.newTagName}
            aria-invalid={duplicateNewTag}
            bind:value={newTagInput}
            onkeydown={handleAddTagKeydown}
          />
          <button
            class="px-4 py-2 rounded-sm bg-primary hover:bg-primary/90 text-white text-sm transition-colors disabled:opacity-50"
            onclick={addTag}
            disabled={!newTagName || duplicateNewTag}
          >
            {language.add}
          </button>
        </div>
        {#if duplicateNewTag}
          <p class="mt-1 text-xs text-red-300" role="status">{language.hypaV3Modal.duplicateTag}</p>
        {/if}
      </div>

      <!-- Tag List -->
      <div class="space-y-2 max-h-60 overflow-y-auto">
        {#if tags.length > 0}
          {#each tags as tag, tagIndex}
            <div class="flex items-center gap-2 px-3 py-2 rounded-sm bg-zinc-800">
              {#if tagManagerState.editingTagIndex === tagIndex}
                <div class="flex min-w-0 flex-1 flex-col gap-1">
                  <input
                    type="text"
                    class="px-2 py-1 text-sm rounded-sm border border-zinc-600 bg-zinc-900 text-zinc-200 focus:outline-hidden focus:ring-2 focus:ring-blue-500"
                    aria-label={language.hypaV3Modal.tag}
                    aria-invalid={duplicateEditedTag}
                    bind:value={tagManagerState.editingTag}
                    onkeydown={handleEditTagKeydown}
                  />
                  {#if duplicateEditedTag}
                    <p class="text-xs text-red-300" role="status">{language.hypaV3Modal.duplicateTag}</p>
                  {/if}
                </div>
                <button
                  class="p-1.5 text-green-400 hover:text-green-300 transition-colors disabled:opacity-50"
                  aria-label={language.apply}
                  onclick={saveEditingTag}
                  disabled={!editedTagName || duplicateEditedTag}
                >
                  <CheckIcon class="w-4 h-4" />
                </button>
                <button
                  class="p-1.5 text-zinc-400 hover:text-zinc-200 transition-colors"
                  aria-label={language.cancel}
                  onclick={cancelEditingTag}
                >
                  <XIcon class="w-4 h-4" />
                </button>
              {:else}
                <span class="flex-1 text-sm text-zinc-200">#{tag}</span>
                <button
                  class="p-1.5 text-zinc-400 hover:text-zinc-200 transition-colors"
                  onclick={() => startEditTag(tagIndex, tag)}
                >
                  <SquarePenIcon class="w-4 h-4" />
                </button>
                <button
                  class="p-1.5 text-red-400 hover:text-red-300 transition-colors"
                  onclick={() => removeTag(tagIndex)}
                >
                  <Trash2Icon class="w-4 h-4" />
                </button>
              {/if}
            </div>
          {/each}
        {:else}
          <div class="text-center py-8 text-zinc-500 text-sm">
            {language.hypaV3Modal.noTagsYet}<br>
            <span class="text-xs">{language.hypaV3Modal.addNewTagHint}</span>
          </div>
        {/if}
      </div>
    </div>
  </div>
{/if}
