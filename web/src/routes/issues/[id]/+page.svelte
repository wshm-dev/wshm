<script lang="ts">
	import { page } from '$app/state';
	import { fetchIssue, type Issue } from '$lib/api';
	import * as Card from '$lib/components/ui/card';
	import IssueDetail from '$lib/components/IssueDetail.svelte';
	import RunGraph from '$lib/components/RunGraph.svelte';

	let issue: Issue | null = $state(null);
	let error: string | null = $state(null);
	let id = $derived(Number(page.params.id));

	// Not onMount: the command palette goes from one item to another.
	$effect(() => {
		const n = id;
		issue = null;
		error = null;
		fetchIssue(n)
			.then((found) => {
				if (n !== id) return;
				issue = found;
				if (!found) error = `Issue #${n} not found`;
			})
			.catch((e) => {
				if (n === id) error = e instanceof Error ? e.message : 'Failed to load';
			});
	});
</script>

<svelte:head>
	<title>Issue #{id} - wshm</title>
</svelte:head>

<div class="mb-4">
	<a href="/issues" class="text-sm text-primary hover:underline">← Back to Issues</a>
</div>

{#if error}
	<Card.Root><Card.Content><p class="text-red-600 dark:text-red-400">{error}</p></Card.Content></Card.Root>
{:else if issue}
	<div class="mb-4">
		<h1 class="text-xl font-semibold text-foreground">
			<span class="mono text-muted-foreground">#{issue.number}</span> {issue.title}
		</h1>
	</div>
	<IssueDetail {issue} />
	<RunGraph repo={issue.repo} kind="issue" number={issue.number} />
{:else}
	<p class="text-muted-foreground">Loading...</p>
{/if}
