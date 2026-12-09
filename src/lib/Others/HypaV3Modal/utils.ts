import { get } from "svelte/store";
import { processScriptFull, risuChatParser } from "src/ts/process/scripts";
import { type Message } from "src/ts/storage/database.svelte";
import { alertConfirm } from "src/ts/alert";
import { DBState, selectedCharID } from "src/ts/stores.svelte";
import { language } from "src/lang";
import { translateHTML } from "src/ts/translator/translator";
import type { SerializableSummary } from "src/ts/process/memory/hypav3";

export function translateHypaText(text: string, regenerate: boolean, signal?: AbortSignal): Promise<string> {
  const char = DBState.db.characters[get(selectedCharID)];
  return translateHTML(text, false, "", -1, regenerate, {
    char,
    chat: char?.chats?.[char.chatPage],
    signal,
    throwOnFailure: true,
  });
}

export async function alertConfirmTwice(
  firstMessage: string,
  secondMessage: string
): Promise<boolean> {
  return (
    (await alertConfirm(firstMessage)) && (await alertConfirm(secondMessage))
  );
}

export type DualActionParams = {
  onMainAction?: () => void;
  onAlternativeAction?: () => void;
};

export function handleDualAction(
  element: HTMLElement,
  params: DualActionParams = {}
) {
  const DOUBLE_TAP_DELAY = 300;

  const state = {
    lastTap: 0,
    tapTimeout: null,
  };

  const handleTouch = (event: TouchEvent) => {
    const currentTime = new Date().getTime();
    const tapLength = currentTime - state.lastTap;

    if (tapLength < DOUBLE_TAP_DELAY && tapLength > 0) {
      // Double tap detected
      event.preventDefault();
      window.clearTimeout(state.tapTimeout); // Cancel the first tap timeout
      params.onAlternativeAction?.();
      state.lastTap = 0; // Reset state
    } else {
      state.lastTap = currentTime; // First tap
      // Delayed single tap execution
      state.tapTimeout = window.setTimeout(() => {
        if (state.lastTap === currentTime) {
          // If no double tap occurred
          params.onMainAction?.();
        }
      }, DOUBLE_TAP_DELAY);
    }
  };

  const handleClick = (event: MouseEvent) => {
    if (event.shiftKey) {
      params.onAlternativeAction?.();
    } else {
      params.onMainAction?.();
    }
  };

  if ("ontouchend" in window) {
    // Mobile environment
    element.addEventListener("touchend", handleTouch);
  } else {
    // Desktop environment
    element.addEventListener("click", handleClick);
  }

  return {
    destroy() {
      if ("ontouchend" in window) {
        element.removeEventListener("touchend", handleTouch);
      } else {
        element.removeEventListener("click", handleClick);
      }

      window.clearTimeout(state.tapTimeout); // Cleanup timeout
    },
    update(newParams: DualActionParams) {
      params = newParams;
    },
  };
}

export function getFirstMessage(): string | null {
  const char = DBState.db.characters[get(selectedCharID)];
  const chat = char.chats[DBState.db.characters[get(selectedCharID)].chatPage];

  return chat.fmIndex === -1
    ? char.firstMessage
    : char.alternateGreetings?.[chat.fmIndex]
    ? char.alternateGreetings[chat.fmIndex]
    : null;
}

// CBS macros are always evaluated. Gating them on the preset toggle made the modal
// show raw {{char}}/{{user}} text and — worse — feed that unparsed text back on
// reroll, while the summarization pipeline itself always parses. Only the regex
// scripts follow the toggle here, since that is what the setting names.
// runVar is deliberately not passed, so setvar/addvar cannot write chat variables
// from a preview.
export async function processMessageForPreview(
  msg: Message,
  msgIndex: number = -1,
  applyRegexScripts: boolean = false
): Promise<Message> {
  const char = DBState.db.characters[get(selectedCharID)];
  const parsed: string = risuChatParser(msg.data, {
    chara: char,
    role: msg.role,
  });

  if (!applyRegexScripts) {
    return {
      ...msg,
      data: parsed,
    };
  }

  const newData: string = (
    await processScriptFull(char, parsed, "editprocess", msgIndex, {
      chatRole: msg.role,
    })
  ).data;

  return {
    ...msg,
    data: newData,
  };
}

export function getCategoryName(categoryId: string | undefined, categories: any[]): string {
  const category = categories.find(c => c.id === (categoryId || ""));
  return category?.name || language.hypaV3Modal.unclassified;
}

export function createCategoryId(): string {
  return `cat_${Date.now()}`;
}

export function getSummaryCategoryId(categoryId: string | undefined, categoryIds: ReadonlySet<string>): string {
  const id = categoryId ?? "";
  return categoryIds.has(id) ? id : "";
}

export function shouldShowSummary(
  summary: SerializableSummary,
  showImportantOnly: boolean,
  selectedCategoryFilter: string,
  categoryIds: ReadonlySet<string>,
): boolean {
  return (!showImportantOnly || !!summary.isImportant) &&
    (selectedCategoryFilter === "all" || getSummaryCategoryId(summary.categoryId, categoryIds) === selectedCategoryFilter);
}

export function isGuidLike(str: string): boolean {
  const strTrimed = str.trim();
  if (strTrimed.length < 4) return false;
  return /^[0-9a-f]{4,12}(-[0-9a-f]{4,12}){0,4}-?$/i.test(strTrimed);
}

export function parseSelectionInput(input: string, totalCount: number): Set<number> {
  const selection = new Set<number>();
  for (const part of input.split(",")) {
    const match = /^\s*(\d+)(?:\s*-\s*(\d+))?\s*$/.exec(part);
    if (!match) continue;

    const start = Math.max(1, Number(match[1]));
    const end = Math.min(totalCount, Number(match[2] ?? match[1]));
    for (let position = start; position <= end; position++) {
      selection.add(position - 1);
    }
  }
  return selection;
}
