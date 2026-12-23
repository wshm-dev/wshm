<script lang="ts">
	import type { Snippet } from 'svelte';
	import { mergeProps } from 'bits-ui';
	import { itemHref, type ItemTarget } from '$lib/items';
	import * as Tooltip from '$lib/components/ui/tooltip';

	/** Title of an issue or PR in a list whose rows open it on click. The link
	 *  makes the row reachable with the keyboard, and Ctrl/Cmd+click opens the
	 *  page in a new tab. `children` replaces the title. The color is forced:
	 *  app.css paints every link blue. */
	let { item, children }: { item: ItemTarget; children?: Snippet } = $props();

	function onclick(e: MouseEvent) {
		if (e.metaKey || e.ctrlKey || e.shiftKey) e.stopPropagation();
		// The click goes on to the row, which opens the details in place.
		else e.preventDefault();
	}
</script>

{#if children}
	<a href={itemHref(item)} {onclick} class="text-foreground! hover:underline">{@render children()}</a>
{:else}
	<Tooltip.Provider>
		<Tooltip.Root>
			<Tooltip.Trigger>
				{#snippet child({ props })}
					<a {...mergeProps(props, { onclick })} href={itemHref(item)} class="block truncate text-foreground! hover:underline">{item.title}</a>
				{/snippet}
			</Tooltip.Trigger>
			<Tooltip.Content class="max-w-sm text-xs leading-snug">{item.title}</Tooltip.Content>
		</Tooltip.Root>
	</Tooltip.Provider>
{/if}
