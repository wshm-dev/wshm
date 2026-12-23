<script lang="ts">
	import { onMount } from 'svelte';
	import { page } from '$app/state';
	import { goto } from '$app/navigation';
	import {
		searchAll,
		type SearchHit
	} from '$lib/api';
	import type { ItemTarget } from '$lib/items';
	import ItemDialog from '$lib/components/ItemDialog.svelte';
	import ItemLink from '$lib/components/ItemLink.svelte';
	import FilterInput from '$lib/components/FilterInput.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import { Badge } from '$lib/components/ui/badge';
	import { Button } from '$lib/components/ui/button';
	import { Input } from '$lib/components/ui/input';
	import * as Card from '$lib/components/ui/card';
	import * as Table from '$lib/components/ui/table';
	import TablePagination from '$lib/components/TablePagination.svelte';
	import FilterSelect from '$lib/components/FilterSelect.svelte';
	import { applyFilters, distinctValues } from '$lib/filter';
	import { onFilterChange } from '$lib/filter.svelte';
	import { snippetParts, snippetText } from '$lib/snippet';

	const PAGE_KEY = 'wshm.pageSize.search';
	function readStoredLimit(): number {
		try {
			const raw = localStorage.getItem(PAGE_KEY);
			const n = raw ? Number(raw) : NaN;
			return Number.isFinite(n) && n > 0 ? n : 50;
		} catch {
			return 50;
		}
	}

	let q: string = $state((page.url.searchParams.get('q') ?? '').trim());
	let qInput: string = $state(q);
	let pageLimit = $state(readStoredLimit());
	let pageOffset = $state(0);
	let total = $state(0);
	let hits: SearchHit[] = $state([]);
	let loading = $state(false);
	let error: string | null = $state(null);
	let filters: Record<string, string> = $state({ kind: '', repo: '', match: '' });

	let enriched = $derived(hits.map(h => ({
		...h,
		kindLabel: kindLabel(h.kind),
		item: { ...h, kind: h.kind === 'pull' ? 'pr' : 'issue' } as ItemTarget,
		matchText: `${h.title ?? ''} ${snippetText(h.snippet ?? '')}`
	})));
	let filtered = $derived(applyFilters(enriched, {
		kindLabel: filters.kind,
		repo: filters.repo,
		matchText: filters.match
	}));
	let kindOptions = $derived(distinctValues(enriched, 'kindLabel'));
	let repoOptions = $derived(distinctValues(enriched, 'repo'));

	let loadToken = 0;
	async function load() {
		const myToken = ++loadToken;
		if (!q) {
			hits = [];
			total = 0;
			return;
		}
		loading = true;
		error = null;
		try {
			const data = await searchAll({ q, limit: pageLimit, offset: pageOffset });
			if (myToken !== loadToken) return;
			hits = data.items;
			total = data.total;
			pageLimit = data.limit;
			pageOffset = data.offset;
		} catch (e) {
			if (myToken !== loadToken) return;
			error = e instanceof Error ? e.message : 'Search failed';
		}
		if (myToken === loadToken) loading = false;
	}

	function onSubmit(event: Event) {
		event.preventDefault();
		q = qInput.trim();
		pageOffset = 0;
		const url = new URL(page.url.href);
		if (q) url.searchParams.set('q', q);
		else url.searchParams.delete('q');
		goto(url.pathname + url.search, { replace: true, reset: false });
		load();
	}

	function onPageChange(next: { limit: number; offset: number }) {
		pageLimit = next.limit;
		pageOffset = next.offset;
		load();
	}

	function kindLabel(k: SearchHit['kind']): string {
		return { issue: 'Issue', pull: 'PR', triage: 'Triage', comment: 'Comment' }[k];
	}
	function kindBadgeClass(k: SearchHit['kind']): string | null {
		return {
			issue: 'bg-primary/15 text-primary',
			pull: 'border-green-500/30 bg-green-500/15 text-green-600 dark:text-green-400',
			triage: 'border-yellow-500/30 bg-yellow-500/15 text-yellow-600 dark:text-yellow-400',
			comment: null
		}[k];
	}

	let target: ItemTarget | null = $state(null);

	onFilterChange(() => filters, () => {
		if (pageOffset > 0) onPageChange({ limit: pageLimit, offset: 0 });
	});

	onMount(() => {
		load();
	});
</script>

