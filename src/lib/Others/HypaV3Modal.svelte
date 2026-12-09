<script lang="ts">
  import { onDestroy, tick, untrack } from "svelte";
  import { ChevronUpIcon, ChevronDownIcon } from "@lucide/svelte";
  import { 
    type SerializableSummary, 
    replaceHypaV3Summaries,
    summarize,
  } from "src/ts/process/memory/hypav3";
  import { alertNormalWait, notifyError } from "src/ts/alert";
  import { changeChar } from "src/ts/characters";
  import { flushSaves, trackChatForSave } from "src/ts/globalApi.svelte";
  import { deepTouch } from "src/ts/gui/deepTouch.svelte";
  import { isNodeServer } from "src/ts/platform";
  import { chatLoadFailures } from "src/ts/storage/chatStorage";
  import { DBState, selectedCharID, hypaV3ModalOpen } from "src/ts/stores.svelte";
  import { language } from "src/lang";
  import ModalHeader from "./HypaV3Modal/modal-header.svelte";
  import ModalSummaryItem from "./HypaV3Modal/modal-summary-item.svelte";
  import ModalFooter from "./HypaV3Modal/modal-footer.svelte";
  import CategoryManagerModal from "./HypaV3Modal/category-manager-modal.svelte";
  import TagManagerModal from "./HypaV3Modal/tag-manager-modal.svelte";
  import BulkEditActions from "./HypaV3Modal/bulk-edit-actions.svelte";
  import BulkResummaryResult from "./HypaV3Modal/bulk-resummary-result.svelte";
  import Button from "src/lib/UI/GUI/Button.svelte";
  
  import type {
    SummaryItemState,
    ExpandedMessageState,
    SearchState,
    SearchResult,
    BulkResummaryState,
    CategoryManagerState,
    TagManagerState,
    BulkEditState,
    FilterState,
    UIState,
  } from "./HypaV3Modal/types";
  
  import {
    alertConfirmTwice,
    getSummaryCategoryId,
    shouldShowSummary,
    isGuidLike,
    parseSelectionInput,
    translateHypaText,
  } from "./HypaV3Modal/utils";
    import type { OpenAIChat } from "src/ts/process/index.svelte";

  const activeCharacter = $derived(DBState.db.characters[$selectedCharID]);
  const activeChat = $derived(activeCharacter?.chats?.[activeCharacter.chatPage]);
  const hypaV3Data = $derived(activeChat?.hypaV3Data);
  const chatReady = $derived(!!activeChat && !activeChat._placeholder && !!hypaV3Data);
  const loadFailure = $derived(activeChat?._placeholder
    ? $chatLoadFailures.get(`${activeCharacter.chaId}/${activeChat.id}`)
    : undefined);
  let observedChat: typeof activeChat | undefined;
  let memoryChanged = false;
  let isClosing = $state(false);

  $effect(() => {
    const chat = activeChat;
    deepTouch(hypaV3Data);
    if (chat && chat === observedChat && chat.id && !chat._placeholder) {
      trackChatForSave(activeCharacter.chaId, chat.id);
      memoryChanged = true;
    }
    observedChat = chat;
  });

  function retryChatLoad(): void {
    if (activeChat?._placeholder) void changeChar($selectedCharID, { chatId: activeChat.id });
  }

  async function closeModal(): Promise<boolean> {
    if (isClosing) return false;
    isClosing = true;
    try {
      await tick();
      if (memoryChanged && !(await flushSaves({ persistOnDisk: isNodeServer }))) {
        notifyError(language.hypaV3Modal.closeSaveFailed);
        return false;
      }
      $hypaV3ModalOpen = false;
      return true;
    } finally {
      isClosing = false;
    }
  }

  const categories = $derived([
    { id: "", name: language.hypaV3Modal.unclassified },
    ...(hypaV3Data?.categories ?? []).filter(category => category.id !== ""),
  ]);
  const categoryIds = $derived(new Set(categories.map(category => category.id)));

  let summaryItemStateMap = new WeakMap<SerializableSummary, SummaryItemState>();
  let expandedMessageState = $state<ExpandedMessageState>(null);
  let searchState = $state<SearchState>(null);
  let searchBarHeight = $state(0);
  const searchResults = $derived(chatReady && searchState?.query.trim() ? findAllMatches(searchState.query) : []);
  let searchedResults = $state.raw<SearchResult[]>([]);
  let filterSelected = $state(false);
  let bulkResummaryState = $state<BulkResummaryState | null>(null);
  let destroyed = false;
  function clearBulkResummary() {
    bulkResummaryState?.request.abort();
    bulkResummaryState = null;
  }
  onDestroy(() => {
    destroyed = true;
    clearBulkResummary();
  });

  $effect(() => {
    if (bulkResummaryState) getBulkSourceIndices(bulkResummaryState);
  });

  let categoryManagerState = $state<CategoryManagerState>({
    target: null,
    editingCategory: null,
    selectedCategoryFilter: "all",
  });

  let tagManagerState = $state<TagManagerState>({
    target: null,
    editingTag: "",
    editingTagIndex: -1,
  });

  let bulkEditState = $state<BulkEditState>({
    isEnabled: false,
    selectedSummaries: new Set(),
    selectedCategory: "",
    bulkSelectInput: "",
  });
  $effect(() => {
    const categoryId = bulkEditState.selectedCategory;
    if (categoryId && !categoryIds.has(categoryId)) {
      bulkEditState.selectedCategory = "";
    }
  });
  const selectedSummaries = $derived(
    (hypaV3Data?.summaries ?? []).filter((summary, index) =>
      bulkEditState.selectedSummaries.has(summary) && isSummaryVisible(index)
    )
  );
  $effect(() => {
    if (selectedSummaries.length !== bulkEditState.selectedSummaries.size) {
      bulkEditState.selectedSummaries = new Set(selectedSummaries);
    }
  });

  let filterState = $state<FilterState>({
    showImportantOnly: false,
    selectedCategoryFilter: "all",
  });
  const filterChatKey = $derived(!activeChat || activeChat._placeholder
    ? null
    : `${activeCharacter.chaId}|${activeChat.id ?? activeCharacter.chatPage}`);

  let uiState = $state<UIState>({
    collapsedSummaries: new Set(),
    dropdownOpen: false,
  });

  $effect.pre(() => {
    const chat = activeChat;
    hypaV3Data?.summaries?.length;
    filterSelected;
    // Search results are now scoped to visible summaries, so narrowing a filter
    // must invalidate them too — otherwise stale hits keep advancing the counter
    // while nothing moves on screen.
    filterState.showImportantOnly;
    filterState.selectedCategoryFilter;

    untrack(() => {
      if (chat && !chat._placeholder) {
        chat.hypaV3Data ??= {
          summaries: [],
          categories: [{ id: "", name: language.hypaV3Modal.unclassified }],
          lastSelectedSummaries: [],
        };
      }

      expandedMessageState = null;
      searchState = null;
      
      uiState.collapsedSummaries = new Set(hypaV3Data?.summaries.map((_, index) => index));
    });
  });

  $effect.pre(() => {
    const chatKey = filterChatKey;
    untrack(() => {
      categoryManagerState.selectedCategoryFilter = "all";
      filterState.selectedCategoryFilter = "all";
      filterState.showImportantOnly = chatKey !== null && !!hypaV3Data?.summaries?.some(s => s.isImportant);
      filterSelected = false;
      bulkEditState.selectedSummaries = new Set();
      bulkEditState.selectedCategory = "";
      bulkEditState.bulkSelectInput = "";
    });
  });

  function handleToggleSummarySelection(summary: SerializableSummary) {
    const newSelection = new Set(bulkEditState.selectedSummaries);
    if (newSelection.has(summary)) {
      newSelection.delete(summary);
    } else {
      newSelection.add(summary);
    }
    bulkEditState.selectedSummaries = newSelection;
  }

  function handleOpenTagManager(summary: SerializableSummary) {
    tagManagerState.target = { memory: hypaV3Data, summary };
  }

  function handleSearchKeydown(event: KeyboardEvent) {
    if (event.key === "Enter" && !event.isComposing) {
      event.preventDefault();
      performSearch(event.shiftKey);
    }
  }

  function performSearch(backward = false) {
    if (!searchState?.query.trim()) return;

    if (searchedResults !== searchResults) {
      searchedResults = searchResults;
      searchState.currentResultIndex = -1;
    }

    // Navigate to next/previous result
    const result = getNextSearchResult(backward);
    if (result) {
      void navigateToSearchResult(result);
    }
  }

  function findAllMatches(query: string): SearchResult[] {
    const numberedQuery = /^#(\d+)$/.exec(query.trim());
    if (numberedQuery) {
      const summaryIndex = Number(numberedQuery[1]) - 1;
      if (summaryIndex >= 0 && summaryIndex < hypaV3Data.summaries.length && isSummaryVisible(summaryIndex)) {
        return [{ type: "summary", summaryIndex, start: 0, end: 0 }];
      }
      return [];
    }

    const results: SearchResult[] = [];
    const textPattern = new RegExp(query.replace(/[.*+?^$(){}|[\]\\]/g, "\\$&"), "giu");
    const memoQuery = isGuidLike(query) ? query.trim().toLowerCase() : "";

    hypaV3Data.summaries.forEach((summary, summaryIndex) => {
      // Only summaries that pass the active filter are rendered, so a hit in a
      // hidden one can never be scrolled to — it would just advance the result
      // counter while nothing moves on screen.
      if (!isSummaryVisible(summaryIndex)) return;

      for (const match of summary.text.matchAll(textPattern)) {
        results.push({
          type: "summary",
          summaryIndex,
          start: match.index,
          end: match.index + match[0].length,
        });
      }

      // Search in chat memos (if they're GUIDs)
      if (memoQuery) {
        summary.chatMemos.forEach((chatMemo, memoIndex) => {
          if (chatMemo && chatMemo.toLowerCase().includes(memoQuery)) {
            results.push({
              type: "chatmemo",
              summaryIndex,
              memoIndex,
            });
          }
        });
      }
    });

    return results;
  }

  async function resummarizeBulkSelected() {
    if (selectedSummaries.length < 2) return;
    await generateBulkResummary(selectedSummaries.map(summary => ({
      summary,
      text: summary.text,
      chatMemos: [...summary.chatMemos],
    })));
  }

  async function generateBulkResummary(sources: BulkResummaryState["sources"]) {
    clearBulkResummary();
    bulkResummaryState = {
      request: new AbortController(),
      isProcessing: true,
      result: null,
      sources,
      isTranslating: false,
      translation: null,
    };
    const state = bulkResummaryState;
    try {
      const messages: OpenAIChat[] = state.sources.map(({ text }) => ({ role: "user", content: text }));
      const result = await summarize(messages, true, { signal: state.request.signal });
      if (bulkResummaryState === state) state.result = result;
    } catch (error) {
      if (bulkResummaryState !== state) return;
      clearBulkResummary();
      await alertNormalWait(language.hypaV3Modal.rerollFailed + "\n" +
        (error instanceof Error ? error.message : String(error)));
    } finally {
      if (bulkResummaryState === state) state.isProcessing = false;
    }
  }

  function discardStaleBulkResummary() {
    cancelBulkResummary();
    notifyError(language.hypaV3Modal.reSummarizeSourcesChanged);
  }

  function getBulkSourceIndices(state: BulkResummaryState): number[] | null {
    const summaries = hypaV3Data?.summaries ?? [];
    const indices = state.sources.map(({ summary, text, chatMemos }) => {
      if (summary.text !== text || summary.chatMemos.length !== chatMemos.length ||
          summary.chatMemos.some((memo, index) => memo !== chatMemos[index])) return -1;
      return summaries.indexOf(summary);
    });
    if (indices.some(index => index < 0)) {
      untrack(discardStaleBulkResummary);
      return null;
    }
    return indices.sort((a, b) => a - b);
  }

  function applyBulkResummary() {
    const state = bulkResummaryState;
    if (!state?.result?.trim() || state.isProcessing) return;

    const indices = getBulkSourceIndices(state);
    if (!indices) return;
    const summaries = [...hypaV3Data.summaries];
    const [firstIndex, ...rest] = indices;
    summaries[firstIndex] = {
      ...summaries[firstIndex],
      text: state.result,
      chatMemos: [...new Set(state.sources.flatMap(({ chatMemos }) => chatMemos))],
    };
    for (const index of rest.reverse()) summaries.splice(index, 1);

    replaceHypaV3Summaries(hypaV3Data, summaries);
    uiState.collapsedSummaries = new Set(summaries.map((_, index) => index));
    cancelBulkResummary();
  }

  async function rerollBulkResummary() {
    const state = bulkResummaryState;
    if (!state || state.isProcessing || !getBulkSourceIndices(state)) return;
    await generateBulkResummary(state.sources);
  }

  function cancelBulkResummary() {
    clearBulkResummary();
    bulkEditState.selectedSummaries = new Set();
  }

  async function toggleBulkResummaryTranslation(regenerate: boolean = false) {
    const state = bulkResummaryState;
    if (!state?.result || state.isTranslating) return;
    if (state.translation && !regenerate) {
      state.translation = null;
      return;
    }

    state.isTranslating = true;
    state.translation = language.loading;
    try {
      const result = await translateHypaText(state.result, regenerate, state.request.signal);
      if (bulkResummaryState === state) state.translation = result;
    } catch (error) {
      if (bulkResummaryState === state) {
        state.translation = null;
        notifyError(error);
      }
    } finally {
      if (bulkResummaryState === state) state.isTranslating = false;
    }
  }

  async function handleResetData() {
    if (!chatReady) return;
    const chat = activeChat;
    const memory = hypaV3Data;
    const confirmed = await alertConfirmTwice(
      language.hypaV3Modal.resetConfirmMessage,
      language.hypaV3Modal.resetConfirmSecondMessage
    );
    if (!confirmed || destroyed) return;
    if (activeChat !== chat || hypaV3Data !== memory) {
      notifyError(language.hypaV3Modal.resetTargetChanged);
      return;
    }
    cancelBulkResummary();
    chat.hypaV3Data = { summaries: [] };
  }

  function handleToggleBulkEditMode() {
    bulkEditState.isEnabled = !bulkEditState.isEnabled;
    if (!bulkEditState.isEnabled) {
      bulkEditState.selectedSummaries = new Set();
    }
  }

  function handleBulkEditClearSelection() {
    bulkEditState.selectedSummaries = new Set();
  }

  function handleBulkEditUpdateSelectedCategory(categoryId: string) {
    bulkEditState.selectedCategory = categoryId;
  }

  function handleBulkEditUpdateBulkSelectInput(input: string) {
    bulkEditState.bulkSelectInput = input;
  }

  function handleBulkEditApplyCategory() {
    const categoryId = getSummaryCategoryId(bulkEditState.selectedCategory, categoryIds);
    for (const summary of selectedSummaries) {
      summary.categoryId = categoryId || undefined;
    }

    handleBulkEditClearSelection();
  }

  function handleBulkEditToggleImportant() {
    const important = selectedSummaries.some(summary => !summary.isImportant);
    for (const summary of selectedSummaries) summary.isImportant = important;
    handleBulkEditClearSelection();
  }

  function handleBulkEditParseAndSelectSummaries() {
    if (!bulkEditState.bulkSelectInput.trim()) return;
    
    const newSelection = parseSelectionInput(bulkEditState.bulkSelectInput, hypaV3Data.summaries.length);
    const filteredSelection = new Set<SerializableSummary>();
    
    for (const index of newSelection) {
      if (isSummaryVisible(index)) {
        filteredSelection.add(hypaV3Data.summaries[index]);
      }
    }

    bulkEditState.selectedSummaries = filteredSelection;
    bulkEditState.bulkSelectInput = "";
  }

  function handleOpenCategoryManager() {
    categoryManagerState.target = hypaV3Data;
  }

  function handleCategoryFilter(categoryId: string) {
    filterState.selectedCategoryFilter = categoryId;
  }

  function handleToggleCollapse(summaryIndex: number) {
    const newCollapsed = new Set(uiState.collapsedSummaries);
    if (newCollapsed.has(summaryIndex)) {
      newCollapsed.delete(summaryIndex);
    } else {
      newCollapsed.add(summaryIndex);
    }
    uiState.collapsedSummaries = newCollapsed;
  }

  function getNextSearchResult(backward: boolean): SearchResult | null {
    const results = searchResults;
    if (!searchState || results.length === 0) return null;

    let nextIndex: number;

    if (searchState.requestedSearchFromIndex !== -1) {
      const fromSummaryIndex = searchState.requestedSearchFromIndex;

      nextIndex = backward
        ? results.findLastIndex(
            (r) => r.summaryIndex <= fromSummaryIndex
          )
        : results.findIndex(
            (r) => r.summaryIndex >= fromSummaryIndex
          );

      if (nextIndex === -1) {
        nextIndex = backward ? results.length - 1 : 0;
      }

      searchState.requestedSearchFromIndex = -1;
    } else if (searchState.currentResultIndex === -1) {
      nextIndex = backward ? results.length - 1 : 0;
    } else {
      const delta = backward ? -1 : 1;

      nextIndex = (searchState.currentResultIndex + delta + results.length) % results.length;
    }

    searchState.currentResultIndex = nextIndex;
    return results[nextIndex];
  }

  async function navigateToSearchResult(result: SearchResult) {
    const search = searchState;
    if (!search) return;

    if (result.type === "chatmemo" && uiState.collapsedSummaries.has(result.summaryIndex)) {
      handleToggleCollapse(result.summaryIndex);
      await tick();
      if (searchState !== search || searchResults[search.currentResultIndex] !== result) return;
    }

    search.isNavigating = true;

    if (result.type === "summary") {
      const summary = hypaV3Data.summaries[result.summaryIndex];
      const summaryItemState = summaryItemStateMap.get(summary);
      if (result.start === result.end) {
        summaryItemState?.containerRef?.scrollIntoView({ behavior: "instant", block: "start" });
        search.isNavigating = false;
        return;
      }

      // findAllMatches scans every summary, but only visible ones (isSummaryVisible)
      // are rendered and registered in the map — a hit inside a filtered-out summary
      // has no element to scroll to.
      const textarea = summaryItemState?.originalRef;
      if (!textarea) {
        search.isNavigating = false;
        return;
      }

      // Scroll to element
      textarea.scrollIntoView({
        behavior: "instant",
        block: "center",
      });

      // Scroll to query
      textarea.setSelectionRange(result.start, result.end);
      scrollToSelection(textarea);

      // Highlight query on desktop environment
      if (!("ontouchend" in window)) {
        // Make readonly temporarily
        textarea.readOnly = true;
        textarea.focus();
        window.setTimeout(() => {
          textarea.readOnly = false;
          if (searchState === search && document.activeElement === textarea) {
            search.ref?.focus();
          }
        }, 300);
      }
    } else {
      const summary = hypaV3Data.summaries[result.summaryIndex];
      const summaryItemState = summaryItemStateMap.get(summary);
      const button = summaryItemState?.chatMemoRefs?.[result.memoIndex];
      if (!button?.isConnected) {
        search.isNavigating = false;
        return;
      }

      // Scroll to element
      button.scrollIntoView({
        behavior: "instant",
        block: "center",
      });

      // Highlight chatMemo
      button.classList.add("ring-2", "ring-zinc-500");

      // Remove highlight after a short delay
      window.setTimeout(() => {
        button.classList.remove("ring-2", "ring-zinc-500");
      }, 1000);
    }

    search.isNavigating = false;
  }

  function scrollToSelection(textarea: HTMLTextAreaElement) {
    const { selectionStart, selectionEnd } = textarea;

    if (
      selectionStart === null ||
      selectionEnd === null ||
      selectionStart === selectionEnd
    ) {
      return; // Exit if there is no selected text
    }

    // Calculate the text before the selected position based on the textarea's text
    const textBeforeSelection = textarea.value.substring(0, selectionStart);

    // Use a temporary DOM element to calculate the exact position of the selected text
    const tempDiv = document.createElement("div");
    tempDiv.style.position = "absolute";
    tempDiv.style.whiteSpace = "pre-wrap";
    tempDiv.style.overflowWrap = "break-word";
    tempDiv.style.font = window.getComputedStyle(textarea).font;
    tempDiv.style.width = `${textarea.offsetWidth}px`;
    tempDiv.style.visibility = "hidden"; // Set it to be invisible

    tempDiv.textContent = textBeforeSelection;
    document.body.appendChild(tempDiv);

    // Calculate the position of the selected text within the textarea
    const selectionTop = tempDiv.offsetHeight;
    document.body.removeChild(tempDiv);

    // Adjust the scroll so that the selected text is centered on the screen
    textarea.scrollTop = selectionTop - textarea.clientHeight / 2;
  }

  function isSummaryVisible(index: number): boolean {
    const summary = hypaV3Data.summaries[index];
    
    return shouldShowSummary(
      summary,
      filterState.showImportantOnly,
      filterState.selectedCategoryFilter,
      categoryIds,
    ) && (
      !filterSelected ||
      !hypaV3Data.metrics ||
      hypaV3Data.metrics.lastImportantSummaries.includes(index) ||
      hypaV3Data.metrics.lastRecentSummaries.includes(index) ||
      hypaV3Data.metrics.lastSimilarSummaries.includes(index) ||
      hypaV3Data.metrics.lastRandomSummaries.includes(index)
    );
  }

  type DualActionParams = {
    onMainAction?: () => void;
    onAlternativeAction?: () => void;
  };
