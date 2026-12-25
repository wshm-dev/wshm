<script lang="ts">
	import * as Table from '$lib/components/ui/table';
	import { toggleSort, type SortColumn } from '$lib/sort';

	/** Column header that sorts. Shift+click adds the column to the sort. */
	let {
		by,
		label,
		columns = $bindable(),
		class: width = ''
	}: { by: string; label: string; columns: SortColumn[]; class?: string } = $props();

	let rank = $derived(columns.findIndex((c) => c.key === by));
	let asc = $derived(rank >= 0 && columns[rank].asc);
</script>

<!-- aria-sort is for one header only: the first sort column. -->
<Table.Head class="px-2 py-1.5 {width}" aria-sort={rank === 0 ? (asc ? 'ascending' : 'descending') : undefined}>
	<button
		type="button"
		class="cursor-pointer uppercase select-none hover:text-foreground"
		onclick={(e) => (columns = toggleSort(columns, by, e.shiftKey))}
	>
		{label}
		{#if rank >= 0}<span aria-hidden="true">{asc ? '▲' : '▼'}</span>{/if}{#if rank >= 0 && columns.length > 1}<span class="ml-0.5 text-[0.625rem] text-primary">{rank + 1}</span>{/if}
	</button>
</Table.Head>
