<script lang="ts">
  import { AlertTriangle, SaveIcon } from "@lucide/svelte";
  import { flushSaves, saving } from "src/ts/globalApi.svelte";
  import { DBState } from "src/ts/stores.svelte";
  import { isNodeServer } from "src/ts/platform";
  import { language } from "src/lang";

  let retrying = $state(false)

  async function retrySave() {
    retrying = true
    try {
      await flushSaves({ persistOnDisk: isNodeServer })
    } finally {
      retrying = false
    }
  }
</script>

{#if saving.writeFailed || saving.diskFlushFailed || retrying}
  <div class="absolute bottom-24 right-3 z-40 flex max-w-[calc(100%_-_1.5rem)] items-center gap-2 rounded-md border border-draculared bg-bgcolor px-3 py-2 text-sm text-textcolor shadow-md">
    <AlertTriangle size={16} class="shrink-0 text-draculared" aria-hidden="true" />
    <span role="status">{retrying ? language.requestStatus.retrying : language.errors.persistFailureTitle}</span>
    <button type="button" class="shrink-0 underline disabled:opacity-50" disabled={retrying} onclick={retrySave}>
      {language.errors.chatLoadRetry}
    </button>
  </div>
{:else if DBState?.db?.showSavingIcon && saving.state}
  <div
    class="absolute top-3 right-3 z-10 text-white p-2 rounded-sm bg-linear-to-br from-blue-500 to-purple-800 saving-animation pointer-events-none opacity-15"
  >
    <SaveIcon size={24} />
  </div>
{/if}
