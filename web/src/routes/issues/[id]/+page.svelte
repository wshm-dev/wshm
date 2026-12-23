<script lang="ts">
	import { page } from '$app/state';
	import type { Issue } from '$lib/api';
	import ItemBody from '$lib/components/ItemBody.svelte';
	import RunGraph from '$lib/components/RunGraph.svelte';

	let issue: Issue | null = $state(null);
	let id = $derived(Number(page.params.id));
	let repo = $derived(page.url.searchParams.get('repo'));
</script>

<svelte:head>
	<title>wshm - Issue #{id}</title>
</svelte:head>

<div class="mb-4">
	<a href="/issues" class="text-sm text-primary hover:underline">← Back to Issues</a>
</div>

{#if issue}
	<div class="mb-4">
		<h2 class="text-xl font-semibold text-foreground">
			<span class="mono text-muted-foreground">#{issue.number}</span> {issue.title}
		</h2>
	</div>
{/if}
<ItemBody kind="issue" number={id} {repo} bind:item={issue} />
{#if issue}
	<RunGraph repo={issue.repo} kind="issue" number={issue.number} />
{/if}
