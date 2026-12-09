<script lang="ts">
  import { onDestroy, tick, untrack } from "svelte";
  import {
    LanguagesIcon,
    StarIcon,
    RefreshCw,
    Trash2Icon,
    ScissorsLineDashed,
    XIcon,
    CheckIcon,
    TagIcon,
    ChevronUpIcon,
    ChevronDownIcon,
  } from "@lucide/svelte";
  import { language } from "src/lang";
  import {
    type SerializableHypaV3Data,
    type SerializableSummary,
    replaceHypaV3Summaries,
    summarize,
    getCurrentHypaV3Preset,
  } from "src/ts/process/memory/hypav3";
  import { type OpenAIChat } from "src/ts/process/index.svelte";
  import { type Message } from "src/ts/storage/database.svelte";
  import { alertConfirm, notifyError } from "src/ts/alert";
  import { DBState, selectedCharID } from "src/ts/stores.svelte";
  import type {
    SummaryItemState,
    ExpandedMessageState,
    SearchState,
    Category,
    BulkEditState,
    UIState,
  } from "./types";
  import {
    alertConfirmTwice,
    handleDualAction,
    getFirstMessage,
    processMessageForPreview,
    getCategoryName,
    translateHypaText,
  } from "./utils";

  interface Props {
    summaryIndex: number;
    hypaV3Data: SerializableHypaV3Data;
    summaryItemStateMap: WeakMap<SerializableSummary, SummaryItemState>;
    expandedMessageState: ExpandedMessageState;
    searchState: SearchState;
    filterSelected: boolean;
    categories: Category[];
    bulkEditState?: BulkEditState;
    uiState?: UIState;
    onToggleSummarySelection?: (summary: SerializableSummary) => void;
    onOpenTagManager?: (summary: SerializableSummary) => void;
    onToggleCollapse?: (index: number) => void;
  }

  let {
    summaryIndex,
    hypaV3Data,
    summaryItemStateMap,
    expandedMessageState = $bindable(),
    searchState = $bindable(),
    filterSelected,
    categories,
    bulkEditState,
    uiState,
    onToggleSummarySelection,
    onOpenTagManager,
    onToggleCollapse,
  }: Props = $props();

  const summary = $derived(hypaV3Data.summaries[summaryIndex]);
  const expandedMessagePromise = $derived(
    expandedMessageState?.summaryIndex === summaryIndex
      ? getMessageFromChatMemo(expandedMessageState.selectedChatMemo)
      : null
  );
  const summaryNumber = $derived((summaryIndex + 1).toString());
  const summaryNumberLabel = $derived(language.hypaV3Modal.summaryNumberLabel.replace("{0}", summaryNumber));
  const summaryItemState = $state<SummaryItemState>({
    containerRef: null,
    originalRef: null,
    translationRef: null,
    rerolledTranslationRef: null,
    chatMemoRefs: null,
  });

  let translationRequest: AbortController | null = null;
  let translation = $state<string | null>(null);
  let rerollRequest = $state<AbortController | null>(null);
  const isRerolling = $derived(rerollRequest !== null);
  let rerollFailed = $state(false);
  let rerolled = $state<string | null>(null);
  let rerolledTranslationRequest = $state<AbortController | null>(null);
  const isTranslatingRerolled = $derived(rerolledTranslationRequest !== null);
  let rerolledTranslation = $state<string | null>(null);
  const canApplyRerolled = $derived(!isRerolling && !!rerolled?.trim());

  $effect.pre(() => {
    summaryItemStateMap.set(summary, summaryItemState);
  });

  $effect.pre(() => {
    summary?.chatMemos?.length;

    untrack(() => {
      summaryItemState.chatMemoRefs = new Array(summary.chatMemos.length).fill(
        null
      );

      expandedMessageState = null;
      searchState = null;
    });
  });

  function clearTranslation(): void {
    translationRequest?.abort();
    translationRequest = null;
    translation = null;
  }

  onDestroy(clearTranslation);
  onDestroy(cancelRerolled);

  function setSummaryText(text: string): void {
    if (summary.text === text) return;
    summary.text = text;
    clearTranslation();
  }

  async function toggleTranslate(regenerate: boolean): Promise<void> {
    if (translationRequest) return;

    if (translation && !regenerate) {
      translation = null;
      return;
    }

    const source = summary.text;
    const request = new AbortController();
    translationRequest = request;
    translation = "Loading...";

    // Focus on translation element after it's rendered
    await tick();
    if (translationRequest !== request) return;

    if (summaryItemState.translationRef) {
      summaryItemState.translationRef.focus();
      summaryItemState.translationRef.scrollIntoView({
        behavior: "smooth",
        block: "nearest",
      });
    }

    try {
      const result = await translateHypaText(source, regenerate, request.signal);
      if (translationRequest === request) translation = result;
    } catch (error) {
      if (translationRequest === request) {
        translation = null;
        notifyError(error);
      }
    } finally {
      if (translationRequest === request) translationRequest = null;
    }
  }

  function toggleImportant(): void {
    summary.isImportant = !summary.isImportant;
  }

  function isOrphan(): boolean {
    const char = DBState.db.characters[$selectedCharID];
    const chat = char.chats[DBState.db.characters[$selectedCharID].chatPage];

    for (const chatMemo of summary.chatMemos) {
      if (chatMemo == null) {
        // Check first message exists
        if (!getFirstMessage()) return true;
      } else {
        if (chat.message.findIndex((m) => m.chatId === chatMemo) === -1)
          return true;
      }
    }

    return false;
  }

  async function toggleReroll(): Promise<void> {
    if (isRerolling) return;
    if (isOrphan()) return;

    cancelRerolled();
    const request = new AbortController();
    rerollRequest = request;

    try {
      const toSummarize: OpenAIChat[] = await Promise.all(
        summary.chatMemos.map(async (chatMemo) => {
          const message = await getMessageFromChatMemo(chatMemo);

          return {
            role: (message.role === "char"
              ? "assistant"
              : message.role) as OpenAIChat["role"],
            content: message.data,
          };
        })
      );

      if (rerollRequest !== request) return;
      const summarizeResult = await summarize(toSummarize, false, { signal: request.signal });
      if (rerollRequest === request) rerolled = summarizeResult;
    } catch (error) {
      if (rerollRequest === request) rerollFailed = true;
    } finally {
      if (rerollRequest === request) rerollRequest = null;
    }
  }

  async function getMessageFromChatMemo(
    chatMemo: string | null
  ): Promise<Message | null> {
    const char = DBState.db.characters[$selectedCharID];
    const chat = char.chats[DBState.db.characters[$selectedCharID].chatPage];
    const shouldProcess = getCurrentHypaV3Preset().settings.processRegexScript;

    let msg = null;
    let msgIndex = -1;

    if (chatMemo == null) {
      const firstMessage = getFirstMessage();

      if (!firstMessage) return null;
      msg = { role: "char", data: firstMessage };
    } else {
      msgIndex = chat.message.findIndex((m) => m.chatId === chatMemo);
      if (msgIndex === -1) return null;
      msg = chat.message[msgIndex];
    }

    return await processMessageForPreview(msg, msgIndex, shouldProcess);
  }

  async function deleteThis(): Promise<void> {
    const target = summary;
    if (!await alertConfirm(language.hypaV3Modal.deleteThisConfirmMessage)) return;

    const summaries = hypaV3Data.summaries;
    if (summaries.includes(target)) {
      replaceHypaV3Summaries(hypaV3Data, summaries.filter(entry => entry !== target));
    }
  }

  async function deleteAfter(): Promise<void> {
    const target = summary;
    if (
      await alertConfirmTwice(
        language.hypaV3Modal.deleteAfterConfirmMessage,
        language.hypaV3Modal.deleteAfterConfirmSecondMessage
      )
    ) {
      const summaries = hypaV3Data.summaries;
      const index = summaries.indexOf(target);
      if (index >= 0 && index < summaries.length - 1) {
        replaceHypaV3Summaries(hypaV3Data, summaries.slice(0, index + 1));
      }
    }
  }

  async function toggleTranslateRerolled(regenerate: boolean): Promise<void> {
    const source = rerolled;
    if (isRerolling || isTranslatingRerolled || !source?.trim()) return;

    if (rerolledTranslation && !regenerate) {
      rerolledTranslation = null;
      return;
    }

    const request = new AbortController();
    rerolledTranslationRequest = request;
    rerolledTranslation = "Loading...";

    // Focus on rerolled translation element after it's rendered
    await tick();
    if (rerolledTranslationRequest !== request) return;

    if (summaryItemState.rerolledTranslationRef) {
      summaryItemState.rerolledTranslationRef.focus();
      summaryItemState.rerolledTranslationRef.scrollIntoView({
        behavior: "smooth",
        block: "nearest",
      });
    }

    try {
      const result = await translateHypaText(source, regenerate, request.signal);
      if (rerolledTranslationRequest === request) rerolledTranslation = result;
    } catch (error) {
      if (rerolledTranslationRequest === request) {
        rerolledTranslation = null;
        notifyError(error);
      }
    } finally {
      if (rerolledTranslationRequest === request) rerolledTranslationRequest = null;
    }
  }

  function clearRerolledTranslation(): void {
    rerolledTranslationRequest?.abort();
    rerolledTranslationRequest = null;
    rerolledTranslation = null;
  }

  function cancelRerolled(): void {
    rerollRequest?.abort();
    rerollRequest = null;
    clearRerolledTranslation();
    rerollFailed = false;
    rerolled = null;
  }

  function applyRerolled(): void {
    const text = rerolled;
    if (isRerolling || !text?.trim()) return;
    setSummaryText(text);
    cancelRerolled();
  }

  $effect(() => {
    const state = expandedMessageState;
    if (state?.summaryIndex !== summaryIndex || isCollapsed()) return;
    const preview = expandedMessagePromise;
    return () => {
      if (!state.translationRequest || state.translationSource !== preview) return;
      state.translationRequest.abort();
      state.translationRequest = null;
      state.translation = null;
    };
  });

  async function toggleTranslateExpandedMessage(
    regenerate: boolean
  ): Promise<void> {
    const state = expandedMessageState;
    if (!state || state.summaryIndex !== summaryIndex || state.translationRequest || isCollapsed()) return;
    const preview = expandedMessagePromise;
    if (!preview) return;

    if (state.translationSource === preview && state.translation && !regenerate) {
      state.translation = null;
      return;
    }

    const request = new AbortController();
    const isCurrent = () => state.translationRequest === request &&
      expandedMessageState === state && expandedMessagePromise === preview && !isCollapsed();
    state.translationRequest = request;
    state.translation = null;
    state.translationSource = preview;
    try {
      const message = await preview.catch(() => null);
      if (!message || !isCurrent()) return;

      state.translation = "Loading...";
      await tick();
      if (!isCurrent()) return;

      const translationRef = state.translationRef;
      if (translationRef?.isConnected) {
        translationRef.focus();
        translationRef.scrollIntoView({ behavior: "smooth", block: "nearest" });
      }

      const result = await translateHypaText(message.data, regenerate, request.signal);
      if (isCurrent()) state.translation = result;
    } catch (error) {
      if (isCurrent()) {
        state.translation = null;
        notifyError(error);
      }
    } finally {
      if (state.translationRequest === request) {
        if (!isCurrent()) state.translation = null;
        state.translationRequest = null;
      }
    }
  }

  function isMessageExpanded(chatMemo: string | null): boolean {
    if (!expandedMessageState) return false;

    return (
      expandedMessageState.summaryIndex === summaryIndex &&
      expandedMessageState.selectedChatMemo === chatMemo
    );
  }

  function toggleExpandMessage(chatMemo: string | null): void {
    expandedMessageState = isMessageExpanded(chatMemo)
      ? null
      : {
          summaryIndex,
          selectedChatMemo: chatMemo,
          translationRequest: null,
          translation: null,
          translationSource: null,
          translationRef: null,
        };
  }

  function toggleSummaryCollapse(): void {
    if (onToggleCollapse) {
      onToggleCollapse(summaryIndex);
    }
  }

  function isCollapsed(): boolean {
    return uiState?.collapsedSummaries?.has(summaryIndex) ?? false;
  }

  function isSelected(): boolean {
    return bulkEditState?.selectedSummaries?.has(summary) ?? false;
  }