</script>

<!-- Modal Backdrop -->
<div class="fixed inset-0 z-40 p-1 sm:p-2 bg-black/50">
  <!-- Modal Wrapper -->
  <div class="flex justify-center w-full h-full">
    <!-- Modal Window -->
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="flex flex-col w-full max-w-3xl p-3 rounded-lg sm:p-6 bg-zinc-900 {chatReady && hypaV3Data.summaries.length ? 'h-full' : 'h-fit'}"
      onclick={(e) => {
        e.stopPropagation();
        uiState.dropdownOpen = false;
      }}
    >
      <!-- Header -->
      <ModalHeader
        bind:searchState
        bind:filterImportant={filterState.showImportantOnly}
        bind:dropdownOpen={uiState.dropdownOpen}
        bind:filterSelected
        {bulkEditState}
        {categoryManagerState}
        {chatReady}
        {isClosing}
        onClose={closeModal}
        onResetData={handleResetData}
        onToggleBulkEditMode={handleToggleBulkEditMode}
        onOpenCategoryManager={handleOpenCategoryManager}
      />

      <!-- Scrollable Container -->
      <div
        class="flex flex-col gap-2 overflow-y-auto sm:gap-4"
        style:scroll-padding-top={searchState ? `${searchBarHeight}px` : undefined}
        tabindex="-1"
      >
        {#if !activeChat}
          <p class="p-4 text-center text-zinc-400">{language.selectChatToView}</p>
        {:else if !chatReady}
          {#if loadFailure}
            <div role="alert" class="flex flex-col items-center gap-3 p-4 text-center text-zinc-300">
              <span>{loadFailure === 'missing' ? language.errors.chatBodyMissing : language.errors.chatLoadFailed}</span>
              <Button size="sm" onclick={retryChatLoad}>{language.errors.chatLoadRetry}</Button>
            </div>
          {:else}
            <p role="status" class="p-4 text-center text-zinc-400">{language.loadingChatData}</p>
          {/if}
        {:else if hypaV3Data.summaries.length === 0}
          <div class="p-4 text-center sm:p-3 md:p-4 text-zinc-400">
            {language.hypaV3Modal.noSummariesLabel}
          </div>

          <!-- Search Bar -->
        {:else if searchState}
          <div class="sticky top-0 z-[1] p-2 sm:p-3 bg-zinc-800" bind:offsetHeight={searchBarHeight}>
            <div class="flex items-center gap-2">
              <div class="relative flex items-center flex-1">
                <form
                  class="w-full"
                  onsubmit={(e) => {
                    e.preventDefault();
                    performSearch();
                  }}
                >
                  <input
                    class="w-full px-2 py-2 border rounded-sm sm:px-4 sm:py-3 border-zinc-700 focus:outline-hidden focus:ring-2 focus:ring-zinc-500 text-zinc-200 bg-zinc-900"
                    placeholder={language.hypaV3Modal.searchPlaceholder}
                    bind:this={searchState.ref}
                    bind:value={searchState.query}
                    oninput={() => {
                      if (searchState) {
                        searchState.currentResultIndex = -1;
                      }
                    }}
                    onkeydown={handleSearchKeydown}
                  />
                </form>

                {#if searchState.currentResultIndex >= 0 && searchResults === searchedResults}
                  <span
                    class="absolute right-3 top-1/2 -translate-y-1/2 px-1.5 sm:px-3 py-1 sm:py-2 rounded-sm text-sm font-semibold text-zinc-100 bg-zinc-700/65"
                  >
                    {searchState.currentResultIndex + 1}/{searchResults.length}
                  </span>
                {/if}
              </div>

              <!-- Previous Button -->
              <button
                class="p-2 transition-colors text-zinc-400 hover:text-zinc-200"
                tabindex="-1"
                onclick={() => performSearch(true)}
              >
                <ChevronUpIcon class="w-6 h-6" />
              </button>

              <!-- Next Button -->
              <button
                class="p-2 transition-colors text-zinc-400 hover:text-zinc-200"
                tabindex="-1"
                onclick={() => performSearch()}
              >
                <ChevronDownIcon class="w-6 h-6" />
              </button>
            </div>
          </div>
        {/if}

        <!-- Summaries List -->
        {#each (chatReady ? hypaV3Data.summaries : []) as summary, i (summary)}
          {#if isSummaryVisible(i)}
            <!-- Summary Item  -->
            <ModalSummaryItem
              summaryIndex={i}
              {hypaV3Data}
              {summaryItemStateMap}
              bind:expandedMessageState
              bind:searchState
              {filterSelected}
              {categories}
              {bulkEditState}
              {uiState}
              onToggleSummarySelection={handleToggleSummarySelection}
              onOpenTagManager={handleOpenTagManager}
              onToggleCollapse={handleToggleCollapse}
            />
          {/if}
        {/each}

        <!-- Footer -->
        {#if chatReady}
          <ModalFooter {hypaV3Data} />
        {/if}
      </div>

      <!-- Bulk Resummary Result -->
      {#if chatReady}
        <BulkResummaryResult
          {bulkResummaryState}
          onToggleTranslation={toggleBulkResummaryTranslation}
          onReroll={rerollBulkResummary}
          onApply={applyBulkResummary}
          onCancel={cancelBulkResummary}
        />

        <!-- Bulk Edit Actions -->
        <BulkEditActions
          {bulkEditState}
          {categories}
          showImportantOnly={filterState.showImportantOnly}
          selectedCategoryFilter={filterState.selectedCategoryFilter}
          onResummarize={resummarizeBulkSelected}
          onClearSelection={handleBulkEditClearSelection}
          onUpdateSelectedCategory={handleBulkEditUpdateSelectedCategory}
          onUpdateBulkSelectInput={handleBulkEditUpdateBulkSelectInput}
          onApplyCategory={handleBulkEditApplyCategory}
          onToggleImportant={handleBulkEditToggleImportant}
          onParseAndSelectSummaries={handleBulkEditParseAndSelectSummaries}
        />
      {/if}
    </div>
  </div>
</div>

<!-- Component Modals -->
<CategoryManagerModal
  bind:categoryManagerState
  bind:searchState
  {hypaV3Data}
  {categories}
  {categoryIds}
  {filterState}
  onCategoryFilter={handleCategoryFilter}
/>

<TagManagerModal
  bind:tagManagerState
  {hypaV3Data}
/>
