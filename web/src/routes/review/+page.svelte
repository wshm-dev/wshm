<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo, itemRef } from '$lib/stores';
	import { fetchReviews, type ReviewEntry } from '$lib/api';
	import { itemHref } from '$lib/items';
	import { multiSort, type SortColumn } from '$lib/sort';
	import { applyFilters, distinctValues } from '$lib/filter';
	import { onFilterChange } from '$lib/filter.svelte';
	import { ciState } from '$lib/ci';
	import { paginate, totalPages } from '$lib/paginate';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import FilterInput from '$lib/components/FilterInput.svelte';
	import SortHeader from '$lib/components/SortHeader.svelte';
	import * as Table from '$lib/components/ui/table';
	import { Badge } from '$lib/components/ui/badge';
	import CiBadge from '$lib/components/CiBadge.svelte';
	import FilterSelect from '$lib/components/FilterSelect.svelte';
	import QuickFilters from '$lib/components/QuickFilters.svelte';
	import type { QuickChip } from '$lib/filter';
	import { t } from '$lib/i18n';

	let reviews: ReviewEntry[] = $state([]);
	let error: string | null = $state(null);
	let sortColumns: SortColumn[] = $state([{ key: 'reviewed_at', asc: false }]);
	let filters: Record<string, string> = $state({
		pr_number: '', title: '', findings: '', posted: '', ci: ''
	});
	let expanded: Set<string> = $state(new Set());

	function rowKey(r: ReviewEntry): string {
		return `${r.repo}#${r.pr_number}`;
	}

	function toggleExpand(r: ReviewEntry) {
		const key = rowKey(r);
		const next = new Set(expanded);
		if (next.has(key)) {
			next.delete(key);
		} else {
			next.add(key);
		}
		expanded = next;
	}

	// Derived facets for filtering: worst finding severity and posting state.
	let enriched = $derived(reviews.map((r) => ({
		...r,
		findings: r.stats.errors > 0 ? 'errors' : r.stats.warnings > 0 ? 'warnings' : r.stats.infos > 0 ? 'infos' : 'clean',
		posted: r.posted_to_github ? 'posted' : 'web only',
		ci: ciState(r.ci_status)
	})));

	let filtered = $derived(applyFilters(enriched, {
		pr_number: filters.pr_number,
		title: filters.title,
		findings: filters.findings,
		posted: filters.posted,
		ci: filters.ci
	}));

	let findingsOptions = $derived(distinctValues(enriched, 'findings'));
	let postedOptions = $derived(distinctValues(enriched, 'posted'));
	let ciOptions = $derived(distinctValues(enriched, 'ci'));

	let sorted = $derived(multiSort(filtered, sortColumns));

	const chip = (label: string, patch: Record<string, string>): QuickChip =>
		({ label, patch, count: applyFilters(enriched, patch).length });
	let chips: QuickChip[] = $derived([
		chip('Errors', { findings: '=errors' }),
		chip('Warnings', { findings: '=warnings' }),
		chip('Clean', { findings: '=clean' }),
		chip('Web only', { posted: '=web only' }),
		chip('Posted to GitHub', { posted: '=posted' })
	]);
	let page = $state(0);
	let pages = $derived(totalPages(sorted.length));
	let paged = $derived(paginate(sorted, page));

	async function load() {
		page = 0;
		try {
			error = null;
			reviews = await fetchReviews();
		} catch (e) {
			error = e instanceof Error ? e.message : 'Failed to load reviews';
		}
	}

	onFilterChange(() => filters, () => (page = 0));

	onMount(() => {
		// subscribe() calls back at once: this is also the first load.
		const unsub = selectedRepo.subscribe(() => { load(); });
		return unsub;
	});

	function severityClass(severity: string): string {
		if (severity === 'error') return 'border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400';
		if (severity === 'warning') return 'border-yellow-500/30 bg-yellow-500/15 text-yellow-600 dark:text-yellow-400';
		return 'border-blue-500/30 bg-blue-500/15 text-blue-600 dark:text-blue-400';
	}
</script>

<svelte:head>
	<title>wshm - Code Review</title>
