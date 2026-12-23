<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo } from '$lib/stores';
	import { fetchTriage, type TriageResult } from '$lib/api';
	import { itemHref } from '$lib/items';
	import { timeAgo, exactTime } from '$lib/time';
	import { multiSort, type SortColumn } from '$lib/sort';
	import { applyFilters, distinctValues } from '$lib/filter';
	import { onFilterChange } from '$lib/filter.svelte';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import FilterInput from '$lib/components/FilterInput.svelte';
	import SortHeader from '$lib/components/SortHeader.svelte';
	import { Badge } from '$lib/components/ui/badge';
	import * as Table from '$lib/components/ui/table';
	import * as Tooltip from '$lib/components/ui/tooltip';
	import LevelBadge from '$lib/components/LevelBadge.svelte';
	import TablePagination from '$lib/components/TablePagination.svelte';
	import FilterSelect from '$lib/components/FilterSelect.svelte';

	const PAGE_KEY = 'wshm.pageSize.triage';
	function readStoredLimit(): number {
		try {
			const raw = localStorage.getItem(PAGE_KEY);
			const n = raw ? Number(raw) : NaN;
			return Number.isFinite(n) && n > 0 ? n : 50;
		} catch {
			return 50;
		}
	}

	let results: TriageResult[] = $state([]);
	let error: string | null = $state(null);
	// True until the first fetch settles - stops the empty-state text from
	// flashing "No results" while the list is still loading.
	let loading = $state(true);
	let sortColumns: SortColumn[] = $state([{ key: 'issue_number', asc: true }]);
	let filters: Record<string, string> = $state({
		issue_number: '', category: '', confidence: '', priority: '', acted_at: ''
	});

	let enriched = $derived(results.map(r => ({
		...r,
		confidence_pct: Math.round(r.confidence * 100)
	})));

	let filtered = $derived(applyFilters(enriched, {
		issue_number: filters.issue_number,
		category: filters.category,
		confidence_pct: filters.confidence,
		priority: filters.priority,
		acted_at: filters.acted_at
	}));

	let sorted = $derived(multiSort(filtered, sortColumns));

	let categoryOptions = $derived(distinctValues(results, 'category'));
	let priorityOptions = $derived(distinctValues(results, 'priority'));
	let pageLimit = $state(readStoredLimit());
	let pageOffset = $state(0);
	let total = $state(0);

	// Race guard against repo-switch overwrites. See issues page for context.
	let loadToken = 0;
	async function load() {
		const myToken = ++loadToken;
		try {
			error = null;
			const data = await fetchTriage({ limit: pageLimit, offset: pageOffset });
			if (myToken !== loadToken) return;
			results = data.items;
			total = data.total;
			pageLimit = data.limit;
			pageOffset = data.offset;
		} catch (e) {
			if (myToken !== loadToken) return;
			error = e instanceof Error ? e.message : 'Failed to load triage results';
		} finally {
			if (myToken === loadToken) loading = false;
		}
	}

	function onPageChange(next: { limit: number; offset: number }) {
		pageLimit = next.limit;
		pageOffset = next.offset;
		load();
	}

	onFilterChange(() => filters, () => {
		if (pageOffset > 0) onPageChange({ limit: pageLimit, offset: 0 });
	});

	onMount(() => {
		// subscribe() calls back at once: this is also the first load.
		const unsub = selectedRepo.subscribe(() => { pageOffset = 0; load(); });
		return unsub;
	});

	function categoryBadge(cat: string): { variant: 'outline' | 'secondary'; class: string } {
		if (cat === 'bug') return { variant: 'outline', class: 'border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400' };
		if (cat === 'feature') return { variant: 'outline', class: 'bg-primary/15 text-primary' };
		if (cat === 'needs-info') return { variant: 'outline', class: 'border-yellow-500/30 bg-yellow-500/15 text-yellow-600 dark:text-yellow-400' };
		return { variant: 'secondary', class: '' };
	}

	function confidenceColor(conf: number): string {
		if (conf >= 0.85) return 'text-green-600 dark:text-green-400';
		if (conf >= 0.6) return 'text-yellow-600 dark:text-yellow-400';
		return 'text-red-600 dark:text-red-400';
	}
