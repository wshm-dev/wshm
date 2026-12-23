<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo, itemRef } from '$lib/stores';
	import { fetchQueue, type QueueEntry } from '$lib/api';
	import type { ItemTarget } from '$lib/items';
	import { multiSort, type SortColumn } from '$lib/sort';
	import { applyFilters, distinctValues } from '$lib/filter';
	import { onFilterChange } from '$lib/filter.svelte';
	import { ciState } from '$lib/ci';
	import ItemDialog from '$lib/components/ItemDialog.svelte';
	import ItemLink from '$lib/components/ItemLink.svelte';
	import FilterInput from '$lib/components/FilterInput.svelte';
	import SortHeader from '$lib/components/SortHeader.svelte';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import { Badge } from '$lib/components/ui/badge';
	import * as Table from '$lib/components/ui/table';
	import LevelBadge from '$lib/components/LevelBadge.svelte';
	import CiBadge from '$lib/components/CiBadge.svelte';
	import TablePagination from '$lib/components/TablePagination.svelte';
	import FilterSelect from '$lib/components/FilterSelect.svelte';

	const PAGE_KEY = 'wshm.pageSize.queue';
	function readStoredLimit(): number {
		try {
			const raw = localStorage.getItem(PAGE_KEY);
			const n = raw ? Number(raw) : NaN;
			return Number.isFinite(n) && n > 0 ? n : 50;
		} catch {
			return 50;
		}
	}

	let entries: QueueEntry[] = $state([]);
	let error: string | null = $state(null);
	// True until the first fetch settles - stops the empty-state text from
	// flashing "No results" while the list is still loading.
	let loading = $state(true);
	let sortColumns: SortColumn[] = $state([{ key: 'score', asc: false }]);
	let filters: Record<string, string> = $state({
		number: '', title: '', score: '', ci: '', conflicts: '', risk: ''
	});

	let enriched = $derived(entries.map((e, i) => ({
		...e,
		// The daemon sorts the whole queue: neither the page nor the sort changes the rank.
		rank: pageOffset + i + 1,
		ci: ciState(e.ci_status),
		conflicts: e.mergeable === false ? 'yes' : (e.mergeable === true ? 'no' : 'unknown'),
		risk: e.risk_level
	})));

	let filtered = $derived(applyFilters(enriched, {
		number: filters.number,
		title: filters.title,
		score: filters.score,
		ci: filters.ci,
		conflicts: filters.conflicts,
		risk: filters.risk
	}));

	let sorted = $derived(multiSort(filtered, sortColumns));

	let ciOptions = $derived(distinctValues(enriched, 'ci'));
	let conflictsOptions = $derived(distinctValues(enriched, 'conflicts'));
	let riskOptions = $derived(distinctValues(enriched, 'risk'));
	let pageLimit = $state(readStoredLimit());
	let pageOffset = $state(0);
	let total = $state(0);

	// Race guard against repo-switch overwrites. See issues page for context.
	let loadToken = 0;
	async function load() {
		const myToken = ++loadToken;
		try {
			error = null;
			const data = await fetchQueue({ limit: pageLimit, offset: pageOffset });
			if (myToken !== loadToken) return;
			entries = data.items;
			total = data.total;
			pageLimit = data.limit;
			pageOffset = data.offset;
		} catch (e) {
			if (myToken !== loadToken) return;
			error = e instanceof Error ? e.message : 'Failed to load merge queue';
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

	function scoreColor(score: number): string {
		if (score >= 15) return 'text-green-600 dark:text-green-400';
		if (score >= 5) return 'text-yellow-600 dark:text-yellow-400';
		return 'text-red-600 dark:text-red-400';
	}

	const GREEN_BADGE = 'border-green-500/30 bg-green-500/15 text-green-600 dark:text-green-400';
	const RED_BADGE = 'border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400';

	let target: ItemTarget | null = $state(null);
</script>

<svelte:head>
	<title>wshm - Merge Queue</title>
</svelte:head>

<div class="mb-6">
	<h2 class="text-xl font-semibold text-foreground mb-1">Merge Queue</h2>
	<p class="text-sm text-muted-foreground">Pull requests ranked by merge readiness score</p>
</div>

{#if error}
	<LoadError message={error} onretry={load} />
{:else}
	<div class="rounded-lg border">
		<Table.Root class="w-full min-w-2xl table-fixed">
			<Table.Header class="text-xs uppercase text-muted-foreground">
				<Table.Row>
					<Table.Head class="px-2 py-1.5 w-[50px]">Rank</Table.Head>
					<SortHeader by="number" label="PR" bind:columns={sortColumns} class="w-[70px]" />
					<SortHeader by="title" label="Title" bind:columns={sortColumns} />
					<SortHeader by="score" label="Score" bind:columns={sortColumns} class="w-[70px]" />
					<SortHeader by="ci" label="CI" bind:columns={sortColumns} class="w-[90px]" />
					<SortHeader by="conflicts" label="Conflicts" bind:columns={sortColumns} class="w-[90px]" />
					<SortHeader by="risk" label="Risk" bind:columns={sortColumns} class="w-[90px]" />
				</Table.Row>
			</Table.Header>
			<Table.Body>
				<Table.Row>
					<Table.Cell class="px-2 py-1"></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.number} label="Number" placeholder="#" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.title} label="Title" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.score} label="Score" placeholder=">15" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.ci} label="CI" options={ciOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.conflicts} label="Conflicts" options={conflictsOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.risk} label="Risk" options={riskOptions} /></Table.Cell>
				</Table.Row>
				{#each sorted as entry}
					<Table.Row class="cursor-pointer" onclick={() => (target = { ...entry, kind: 'pr' })}>
						<Table.Cell class="px-2 py-1.5 mono text-muted-foreground font-bold text-sm">{entry.rank}</Table.Cell>
						<Table.Cell class="px-2 py-1.5 mono">{$itemRef(entry.number, 'pr', entry.repo)}</Table.Cell>
						<Table.Cell class="px-2 py-1.5"><ItemLink item={{ ...entry, kind: 'pr' }} /></Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<span class="mono font-bold {scoreColor(entry.score)}">{entry.score}</span>
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<CiBadge status={entry.ci_status} />
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							{#if entry.mergeable === false}
								<Badge variant="outline" class={RED_BADGE}>yes</Badge>
							{:else if entry.mergeable === true}
								<Badge variant="outline" class={GREEN_BADGE}>no</Badge>
							{:else}
								<span class="text-muted-foreground">-</span>
							{/if}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<LevelBadge kind="risk" level={entry.risk_level} />
						</Table.Cell>
					</Table.Row>
				{:else}
					<Table.Row>
						<Table.Cell colspan={7} class="text-center text-muted-foreground py-8">{#if loading}Loading…{:else}<EmptyState filtered={entries.length > 0}>No pull requests in queue</EmptyState>{/if}</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>
	<ItemDialog bind:target />

	<TablePagination {total} limit={pageLimit} offset={pageOffset} storageKey={PAGE_KEY} onChange={onPageChange} filteredCount={sorted.length} />
{/if}
