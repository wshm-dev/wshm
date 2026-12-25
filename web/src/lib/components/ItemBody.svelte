<script lang="ts">
	import { fetchIssuesByNumber, fetchPullsByNumber, type Issue, type PullRequest } from '$lib/api';
	import { itemHref } from '$lib/items';
	import { t } from '$lib/i18n';
	import IssueDetail from './IssueDetail.svelte';
	import LoadError from './LoadError.svelte';
	import PrDetail from './PrDetail.svelte';

	/** Loads one issue or PR and shows it, or says why it cannot. `item` gives
	 *  the loaded row back to the caller, for its title. */
	let {
		kind,
		number,
		repo = null,
		item = $bindable(null)
	}: {
		kind: 'issue' | 'pr';
		number: number;
		repo?: string | null;
		item?: Issue | PullRequest | null;
	} = $props();

	let error: string | null = $state(null);
	/** Repos that all have this number, when none was asked for. */
	let choices: string[] = $state([]);

	let token = 0;
	async function load() {
		const mine = ++token;
		item = null;
		error = null;
		choices = [];
		try {
			const found = await (kind === 'pr' ? fetchPullsByNumber : fetchIssuesByNumber)(number, repo);
			if (mine !== token) return;
			if (found.length === 0) error = `#${number}: ${$t('item.notFound')}`;
			else if (found.length === 1) item = found[0];
			else choices = found.map((i) => i.repo);
		} catch (e) {
			if (mine === token) error = e instanceof Error ? e.message : String(e);
		}
	}
	$effect(() => {
		void [kind, number, repo];
		load();
	});
</script>

{#if error}
	<LoadError message={error} onretry={load} />
{:else if choices.length > 0}
	<p class="mb-2 text-sm text-muted-foreground">{$t('item.choose')}</p>
	<ul class="space-y-1 text-sm">
		{#each choices as slug (slug)}
			<li><a href={itemHref({ kind, number, repo: slug })} class="text-primary hover:underline">{slug} #{number}</a></li>
		{/each}
	</ul>
{:else if !item}
	<p class="text-sm text-muted-foreground">{$t('common.loading')}</p>
{:else if kind === 'pr'}
	<PrDetail pr={item as PullRequest} />
{:else}
	<IssueDetail issue={item as Issue} />
{/if}
