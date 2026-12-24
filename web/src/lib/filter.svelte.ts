import { untrack } from 'svelte';

/** Calls `restart` when a filter changes: the rows it keeps would otherwise
 *  be looked for on the page the previous list was left at. Call it while the
 *  component is created. */
export function onFilterChange(filters: () => Record<string, string>, restart: () => void) {
	let last = untrack(() => JSON.stringify(filters()));
	$effect(() => {
		const now = JSON.stringify(filters());
		if (now === last) return;
		last = now;
		untrack(restart);
	});
}