</svelte:head>

	<div class="mb-6">
		<h2 class="text-xl font-semibold text-foreground mb-1">Code Reviews</h2>
		<p class="text-sm text-muted-foreground">AI-powered inline code review results for pull requests</p>
	</div>

	{#if error}
		<LoadError message={error} onretry={load} />
	{:else if reviews.length === 0}
		<div class="rounded-lg border bg-card p-10 text-center">
			<EmptyState>
				<p class="text-muted-foreground">No code reviews yet. Enable "Review PRs" for a repo in Settings, or run <code class="bg-muted/40 px-2 py-1 rounded text-xs">wshm review --pr N --apply</code> to generate one.</p>
			</EmptyState>
		</div>
	{:else}
		<QuickFilters {chips} bind:filters />
		<div class="rounded-lg border">
			<Table.Root class="w-full min-w-4xl table-fixed">
				<Table.Header class="text-xs uppercase text-muted-foreground">
					<Table.Row>
						<SortHeader by="pr_number" label="PR" bind:columns={sortColumns} class="w-[70px]" />
						<SortHeader by="title" label="Title" bind:columns={sortColumns} />
						<SortHeader by="findings" label="Findings" bind:columns={sortColumns} class="w-[170px]" />
						<SortHeader by="posted" label="Posted" bind:columns={sortColumns} class="w-[90px]" />
						<SortHeader by="ci" label="CI" bind:columns={sortColumns} class="w-[90px]" />
						<Table.Head class="px-2 py-1.5 w-[130px]">Branch</Table.Head>
						<SortHeader by="reviewed_at" label="Reviewed" bind:columns={sortColumns} class="w-[100px]" />
					</Table.Row>
				</Table.Header>
				<Table.Body>
					<Table.Row>
						<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.pr_number} label="PR" placeholder="#" /></Table.Cell>
						<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.title} label="Title" /></Table.Cell>
						<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.findings} label="Findings" options={findingsOptions} /></Table.Cell>
						<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.posted} label="Posted" options={postedOptions} /></Table.Cell>
						<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.ci} label="CI" options={ciOptions} /></Table.Cell>
						<Table.Cell class="px-2 py-1"></Table.Cell>
						<Table.Cell class="px-2 py-1"></Table.Cell>
					</Table.Row>
					{#each paged as r}
						<Table.Row class="cursor-pointer" onclick={() => toggleExpand(r)}>
							<Table.Cell class="px-2 py-1.5 font-mono text-primary">
								<a href={itemHref({ kind: 'pr', number: r.pr_number, repo: r.repo })} class="hover:underline" onclick={(e) => e.stopPropagation()}>{$itemRef(r.pr_number, 'pr', r.repo)}</a>
							</Table.Cell>
							<Table.Cell class="px-2 py-1.5 overflow-hidden">
								<button type="button" aria-expanded={expanded.has(rowKey(r))} class="block w-full cursor-pointer truncate text-left hover:underline">{r.title}</button>
								{#if r.summary}
									<div class="text-xs text-muted-foreground mt-1 truncate">{r.summary}</div>
								{/if}
							</Table.Cell>
							<Table.Cell>
								<div class="flex gap-1">
									{#if r.stats.errors > 0}
										<Badge variant="outline" class={severityClass('error')}>{r.stats.errors} err</Badge>
									{/if}
									{#if r.stats.warnings > 0}
										<Badge variant="outline" class={severityClass('warning')}>{r.stats.warnings} warn</Badge>
									{/if}
									{#if r.stats.infos > 0}
										<Badge variant="outline" class={severityClass('info')}>{r.stats.infos} info</Badge>
									{/if}
									{#if r.stats.errors === 0 && r.stats.warnings === 0 && r.stats.infos === 0}
										<span class="text-xs text-muted-foreground">clean</span>
									{/if}
								</div>
							</Table.Cell>
							<Table.Cell>
								{#if r.posted_to_github}
									<Badge variant="secondary">posted</Badge>
								{:else}
									<span class="text-xs text-muted-foreground">web only</span>
								{/if}
							</Table.Cell>
							<Table.Cell>
								<CiBadge status={r.ci_status} />
							</Table.Cell>
							<Table.Cell class="truncate text-xs text-muted-foreground font-mono" title={r.head_ref}>{r.head_ref ?? ''}</Table.Cell>
							<Table.Cell class="text-xs text-muted-foreground">{r.reviewed_at?.slice(0, 10) ?? ''}</Table.Cell>
						</Table.Row>
						{#if expanded.has(rowKey(r))}
							<Table.Row>
								<Table.Cell colspan={7} class="bg-muted/20 whitespace-normal break-words">
									{#if r.comments.length === 0}
										<p class="text-xs text-muted-foreground py-2">No inline findings.</p>
									{:else}
										<div class="flex flex-col gap-2 py-2">
											{#each r.comments as c}
												<div class="rounded border bg-card p-2 text-xs">
													<div class="flex items-center gap-2 mb-1">
														<Badge variant="outline" class={severityClass(c.severity)}>{c.severity}</Badge>
														<Badge variant="secondary">{c.category}</Badge>
														<span class="font-mono text-muted-foreground">{c.path}:{c.line}</span>
													</div>
													<p class="text-foreground">{c.body}</p>
													{#if c.suggestion}
														<pre class="mt-1 bg-muted/40 rounded p-2 overflow-x-auto">{c.suggestion}</pre>
													{/if}
												</div>
											{/each}
										</div>
									{/if}
								</Table.Cell>
							</Table.Row>
						{/if}
					{:else}
						<Table.Row>
							<Table.Cell colspan={7} class="py-8 text-center text-muted-foreground">{$t('empty.noMatch')}</Table.Cell>
						</Table.Row>
					{/each}
				</Table.Body>
			</Table.Root>
		</div>

		{#if pages > 1}
			<div class="flex justify-center gap-2 mt-4">
				<button disabled={page === 0} onclick={() => page--} aria-label={$t('common.previousPage')} class="px-3 py-1 text-xs rounded bg-muted disabled:opacity-40">&laquo;</button>
				<span class="text-xs text-muted-foreground py-1">{page + 1} / {pages}</span>
				<button disabled={page >= pages - 1} onclick={() => page++} aria-label={$t('common.nextPage')} class="px-3 py-1 text-xs rounded bg-muted disabled:opacity-40">&raquo;</button>
			</div>
		{/if}
	{/if}
