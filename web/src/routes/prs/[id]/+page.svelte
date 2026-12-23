<script lang="ts">
	import { page } from '$app/state';
	import type { PullRequest } from '$lib/api';
	import { itemRef } from '$lib/stores';
	import ItemBody from '$lib/components/ItemBody.svelte';
	import RunGraph from '$lib/components/RunGraph.svelte';

	let pr: PullRequest | null = $state(null);
	let id = $derived(Number(page.params.id));
	let repo = $derived(page.url.searchParams.get('repo'));
</script>

<svelte:head>
	<title>wshm - PR #{id}</title>
</svelte:head>

<div class="mb-4">
	<a href="/prs" class="text-sm text-primary hover:underline">← Back to Pull Requests</a>
</div>

{#if pr}
	<div class="mb-4">
		<h2 class="text-xl font-semibold text-foreground">
			<span class="mono text-muted-foreground">{$itemRef(pr.number, 'pr', pr.repo)}</span> {pr.title}
		</h2>
	</div>
{/if}
<ItemBody kind="pr" number={id} {repo} bind:item={pr} />
{#if pr}
	<RunGraph repo={pr.repo} kind="pr" number={pr.number} />
{/if}
