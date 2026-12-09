<script lang="ts">
  interface Props {
    isDisabled?: boolean;
    onClick: () => void;
    label?: string;
    children?: import('svelte').Snippet;
  }

  let { isDisabled = false, onClick, label, children }: Props = $props();
</script>

<button
  aria-label={label}
  disabled={isDisabled}
  onclick={onClick}
  class="flex h-[56px] w-[56px] cursor-pointer select-none items-center justify-center
   transition-colors rounded-full
   border border-textcolor2 text-gray-300
   hover:border-gray-300 
   {isDisabled ? 'cursor-not-allowed!' : ''}"
>
  {@render children?.()}
</button>
