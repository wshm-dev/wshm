<script lang="ts">
	import { onMount } from 'svelte';
	import { page } from '$app/state';
	import { selectedRepo } from '$lib/stores';
	import { fetchPulls, type PullRequest } from '$lib/api';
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
	import QuickFilters from '$lib/components/QuickFilters.svelte';
	import type { QuickChip } from '$lib/filter';

	const PAGE_KEY = 'wshm.pageSize.pulls';
	function readStoredLimit(): number {
		try {
			const raw = localStorage.getItem(PAGE_KEY);
			const n = raw ? Number(raw) : NaN;
			return Number.isFinite(n) && n > 0 ? n : 50;
		} catch {
			return 50;
		}
	}

	let pulls: PullRequest[] = $state([]);
	let error: string | null = $state(null);
	// True until the first fetch settles - stops the empty-state text from
	// flashing "No results" while the list is still loading.
	let loading = $state(true);
	let sortColumns: SortColumn[] = $state([{ key: 'risk_level', asc: true }, { key: 'age', asc: false }]);
	let filters: Record<string, string> = $state({
		number: '', title: '', state: '', base_ref: '', risk_level: '', ci: '',
		conflicts: page.url.searchParams.get('conflicts') ?? '', age: ''
	});

	function timeAgo(dateStr: string): string {
		const diff = Date.now() - new Date(dateStr).getTime();
		const days = Math.floor(diff / 86400000);
		if (days === 0) return 'today';
		if (days === 1) return '1d';
		return `${days}d`;
	}

	function ageDays(dateStr: string): number {
		return Math.floor((Date.now() - new Date(dateStr).getTime()) / 86400000);
	}

	let enriched = $derived(pulls.map(p => ({
		...p,
		age: ageDays(p.created_at),
		ci: ciState(p.ci_status),
		conflicts: p.mergeable === false ? 'yes' : (p.mergeable === true ? 'no' : 'unknown')
	})));

	let filtered = $derived(applyFilters(enriched, {
		number: filters.number,
		title: filters.title,
		state: filters.state,
		base_ref: filters.base_ref,
		risk_level: filters.risk_level,
		ci: filters.ci,
		conflicts: filters.conflicts,
		age: filters.age
	}));

	let sorted = $derived(multiSort(filtered, sortColumns));

	// One-click presets over the same filter keys the header row uses.
	// Counts are per loaded page, like every other client-side filter here.
	const chip = (label: string, patch: Record<string, string>): QuickChip =>
		({ label, patch, count: applyFilters(enriched, patch).length });
	let chips: QuickChip[] = $derived([
		chip('Conflicts', { conflicts: '=yes' }),
		chip('Failing CI', { ci: '=failed' }),
		chip('High risk', { risk_level: '=high' }),
		chip('Unanalyzed', { risk_level: '!' }),
		chip('New < 7d', { age: '<7' }),
		chip('Stale > 30d', { age: '>30' })
	]);

	let stateOptions = $derived(distinctValues(enriched, 'state'));
	let riskOptions = $derived(distinctValues(enriched, 'risk_level'));
	let ciOptions = $derived(distinctValues(enriched, 'ci'));
	let conflictsOptions = $derived(distinctValues(enriched, 'conflicts'));
	let pageLimit = $state(readStoredLimit());
	let pageOffset = $state(0);
	let total = $state(0);

	// Race guard against repo-switch overwrites. See issues page for context.
	let loadToken = 0;
	async function load() {
		const myToken = ++loadToken;
		try {
			error = null;
			const data = await fetchPulls({ limit: pageLimit, offset: pageOffset, body: false });
			if (myToken !== loadToken) return;
			pulls = data.items;
			total = data.total;
			pageLimit = data.limit;
			pageOffset = data.offset;
		} catch (e) {
			if (myToken !== loadToken) return;
			error = e instanceof Error ? e.message : 'Failed to load pull requests';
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

	const GREEN_BADGE = 'border-green-500/30 bg-green-500/15 text-green-600 dark:text-green-400';
	const RED_BADGE = 'border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400';

	let target: ItemTarget | null = $state(null);
</script>

<svelte:head>
	<title>wshm - Pull Requests</title>
</svelte:head>

<div class="mb-6">
	<h2 class="text-xl font-semibold text-foreground mb-1">Pull Requests</h2>
	<p class="text-sm text-muted-foreground">All tracked pull requests from the repository</p>
</div>

{#if error}
	<LoadError message={error} onretry={load} />
{:else}
	<QuickFilters {chips} bind:filters />
	<div class="rounded-lg border">
		<Table.Root class="w-full min-w-3xl table-fixed">
			<Table.Header class="text-xs uppercase text-muted-foreground">
				<Table.Row>
					<SortHeader by="number" label="#" bind:columns={sortColumns} class="w-[60px]" />
					<SortHeader by="title" label="Title" bind:columns={sortColumns} />
					<SortHeader by="state" label="State" bind:columns={sortColumns} class="w-[70px]" />
					<SortHeader by="base_ref" label="Base" bind:columns={sortColumns} class="w-[90px]" />
					<SortHeader by="risk_level" label="Risk" bind:columns={sortColumns} class="w-[80px]" />
					<SortHeader by="ci" label="CI" bind:columns={sortColumns} class="w-[80px]" />
					<SortHeader by="conflicts" label="Conflicts" bind:columns={sortColumns} class="w-[80px]" />
					<SortHeader by="age" label="Age" bind:columns={sortColumns} class="w-[60px]" />
				</Table.Row>
			</Table.Header>
			<Table.Body>
				<Table.Row>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.number} label="Number" placeholder="#" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.title} label="Title" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.state} label="State" options={stateOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.base_ref} label="Base" placeholder="main..." /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.risk_level} label="Risk" options={riskOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.ci} label="CI" options={ciOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.conflicts} label="Conflicts" options={conflictsOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.age} label="Age" placeholder=">N" /></Table.Cell>
				</Table.Row>
				{#each sorted as pr}
					<Table.Row class="cursor-pointer" onclick={() => (target = { ...pr, kind: 'pr' })}>
						<Table.Cell class="px-2 py-1.5 mono">{pr.number}</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<ItemLink item={{ ...pr, kind: 'pr' }} />
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<Badge variant="outline" class={pr.state === 'open' ? GREEN_BADGE : RED_BADGE}>{pr.state}</Badge>
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-xs mono text-muted-foreground">{pr.base_ref ?? '-'}</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<LevelBadge kind="risk" level={pr.risk_level} />
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<CiBadge status={pr.ci_status} />
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5">
							<!-- Only the actionable state gets color: a red badge for real
							     conflicts. "no" is the normal case (plain text) and unknown
							     mergeability is "-" instead of a misleading green "no". -->
							{#if pr.mergeable === false}
								<Badge variant="outline" class={RED_BADGE}>yes</Badge>
							{:else if pr.mergeable === true}
								<span class="text-muted-foreground text-xs">no</span>
							{:else}
								<span class="text-muted-foreground">-</span>
							{/if}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-muted-foreground mono">{timeAgo(pr.created_at)}</Table.Cell>
					</Table.Row>
				{:else}
					<Table.Row>
						<Table.Cell colspan={8} class="text-center text-muted-foreground py-8">{#if loading}Loading…{:else}<EmptyState filtered={pulls.length > 0}>No pull requests found</EmptyState>{/if}</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>
	<ItemDialog bind:target />

	<TablePagination {total} limit={pageLimit} offset={pageOffset} storageKey={PAGE_KEY} onChange={onPageChange} filteredCount={sorted.length} />
{/if}
