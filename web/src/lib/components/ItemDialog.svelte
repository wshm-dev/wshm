<script lang="ts">
	import type { Issue, PullRequest } from '$lib/api';
	import { itemHref, type ItemTarget } from '$lib/items';
	import { itemRef } from '$lib/stores';
	import { t } from '$lib/i18n';
	import * as Dialog from '$lib/components/ui/dialog';
	import ItemBody from './ItemBody.svelte';

	/** Details of the issue or PR of a list row: set `target` to open it. */
	let { target = $bindable() }: { target: ItemTarget | null } = $props();

	// Keeps the content in place while the closing animation runs.
	let shown: ItemTarget | null = $state(null);
	$effect.pre(() => {
		if (target) shown = target;
	});
	let item: Issue | PullRequest | null = $state(null);
</script>

<Dialog.Root bind:open={() => target !== null, (open) => { if (!open) target = null; }}>
	<Dialog.Content class="max-h-[85vh] overflow-y-auto sm:max-w-[80vw]">
		{#if shown}
			<Dialog.Header>
				<Dialog.Title class="flex w-full items-center gap-3 pr-8 text-base font-semibold">
					<span class="mono text-sm font-normal text-muted-foreground">{$itemRef(shown.number, shown.kind, shown.repo)}</span>
					<span class="truncate">{item?.title ?? shown.title ?? ''}</span>
				</Dialog.Title>
			</Dialog.Header>
			<div class="min-w-0">
				<ItemBody kind={shown.kind} number={shown.number} repo={shown.repo} bind:item />
			</div>
			<div class="text-right">
				<a href={itemHref(shown)} class="text-xs text-primary hover:underline">{$t('item.openPage')} →</a>
			</div>
		{/if}
	</Dialog.Content>
</Dialog.Root>
