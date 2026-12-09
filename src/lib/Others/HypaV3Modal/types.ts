import type { SerializableHypaV3Data, SerializableSummary } from "src/ts/process/memory/hypav3";
import type { Message } from "src/ts/storage/database.svelte";

export interface SummaryItemState {
  containerRef: HTMLDivElement;
  originalRef: HTMLTextAreaElement;
  translationRef: HTMLTextAreaElement;
  rerolledTranslationRef: HTMLTextAreaElement;
  chatMemoRefs: HTMLButtonElement[];
}

export interface ExpandedMessageState {
  summaryIndex: number;
  selectedChatMemo: string | null;
  translationRequest: AbortController | null;
  translation: string | null;
  translationSource: Promise<Message | null> | null;
  translationRef: HTMLTextAreaElement;
}

export interface SearchState {
  ref: HTMLInputElement;
  query: string;
  currentResultIndex: number;
  requestedSearchFromIndex: number;
  isNavigating: boolean;
}

export type SearchResult = SummarySearchResult | ChatMemoSearchResult;

export interface SummarySearchResult {
  type: "summary";
  summaryIndex: number;
  start: number;
  end: number;
}

export interface ChatMemoSearchResult {
  type: "chatmemo";
  summaryIndex: number;
  memoIndex: number;
}

export interface BulkResummaryState {
    request: AbortController;
    isProcessing: boolean;
    result: string | null;
    sources: { summary: SerializableSummary; text: string; chatMemos: string[] }[];
    isTranslating: boolean;
    translation: string | null;
}

// Category Management Types
export interface Category {
    id: string;
    name: string;
}

export interface CategoryManagerState {
    target: SerializableHypaV3Data | null;
    editingCategory: Category | null;
    selectedCategoryFilter: string;
}

// Tag Management Types
export interface TagManagerState {
    target: { memory: SerializableHypaV3Data; summary: SerializableSummary } | null;
    editingTag: string;
    editingTagIndex: number;
}

// Bulk Edit Types
export interface BulkEditState {
    isEnabled: boolean;
    selectedSummaries: Set<SerializableSummary>;
    selectedCategory: string;
    bulkSelectInput: string;
}

// Filter States
export interface FilterState {
    showImportantOnly: boolean;
    selectedCategoryFilter: string;
}

// UI States
export interface UIState {
    collapsedSummaries: Set<number>;
    dropdownOpen: boolean;
}

export const DISPLAY_MODE = {
  All: "All",
  Range: "Range",
  Recent: "Recent",
} as const;

export type DisplayMode = (typeof DISPLAY_MODE)[keyof typeof DISPLAY_MODE];
