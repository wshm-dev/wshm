<script lang="ts">
	import { page } from '$app/state';
	import { fetchPull, type PullRequest } from '$lib/api';
	import { itemRef } from '$lib/stores';
	import * as Card from '$lib/components/ui/card';
	import PrDetail from '$lib/components/PrDetail.svelte';
	import RunGraph from '$lib/components/RunGraph.svelte';

	let pr: PullRequest | null = $state(null);
	let error: string | null = $state(null);
	let id = $derived(Number(page.params.id));

	// Not onMount: the command palette goes from one item to another.
	$effect(() => {
		const n = id;
		pr = null;
		error = null;
		fetchPull(n)
			.then((found) => {
				if (n !== id) return;
				pr = found;
				if (!found) error = `PR #${n} not found`;
			})
			.catch((e) => {
				if (n === id) error = e instanceof Error ? e.message : 'Failed to load';
			});
	});
</script>

<svelte:head>
	<title>PR #{id} - wshm</title>
</svelte:head>

<div class="mb-4">
	<a href="/prs" class="text-sm text-primary hover:underline">← Back to Pull Requests</a>
</div>

{#if error}
	<Card.Root><Card.Content><p class="text-red-600 dark:text-red-400">{error}</p></Card.Content></Card.Root>
{:else if pr}
	<div class="mb-4">
		<h1 class="text-xl font-semibold text-foreground">
			<span class="mono text-muted-foreground">{$itemRef(pr.number, 'pr', pr.repo)}</span> {pr.title}
		</h1>
	</div>
	<PrDetail {pr} />
	<RunGraph repo={pr.repo} kind="pr" number={pr.number} />
{:else}
	<p class="text-muted-foreground">Loading...</p>
{/if}