</script>

<div
  class="flex flex-col p-2 border rounded-lg sm:p-4 border-zinc-700 bg-zinc-800/50 {isSelected() ? 'ring-2 ring-blue-500' : ''}"
  bind:this={summaryItemState.containerRef}
>
  <!-- Original Summary Header -->
  <div class="flex items-center justify-between">
    <!-- Summary Number / Metrics Container -->
    <div class="flex items-center gap-2">
      <!-- Bulk Edit Checkbox -->
      {#if bulkEditState?.isEnabled}
        <input
          type="checkbox"
          class="w-4 h-4 text-blue-600 bg-zinc-900 border-zinc-600 rounded-sm focus:ring-blue-500"
          aria-label={summaryNumberLabel}
          checked={isSelected()}
          onchange={() => onToggleSummarySelection?.(summary)}
        />
      {/if}

      <span class="text-sm text-zinc-400">{summaryNumberLabel}</span>

      <!-- Category Tag -->
      <span class="px-2 py-1 text-xs rounded-full bg-zinc-700 text-zinc-300">
        <TagIcon class="w-3 h-3 inline mr-1" />
        {getCategoryName(summary.categoryId, categories)}
      </span>

      <!-- Individual Tags -->
      {#if summary.tags && summary.tags.length > 0}
        {#each summary.tags as tag}
          <button
            class="px-2 py-1 text-xs rounded-full bg-primary hover:bg-primary/90 text-white transition-colors"
            onclick={() => onOpenTagManager?.(summary)}
          >
            #{tag}
          </button>
        {/each}
      {/if}

      <!-- Add Tag Button -->
      <button
        class="px-2 py-1 text-xs rounded-full bg-zinc-600 hover:bg-zinc-500 text-zinc-300 transition-colors"
        onclick={() => onOpenTagManager?.(summary)}
        title={language.hypaV3Modal.tagManager}
      >
        + {language.hypaV3Modal.tag}
      </button>

      {#if filterSelected && hypaV3Data.metrics}
        <div class="flex flex-wrap gap-1">
          {#if hypaV3Data.metrics.lastImportantSummaries.includes(summaryIndex)}
            <span
              class="px-1.5 py-0.5 rounded-full text-xs whitespace-nowrap text-purple-200 bg-purple-900/70"
            >
              Important
            </span>
          {/if}
          {#if hypaV3Data.metrics.lastRecentSummaries.includes(summaryIndex)}
            <span
              class="px-1.5 py-0.5 rounded-full text-xs whitespace-nowrap text-blue-200 bg-blue-900/70"
            >
              Recent
            </span>
          {/if}
          {#if hypaV3Data.metrics.lastSimilarSummaries.includes(summaryIndex)}
            <span
              class="px-1.5 py-0.5 rounded-full text-xs whitespace-nowrap text-green-200 bg-green-900/70"
            >
              Similar
            </span>
          {/if}
          {#if hypaV3Data.metrics.lastRandomSummaries.includes(summaryIndex)}
            <span
              class="px-1.5 py-0.5 rounded-full text-xs whitespace-nowrap text-yellow-200 bg-yellow-900/70"
            >
              Random
            </span>
          {/if}
        </div>
      {/if}
    </div>

    <!-- Buttons Container -->
    <div class="flex items-center gap-2">
      <!-- Translate Button -->
      <button
        class="p-2 transition-colors text-zinc-400 hover:text-zinc-200"
        tabindex="-1"
        aria-label={language.hypaV3Modal.translate}
        use:handleDualAction={{
          onMainAction: () => toggleTranslate(false),
          onAlternativeAction: () => toggleTranslate(true),
        }}
      >
        <LanguagesIcon class="w-4 h-4" />
      </button>

      <!-- Important Button -->
      <button
        class="p-2 transition-colors {summary.isImportant
          ? 'text-yellow-400 hover:text-yellow-300'
          : 'text-zinc-400 hover:text-zinc-200'}"
        tabindex="-1"
        aria-label={language.hypaV3Modal.toggleSummaryImportant.replace("{0}", summaryNumber)}
        aria-pressed={summary.isImportant}
        onclick={toggleImportant}
      >
        <StarIcon class="w-4 h-4" />
      </button>

      <!-- Reroll Button -->
      <button
        class="p-2 transition-colors text-zinc-400 hover:text-zinc-200 disabled:opacity-50"
        tabindex="-1"
        aria-label={language.reroll}
        disabled={isRerolling || isOrphan()}
        onclick={async () => await toggleReroll()}
      >
        <RefreshCw class="w-4 h-4" />
      </button>

      <!-- Delete This Button -->
      <button
        class="p-2 transition-colors text-zinc-400 hover:text-rose-300"
        tabindex="-1"
        aria-label={language.hypaV3Modal.deleteSummary.replace("{0}", summaryNumber)}
        onclick={async () => await deleteThis()}
      >
        <Trash2Icon class="w-4 h-4" />
      </button>

      <!-- Delete After Button -->
      <button
        class="p-2 transition-colors text-zinc-400 hover:text-rose-300"
        tabindex="-1"
        onclick={async () => await deleteAfter()}
      >
        <ScissorsLineDashed class="w-4 h-4" />
      </button>
    </div>
  </div>

  <!-- Original Summary -->
  <div class="mt-2 sm:mt-4">
    <textarea
      class="w-full p-2 transition-colors border rounded-sm sm:p-4 min-h-40 sm:min-h-56 resize-vertical border-zinc-700 focus:outline-hidden focus:ring-2 focus:ring-zinc-500 text-zinc-200 bg-zinc-900"
      bind:this={summaryItemState.originalRef}
      bind:value={() => summary.text, setSummaryText}
      onfocus={() => {
        if (searchState && !searchState.isNavigating) {
          searchState.requestedSearchFromIndex = summaryIndex;
        }
      }}
    >
    </textarea>
  </div>

  <!-- Original Summary Translation -->
  {#if translation}
    <div class="mt-2 sm:mt-4">
      <div class="mb-2 text-sm sm:mb-4 text-zinc-400">
        {language.hypaV3Modal.translationLabel}
      </div>

      <textarea
        class="w-full p-2 transition-colors border rounded-sm sm:p-4 min-h-40 sm:min-h-56 resize-vertical border-zinc-700 focus:outline-hidden text-zinc-200 bg-zinc-900"
        readonly
        tabindex="-1"
        bind:this={summaryItemState.translationRef}
        value={translation}
      ></textarea>
    </div>
  {/if}

  {#if isRerolling || rerollFailed || rerolled !== null}
    <!-- Rerolled Summary Header -->
    <div class="mt-2 sm:mt-4">
      <div class="flex items-center justify-between">
        <span class="text-sm text-zinc-400"
          >{language.hypaV3Modal.rerolledSummaryLabel}</span
        >
        <div class="flex items-center gap-2">
          <!-- Translate Rerolled Button -->
          <button
            class="p-2 transition-colors text-zinc-400 hover:text-zinc-200 disabled:opacity-50"
            tabindex="-1"
            aria-label={language.hypaV3Modal.rerolledTranslationLabel}
            disabled={!canApplyRerolled || isTranslatingRerolled}
            use:handleDualAction={{
              onMainAction: () => toggleTranslateRerolled(false),
              onAlternativeAction: () => toggleTranslateRerolled(true),
            }}
          >
            <LanguagesIcon class="w-4 h-4" />
          </button>

          <!-- Cancel Button -->
          <button
            class="p-2 transition-colors text-zinc-400 hover:text-zinc-200"
            tabindex="-1"
            aria-label={language.cancel}
            onclick={cancelRerolled}
          >
            <XIcon class="w-4 h-4" />
          </button>

          <!-- Apply Button -->
          <button
            class="p-2 transition-colors text-zinc-400 hover:text-rose-300 disabled:opacity-50"
            tabindex="-1"
            aria-label={language.apply}
            disabled={!canApplyRerolled}
            onclick={applyRerolled}
          >
            <CheckIcon class="w-4 h-4" />
          </button>
        </div>
      </div>
    </div>

    <!-- Rerolled Summary -->
    <div class="mt-2 sm:mt-4">
      {#if isRerolling}
        <p role="status">{language.loading}</p>
      {:else if rerollFailed}
        <p role="alert">{language.hypaV3Modal.rerollFailed}</p>
      {:else}
        <textarea
          class="w-full p-2 transition-colors border rounded-sm sm:p-4 min-h-40 sm:min-h-56 resize-vertical border-zinc-700 focus:outline-hidden focus:ring-2 focus:ring-zinc-500 text-zinc-200 bg-zinc-900"
          tabindex="-1"
          aria-label={language.hypaV3Modal.rerolledSummaryLabel}
          bind:value={rerolled}
          oninput={clearRerolledTranslation}
        ></textarea>
      {/if}
    </div>

    <!-- Rerolled Summary Translation -->
    {#if rerolledTranslation}
      <div class="mt-2 sm:mt-4">
        <div class="mb-2 text-sm sm:mb-4 text-zinc-400">
          {language.hypaV3Modal.rerolledTranslationLabel}
        </div>

        <textarea
          class="w-full p-2 transition-colors border rounded-sm sm:p-4 min-h-40 sm:min-h-56 resize-vertical border-zinc-700 focus:outline-hidden text-zinc-200 bg-zinc-900"
          readonly
          tabindex="-1"
          bind:this={summaryItemState.rerolledTranslationRef}
          value={rerolledTranslation}
        ></textarea>
      </div>
    {/if}
  {/if}

  <!-- Connected Messages Header -->
  <div class="mt-2 sm:mt-4">
    <div class="flex items-center justify-between">
      <button
        class="flex items-center gap-2 text-sm text-zinc-400 hover:text-zinc-200 transition-colors"
        tabindex="-1"
        aria-expanded={!isCollapsed()}
        onclick={toggleSummaryCollapse}
      >
        {#if isCollapsed()}
          <ChevronDownIcon class="w-4 h-4" />
        {:else}
          <ChevronUpIcon class="w-4 h-4" />
        {/if}
        <span>{language.hypaV3Modal.connectedMessageCountLabel.replace(
          "{0}",
          summary.chatMemos.length.toString()
        )}</span>
      </button>

      <div class="flex items-center gap-2">
        <!-- Translate Message Button -->
        <button
          class="p-2 transition-colors text-zinc-400 hover:text-zinc-200 disabled:opacity-50"
          tabindex="-1"
          aria-label={language.hypaV3Modal.translateConnectedMessage}
          disabled={expandedMessageState?.summaryIndex !== summaryIndex || !!expandedMessageState.translationRequest || isCollapsed()}
          use:handleDualAction={{
            onMainAction: () => toggleTranslateExpandedMessage(false),
            onAlternativeAction: () => toggleTranslateExpandedMessage(true),
          }}
        >
          <LanguagesIcon class="w-4 h-4" />
        </button>
      </div>
    </div>
  </div>

  {#if !isCollapsed()}
    <!-- Connected Message IDs -->
    <div class="flex flex-wrap gap-2 mt-2 sm:mt-4">
      {#key summary.chatMemos.length}
        {#each summary.chatMemos as chatMemo, memoIndex (chatMemo)}
          <button
            class="px-3 py-2 rounded-full text-xs text-zinc-200 hover:bg-zinc-700 transition-colors bg-zinc-900 {isMessageExpanded(
              chatMemo
            )
              ? 'ring-2 ring-zinc-500'
              : ''}"
            tabindex="-1"
            bind:this={summaryItemState.chatMemoRefs[memoIndex]}
            onclick={() => toggleExpandMessage(chatMemo)}
          >
            {chatMemo == null
              ? language.hypaV3Modal.connectedFirstMessageLabel
              : chatMemo}
          </button>
        {/each}
      {/key}
    </div>

    {#if expandedMessageState?.summaryIndex === summaryIndex}
      <!-- Expanded Message -->
      <div class="mt-2 sm:mt-4">
        {#await expandedMessagePromise then expandedMessage}
          {#if expandedMessage}
            <!-- Role -->
            <div class="mb-2 text-sm sm:mb-4 text-zinc-400">
              {language.hypaV3Modal.connectedMessageRoleLabel.replace(
                "{0}",
                expandedMessage.role
              )}
            </div>

            <!-- Content -->
            <textarea
              class="w-full p-2 transition-colors border rounded-sm sm:p-4 min-h-40 sm:min-h-56 resize-vertical border-zinc-700 focus:outline-hidden text-zinc-200 bg-zinc-900"
              readonly
              tabindex="-1"
              value={expandedMessage.data}
            ></textarea>
          {:else}
            <span class="text-sm text-red-400"
              >{language.hypaV3Modal.connectedMessageNotFoundLabel}</span
            >
          {/if}
        {:catch error}
          <span class="text-sm text-red-400"
            >{language.hypaV3Modal.connectedMessageLoadingError.replace(
              "{0}",
              error.message
            )}</span
          >
        {/await}
      </div>

      <!-- Expanded Message Translation -->
      {#if expandedMessageState.translation && expandedMessageState.translationSource === expandedMessagePromise}
        <div class="mt-2 sm:mt-4">
          <div class="mb-2 text-sm sm:mb-4 text-zinc-400">
            {language.hypaV3Modal.connectedMessageTranslationLabel}
          </div>

          <textarea
            class="w-full p-2 transition-colors border rounded-sm sm:p-4 min-h-40 sm:min-h-56 resize-vertical border-zinc-700 focus:outline-hidden text-zinc-200 bg-zinc-900"
            readonly
            tabindex="-1"
            bind:this={expandedMessageState.translationRef}
            value={expandedMessageState.translation}
          ></textarea>
        </div>
      {/if}
    {/if}
  {/if}

</div>
