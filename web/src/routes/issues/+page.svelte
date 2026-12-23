<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo } from '$lib/stores';
	import { fetchIssues, type Issue } from '$lib/api';
	import type { ItemTarget } from '$lib/items';
	import { multiSort, type SortColumn } from '$lib/sort';
	import { applyFilters, distinctValues } from '$lib/filter';
	import { onFilterChange } from '$lib/filter.svelte';
	import ItemDialog from '$lib/components/ItemDialog.svelte';
	import ItemLink from '$lib/components/ItemLink.svelte';
	import FilterInput from '$lib/components/FilterInput.svelte';
	import SortHeader from '$lib/components/SortHeader.svelte';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import { Badge } from '$lib/components/ui/badge';
	import * as Table from '$lib/components/ui/table';
	import * as Tooltip from '$lib/components/ui/tooltip';
	import { colorConfig, prStatusBorder, type ColorConfig } from '$lib/colors';
	import LevelBadge from '$lib/components/LevelBadge.svelte';
	import TablePagination from '$lib/components/TablePagination.svelte';
	import FilterSelect from '$lib/components/FilterSelect.svelte';
	import QuickFilters from '$lib/components/QuickFilters.svelte';
	import type { QuickChip } from '$lib/filter';

	const PAGE_KEY = 'wshm.pageSize.issues';
	function readStoredLimit(): number {
		try {
			const raw = localStorage.getItem(PAGE_KEY);
			const n = raw ? Number(raw) : NaN;
			return Number.isFinite(n) && n > 0 ? n : 50;
		} catch {
			return 50;
		}
	}

	let colors: ColorConfig = $state(colorConfig.defaults);
	colorConfig.subscribe(c => colors = c);

	let issues: Issue[] = $state([]);
	let error: string | null = $state(null);
	// True until the first fetch settles - stops the empty-state text from
	// flashing "No results" while the list is still loading.
	let loading = $state(true);
	let sortColumns: SortColumn[] = $state([{ key: 'priority', asc: true }, { key: 'age', asc: false }]);
	let filters: Record<string, string> = $state({
		number: '', title: '', pr_status: '', labels: '', priority: '', category: '', age: ''
	});
	let pageLimit = $state(readStoredLimit());
	let pageOffset = $state(0);
	let total = $state(0);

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

	let enriched = $derived(issues.map(i => ({
		...i,
		age: ageDays(i.created_at),
		labels_str: i.labels.join(', ')
	})));

	let filtered = $derived(applyFilters(enriched, {
		number: filters.number,
		title: filters.title,
		pr_status: filters.pr_status,
		labels_str: filters.labels,
		priority: filters.priority,
		category: filters.category,
		age: filters.age
	}));

	let sorted = $derived(multiSort(filtered, sortColumns));

	// One-click presets over the same filter keys the header row uses.
	// Counts are per loaded page, like every other client-side filter here.
	const chip = (label: string, patch: Record<string, string>): QuickChip =>
		({ label, patch, count: applyFilters(enriched, patch).length });
	let chips: QuickChip[] = $derived([
		chip('Untriaged', { priority: '!' }),
		chip('Critical', { priority: '=critical' }),
		chip('High', { priority: '=high' }),
		chip('Bugs', { category: '=bug' }),
		chip('No PR', { pr_status: '=no_pr' }),
		chip('Stale > 30d', { age: '>30' })
	]);

	let prStatusOptions = $derived(distinctValues(issues, 'pr_status'));
	let priorityOptions = $derived(distinctValues(issues, 'priority'));
	let categoryOptions = $derived(distinctValues(issues, 'category'));

	// Race guard: a fetch in flight from repo A must not overwrite the
	// list when the user has already switched to repo B. Each load()
	// claims a monotonic token; results are dropped if a newer load()
	// has started since.
	let loadToken = 0;
	async function load() {
		const myToken = ++loadToken;
		try {
			error = null;
			const data = await fetchIssues({ limit: pageLimit, offset: pageOffset, body: false });
			if (myToken !== loadToken) return;
			issues = data.items;
			total = data.total;
			pageLimit = data.limit;
			pageOffset = data.offset;
		} catch (e) {
			if (myToken !== loadToken) return;
			error = e instanceof Error ? e.message : 'Failed to load issues';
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

	let target: ItemTarget | null = $state(null);
</script>

<svelte:head>
	<title>wshm - Issues</title>
</svelte:head>

<div class="mb-6">
	<h2 class="text-xl font-semibold text-foreground mb-1">Issues</h2>
	<p class="text-sm text-muted-foreground">All tracked issues from the repository</p>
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
					<SortHeader by="pr_status" label="PR" bind:columns={sortColumns} class="w-[80px]" />
					<Table.Head class="px-2 py-1.5 w-[140px]">Labels</Table.Head>
					<SortHeader by="priority" label="Priority" bind:columns={sortColumns} class="w-[80px]" />
					<SortHeader by="category" label="Category" bind:columns={sortColumns} class="w-[90px]" />
					<SortHeader by="age" label="Age" bind:columns={sortColumns} class="w-[60px]" />
				</Table.Row>
			</Table.Header>
			<Table.Body>
				<Table.Row>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.number} label="Number" placeholder="#" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.title} label="Title" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.pr_status} label="PR" options={prStatusOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.labels} label="Labels" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.priority} label="Priority" options={priorityOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.category} label="Category" options={categoryOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.age} label="Age" placeholder=">N" /></Table.Cell>
				</Table.Row>
				{#each sorted as issue}
					<Table.Row
						class="cursor-pointer"
						style="border-left: 3px solid {prStatusBorder(colors, issue.pr_status ?? 'no_pr')}; background-color: {prStatusBorder(colors, issue.pr_status ?? 'no_pr')}18;"
						onclick={() => (target = { ...issue, kind: 'issue' })}
					>
						<Table.Cell class="px-2 py-1.5 mono text-foreground">{issue.number}</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-foreground">
							<ItemLink item={{ ...issue, kind: 'issue' }} />
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-foreground text-xs">
							{issue.pr_status === 'pr_ready' ? 'PR ready' : issue.pr_status === 'has_pr' ? 'PR open' : 'No PR'}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 overflow-hidden">
							{#if issue.labels.length > 0}
								<Tooltip.Provider>
									<Tooltip.Root>
										<Tooltip.Trigger>
											{#snippet child({ props })}
												<span {...props} class="flex items-center gap-1 min-w-0">
													{#each issue.labels.slice(0, 2) as label}
														<Badge variant="outline" class="bg-primary/15 text-primary min-w-0 shrink">
															<span class="truncate min-w-0">{label}</span>
														</Badge>
													{/each}
													{#if issue.labels.length > 2}
														<Badge variant="outline" class="text-muted-foreground shrink-0">+{issue.labels.length - 2}</Badge>
													{/if}
												</span>
											{/snippet}
										</Tooltip.Trigger>
										<Tooltip.Content class="max-w-sm text-xs leading-snug">{issue.labels.join(', ')}</Tooltip.Content>
									</Tooltip.Root>
								</Tooltip.Provider>
							{/if}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5"><LevelBadge kind="priority" level={issue.priority} /></Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-foreground">{issue.category ?? '-'}</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-muted-foreground mono">{timeAgo(issue.created_at)}</Table.Cell>
					</Table.Row>
				{:else}
					<Table.Row>
						<Table.Cell colspan={7} class="text-center text-muted-foreground py-8">{#if loading}Loading…{:else}<EmptyState filtered={issues.length > 0}>No issues found</EmptyState>{/if}</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>
	<ItemDialog bind:target />

	<TablePagination {total} limit={pageLimit} offset={pageOffset} storageKey={PAGE_KEY} onChange={onPageChange} filteredCount={sorted.length} />
{/if}
