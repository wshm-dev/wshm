<script lang="ts">
	import type { Snippet } from 'svelte';

	// Top of every page: the browser tab title, the only h1, one optional line
	// of help and the page actions (children) on the right.
	let {
		title,
		tab = title,
		hint,
		children
	}: { title: string; tab?: string; hint?: string; children?: Snippet } = $props();
</script>

<svelte:head>
	<title>{tab} - wshm</title>
</svelte:head>

<div class="mb-4 flex flex-wrap items-end justify-between gap-x-4 gap-y-2">
	<div class="min-w-0">
		<!-- On phones the top bar already shows the page name. -->
		<h1 class="text-xl font-semibold text-foreground max-md:sr-only">{title}</h1>
		{#if hint}<p class="text-sm text-muted-foreground md:mt-1">{hint}</p>{/if}
	</div>
	{@render children?.()}
</div>
