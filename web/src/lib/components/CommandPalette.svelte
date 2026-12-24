<script lang="ts">
	import { goto } from '$app/navigation';
	import * as Dialog from '$lib/components/ui/dialog';
	import SearchIcon from '@lucide/svelte/icons/search';
	import CornerDownLeftIcon from '@lucide/svelte/icons/corner-down-left';
	import type { NavItem } from '$lib/nav';
	import { fetchIssuesByNumber, fetchPullsByNumber } from '$lib/api';
	import { itemHref } from '$lib/items';
	import { itemRef } from '$lib/stores';

	let {
		open = $bindable(false),
		items,
		recent = []
	}: { open: boolean; items: NavItem[]; recent?: string[] } = $props();

	let query = $state('');
	let selected = $state(0);
	let inputEl: HTMLInputElement | null = $state(null);

	type Entry = { key: string; label: string; hint: string; icon: NavItem['icon']; href: string };

	function searchHref(): string {
		return '/search?q=' + encodeURIComponent(query.trim());
	}

	// "5586" or "#5586" (also "!12", a GitLab merge request): the item itself.
	let number = $derived(Number(query.trim().match(/^[#!]?(\d{1,9})$/)?.[1]) || null);
	let lookup: Promise<Entry[]> = Promise.resolve([]);
	let found: Entry[] | null = $state([]); // null while looking

	async function findItem(n: number): Promise<Entry[]> {
		await new Promise((r) => setTimeout(r, 150)); // more digits may come
		if (n !== number) return [];
		const [issues, prs] = await Promise.all([fetchIssuesByNumber(n), fetchPullsByNumber(n)]);
		// Several repos can have this number: then name them.
		const several = new Set([...issues, ...prs].map((i) => i.repo)).size > 1;
		const entry = (kind: 'issue' | 'pr', { repo, title }: { repo: string; title: string }): Entry => {
			const page = items.find((i) => i.href === (kind === 'pr' ? '/prs' : '/issues'))!;
			const href = itemHref({ kind, number: n, repo });
			const label = `${several ? repo : ''}${$itemRef(n, kind, repo)} ${title}`;
			return { key: href, label, hint: page.label, icon: page.icon, href };
		};
		return [...issues.map((i) => entry('issue', i)), ...prs.map((p) => entry('pr', p))];
	}

	$effect(() => {
		found = number ? null : [];
		const current = number ? findItem(number).catch(() => []) : Promise.resolve([]);
		lookup = current;
		void current.then((r) => {
			if (lookup === current) found = r;
		});
	});

	// Pages whose name matches come before those matched by keyword or section.
	function rank(i: NavItem, q: string): number {
		const label = i.label.toLowerCase();
		return label.startsWith(q) ? 0 : label.includes(q) ? 1 : 2;
	}

	let entries: Entry[] = $derived.by(() => {
		const q = query.trim().toLowerCase();
		let matched = items.filter(
			(i) => !q || `${i.label} ${i.section} ${i.keywords ?? ''}`.toLowerCase().includes(q)
		);
		if (q) matched.sort((a, b) => rank(a, q) - rank(b, q));
		const recentSet = new Set(q ? [] : recent);
		if (!q) {
			// Empty query: recently visited pages first, like Linear's palette.
			const byHref = new Map(matched.map((i) => [i.href, i]));
			const first = recent.map((h) => byHref.get(h)).filter((i): i is NavItem => !!i);
			matched = [...first, ...matched.filter((i) => !recentSet.has(i.href))];
		}
		const pages: Entry[] = matched.map((i) => ({
			key: i.href,
			label: i.label,
			hint: recentSet.has(i.href)
				? 'Recent'
				: i.shortcut
					? `G ${i.shortcut.toUpperCase()}`
					: i.section === 'Main'
						? 'Page'
						: i.section,
			icon: i.icon,
			href: i.href
		}));
		// Always offer a full-text search so typing an issue title works even
		// when it matches no page name.
		const search = items.find((i) => i.href === '/search');
		if (q && search) {
			pages.push({
				key: 'search:' + q,
				label: `Search issues & PRs for “${query.trim()}”`,
				hint: 'Search',
				icon: search.icon,
				href: searchHref()
			});
		}
		const pending = { key: 'number', label: query.trim(), hint: '…', icon: SearchIcon, href: '' };
		return [...(found ?? [pending]), ...pages];
	});

	$effect(() => {
		// Reset the highlight whenever the result list changes.
		entries;
		selected = 0;
	});

	$effect(() => {
		if (open) {
			query = '';
			queueMicrotask(() => inputEl?.focus());
		}
	});

	async function choose(e: Entry | undefined) {
		if (!e) return;
		// Enter before the lookup is over: wait for it.
		const href = e.href || (await lookup)[0]?.href || searchHref();
		open = false;
		goto(href);
	}

	function onKeydown(ev: KeyboardEvent) {
		if (ev.key === 'ArrowDown') {
			ev.preventDefault();
			selected = Math.min(selected + 1, entries.length - 1);
		} else if (ev.key === 'ArrowUp') {
			ev.preventDefault();
			selected = Math.max(selected - 1, 0);
		} else if (ev.key === 'Enter') {
			ev.preventDefault();
			choose(entries[selected]);
		}
	}

	$effect(() => {
		document.getElementById(`cmd-item-${selected}`)?.scrollIntoView({ block: 'nearest' });
	});
</script>

<Dialog.Root bind:open>
	<Dialog.Content class="top-[20%] translate-y-0 gap-0 overflow-hidden p-0 sm:max-w-lg" showCloseButton={false}>
		<Dialog.Title class="sr-only">Go to</Dialog.Title>
		<div class="flex items-center gap-2 border-b px-3">
			<SearchIcon class="size-4 shrink-0 text-muted-foreground" />
			<input
				bind:this={inputEl}
				bind:value={query}
				onkeydown={onKeydown}
				placeholder="Go to a page or search issues & PRs…"
				class="h-11 w-full bg-transparent text-sm outline-none placeholder:text-muted-foreground"
				role="combobox"
				aria-expanded="true"
				aria-controls="cmd-list"
				aria-activedescendant={entries.length ? `cmd-item-${selected}` : undefined}
			/>
		</div>
		<ul id="cmd-list" role="listbox" class="max-h-80 overflow-y-auto p-1">
			{#each entries as e, idx (e.key)}
				{@const Icon = e.icon}
				<!-- Keyboard selection is handled by the combobox input above. -->
				<!-- svelte-ignore a11y_click_events_have_key_events -->
				<li
					id="cmd-item-{idx}"
					role="option"
					aria-selected={idx === selected}
					class="flex cursor-pointer items-center gap-2 rounded-md px-2 py-1.5 text-sm {idx === selected
						? 'bg-accent text-accent-foreground'
						: 'text-foreground/80'}"
					onmousemove={() => (selected = idx)}
					onclick={() => choose(e)}
				>
					<Icon class="size-4 shrink-0 text-muted-foreground" />
					<span class="flex-1 truncate">{e.label}</span>
					{#if idx === selected}
						<CornerDownLeftIcon class="size-3.5 text-muted-foreground" />
					{:else}
						<span class="text-xs text-muted-foreground">{e.hint}</span>
					{/if}
				</li>
			{:else}
				<li class="px-2 py-6 text-center text-sm text-muted-foreground">No matching page.</li>
			{/each}
		</ul>
		<div class="flex items-center gap-3 border-t px-3 py-1.5 text-[0.7rem] text-muted-foreground">
			<span><kbd class="kbd">↑</kbd> <kbd class="kbd">↓</kbd> to move</span>
			<span><kbd class="kbd">↵</kbd> to open</span>
			<span><kbd class="kbd">esc</kbd> to close</span>
			<span class="ml-auto"><kbd class="kbd">G</kbd> then a letter to jump</span>
		</div>
	</Dialog.Content>
</Dialog.Root>

<style>
	.kbd {
		border: 1px solid var(--border);
		border-radius: 4px;
		padding: 0 4px;
		font-family: inherit;
		font-size: 0.65rem;
	}
</style>