</script>

<svelte:head>
	<title>wshm - Triage</title>
</svelte:head>

<div class="mb-6">
	<h2 class="text-xl font-semibold text-foreground mb-1">Triage Results</h2>
	<p class="text-sm text-muted-foreground">AI classification results for issues</p>
</div>

{#if error}
	<LoadError message={error} onretry={load} />
{:else}
	<div class="rounded-lg border">
		<Table.Root class="w-full min-w-2xl table-fixed">
			<Table.Header class="text-xs uppercase text-muted-foreground">
				<Table.Row>
					<SortHeader by="issue_number" label="Issue" bind:columns={sortColumns} class="w-[70px]" />
					<SortHeader by="category" label="Category" bind:columns={sortColumns} class="w-[100px]" />
					<SortHeader by="confidence_pct" label="Confidence" bind:columns={sortColumns} class="w-[100px]" />
					<SortHeader by="priority" label="Priority" bind:columns={sortColumns} class="w-[90px]" />
					<Table.Head class="px-2 py-1.5">Summary</Table.Head>
					<SortHeader by="acted_at" label="Acted At" bind:columns={sortColumns} class="w-[110px]" />
				</Table.Row>
			</Table.Header>
			<Table.Body>
				<Table.Row>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.issue_number} label="Issue" placeholder="#" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.category} label="Category" options={categoryOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.confidence} label="Confidence" placeholder=">85" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.priority} label="Priority" options={priorityOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.acted_at} label="Acted at" placeholder="YYYY-MM-DD" /></Table.Cell>
				</Table.Row>
				{#each sorted as result}
					<Table.Row>
						<Table.Cell class="px-2 py-1.5 mono"><a href={itemHref({ kind: 'issue', number: result.issue_number, repo: result.repo })} class="text-primary hover:underline">#{result.issue_number}</a></Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<Badge variant={categoryBadge(result.category).variant} class={categoryBadge(result.category).class}>{result.category}</Badge>
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<span class="mono font-semibold {confidenceColor(result.confidence)}">{(result.confidence * 100).toFixed(0)}%</span>
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5"><LevelBadge kind="priority" level={result.priority} /></Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-muted-foreground">
							{#if result.summary}
								<Tooltip.Provider>
									<Tooltip.Root>
										<Tooltip.Trigger>
											{#snippet child({ props })}
												<span {...props} class="block truncate">{result.summary}</span>
											{/snippet}
										</Tooltip.Trigger>
										<Tooltip.Content class="max-w-sm text-xs leading-snug">{result.summary}</Tooltip.Content>
									</Tooltip.Root>
								</Tooltip.Provider>
							{:else}
								-
							{/if}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-muted-foreground" title={result.acted_at ? exactTime(result.acted_at) : undefined}>
							{result.acted_at ? timeAgo(result.acted_at) : 'Not acted'}
						</Table.Cell>
					</Table.Row>
				{:else}
					<Table.Row>
						<Table.Cell colspan={6} class="text-center text-muted-foreground py-8">
							{#if loading}
								Loading…
							{:else}
								<EmptyState filtered={results.length > 0}>
									No triage results yet.
									<span class="block text-xs text-muted-foreground mt-1">
										Run <code class="bg-muted px-1.5 py-0.5 rounded">wshm triage</code> from the CLI,
										or enable the triage feature in <a href="/settings?tab=repositories" class="text-primary hover:underline">Settings → Repos</a>.
									</span>
								</EmptyState>
							{/if}
						</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>
	<TablePagination {total} limit={pageLimit} offset={pageOffset} storageKey={PAGE_KEY} onChange={onPageChange} filteredCount={sorted.length} />
{/if}