<svelte:head>
	<title>wshm - Search{q ? ` · ${q}` : ''}</title>
</svelte:head>

<div class="mb-4">
	<h2 class="text-xl font-semibold text-foreground mb-1">Search</h2>
	<p class="text-sm text-muted-foreground">
		Full-text search across issues, pull requests, triage results, and comments.
	</p>
</div>

<form onsubmit={onSubmit} class="mb-4 flex gap-2">
	<Input
		type="search"
		aria-label="Search"
		bind:value={qInput}
		placeholder="Search… (e.g. 'hermes', 'oauth flow', 'cve-2025-')"
		class="flex-1"
	/>
	<Button type="submit" disabled={loading}>
		{loading ? 'Searching…' : 'Search'}
	</Button>
</form>

{#if error}
	<LoadError message={error} onretry={load} />
{/if}

{#if !q && !loading}
	<Card.Root>
		<Card.Content>
			<p class="text-muted-foreground text-center py-4 text-sm">
				Type a query above to search across all your repos. Multi-word queries
				narrow (AND); each token does a prefix match (<code>hermes</code> matches
				<code>hermes-agent-cli</code>).
			</p>
		</Card.Content>
	</Card.Root>
{:else if total === 0 && !loading && q}
	<Card.Root>
		<Card.Content>
			<p class="text-muted-foreground text-center py-4 text-sm">
				No matches for <code>{q}</code>.
			</p>
		</Card.Content>
	</Card.Root>
{:else}
	<div class="w-full overflow-x-auto rounded-lg border">
		<Table.Root class="w-full min-w-3xl table-fixed">
			<Table.Header class="text-xs uppercase text-muted-foreground">
				<Table.Row>
					<Table.Head class="px-2 py-1.5 w-[80px]">Kind</Table.Head>
					<Table.Head class="px-2 py-1.5 w-[80px]">#</Table.Head>
					<Table.Head class="px-2 py-1.5">Match</Table.Head>
					<Table.Head class="px-2 py-1.5 w-[200px]">Repo</Table.Head>
					<Table.Head class="px-2 py-1.5 w-[160px]">Updated</Table.Head>
				</Table.Row>
			</Table.Header>
			<Table.Body>
				<Table.Row>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.kind} label="Kind" options={kindOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterInput bind:value={filters.match} label="Match" /></Table.Cell>
					<Table.Cell class="px-2 py-1"><FilterSelect bind:value={filters.repo} label="Repo" options={repoOptions} /></Table.Cell>
					<Table.Cell class="px-2 py-1"></Table.Cell>
				</Table.Row>
				{#each filtered as hit}
					<Table.Row class="cursor-pointer" onclick={() => (target = hit.item)}>
						<Table.Cell class="px-2 py-1.5">
							{#if kindBadgeClass(hit.kind)}
								<Badge variant="outline" class={kindBadgeClass(hit.kind)}>{kindLabel(hit.kind)}</Badge>
							{:else}
								<Badge variant="secondary">{kindLabel(hit.kind)}</Badge>
							{/if}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 mono"><ItemLink item={hit.item}>#{hit.number}</ItemLink></Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-sm">
							{#if hit.title}
								<div class="font-semibold text-foreground truncate">{hit.title}</div>
							{/if}
							{#if hit.snippet}
								<!-- Raw issue/PR text with <mark> markers: text nodes only, never {@html}. -->
								<div class="text-xs text-muted-foreground truncate">{#each snippetParts(hit.snippet) as part}{#if part.mark}<mark>{part.text}</mark>{:else}{part.text}{/if}{/each}</div>
							{/if}
						</Table.Cell>
						<Table.Cell class="px-2 py-1.5 mono text-xs text-muted-foreground">{hit.repo}</Table.Cell>
						<Table.Cell class="px-2 py-1.5 text-xs text-muted-foreground mono whitespace-nowrap">
							{hit.updated_at?.slice(0, 10) ?? ''}
						</Table.Cell>
					</Table.Row>
				{:else}
					<Table.Row>
						<Table.Cell colspan={5} class="text-center text-muted-foreground py-8">
							{loading ? 'Searching…' : 'No matches'}
						</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>

	<TablePagination
		{total}
		limit={pageLimit}
		offset={pageOffset}
		storageKey={PAGE_KEY}
		onChange={onPageChange}
		filteredCount={filtered.length}
	/>
{/if}

<ItemDialog bind:target />
