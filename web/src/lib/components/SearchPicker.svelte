<script lang="ts" module>
	export interface PickerItem {
		value: string;
		label: string;
		hint?: string;
		group?: string;
		/** Names, not sentences: shown in the fixed-width font. */
		mono?: boolean;
	}
</script>

<script lang="ts">
	import type { Snippet } from 'svelte';
	import { Command, Popover } from 'bits-ui';
	import { Button } from '$lib/components/ui/button';
	import CheckIcon from '@lucide/svelte/icons/check';
	import ChevronsUpDownIcon from '@lucide/svelte/icons/chevrons-up-down';
	import SearchIcon from '@lucide/svelte/icons/search';
	import { t } from '$lib/i18n';

	/** A select with a search field. `custom` turns what was typed into one more
	 *  choice; `notice` says why the list is empty or incomplete. */
	let {
		id,
		items,
		value,
		label,
		placeholder,
		custom,
		notice,
		onpick,
		disabled = false,
		children
	}: {
		id: string;
		items: PickerItem[];
		value: string | null;
		/** Accessible name of the list. */
		label: string;
		placeholder: string;
		custom?: (typed: string) => string;
		notice?: Snippet;
		onpick: (value: string) => void;
		disabled?: boolean;
		/** What the closed field shows. */
		children: Snippet;
	} = $props();

	/** Longer lists are cut: typing is faster than scrolling 400 names. */
	const SHOWN = 100;

	let open = $state(false);
	let query = $state('');
	/** Row under the keyboard: the current choice when the list opens. */
	let active = $state('');

	let found = $derived.by(() => {
		const words = query.toLowerCase().split(/\s+/).filter(Boolean);
		const first = (i: PickerItem) => i.label.toLowerCase().startsWith(words[0] ?? '');
		return items
			.filter((i) => {
				const text = `${i.label} ${i.value} ${i.hint ?? ''}`.toLowerCase();
				return words.every((w) => text.includes(w));
			})
			.sort((a, b) => +first(b) - +first(a)); // "openai": OpenAI before Azure OpenAI
	});
	let groups = $derived.by(() => {
		const byName = new Map<string, PickerItem[]>();
		for (const i of found.slice(0, SHOWN)) {
			const name = i.group ?? '';
			byName.set(name, [...(byName.get(name) ?? []), i]);
		}
		return [...byName];
	});
	let typed = $derived(query.trim());
	let offerTyped = $derived(!!custom && !!typed && !items.some((i) => i.value === typed));

	function pick(v: string) {
		open = false;
		onpick(v);
	}
</script>

{#snippet row(i: PickerItem)}
	<Command.Item
		value={i.value}
		onSelect={() => pick(i.value)}
		class="flex cursor-pointer items-center gap-2 rounded-md px-2 py-1.5 text-sm outline-none aria-selected:bg-accent aria-selected:text-accent-foreground"
	>
		<CheckIcon class="size-4 shrink-0 {i.value === value ? '' : 'invisible'}" />
		<span class="min-w-0 flex-1 break-words {i.mono ? 'font-mono text-xs' : ''}">{i.label}</span>
		{#if i.hint}<span class="shrink-0 text-xs text-muted-foreground">{i.hint}</span>{/if}
	</Command.Item>
{/snippet}

<Popover.Root
	bind:open
	onOpenChange={(o) => {
		if (!o) return;
		query = '';
		active = (items.find((i) => i.value === value) ?? items[0])?.value ?? '';
	}}
>
	<Popover.Trigger {id} {disabled}>
		{#snippet child({ props })}
			<Button {...props} variant="outline" class="h-auto min-h-9 w-full justify-between gap-2 px-3 py-1.5 text-left font-normal whitespace-normal">
				<span class="min-w-0 flex-1 break-words">{@render children()}</span>
				<ChevronsUpDownIcon class="size-4 shrink-0 text-muted-foreground" />
			</Button>
		{/snippet}
	</Popover.Trigger>
	<Popover.Portal>
		<Popover.Content
			align="start"
			sideOffset={4}
			class="z-50 w-(--bits-popover-anchor-width) rounded-md bg-popover text-popover-foreground shadow-md ring-1 ring-foreground/10 outline-none"
		>
			<Command.Root {label} shouldFilter={false} loop bind:value={active}>
				<div class="flex items-center gap-2 border-b px-3">
					<SearchIcon class="size-4 shrink-0 text-muted-foreground" />
					<Command.Input
						bind:value={query}
						{placeholder}
						class="h-9 w-full bg-transparent text-sm outline-none placeholder:text-muted-foreground"
					/>
				</div>
				{#if notice}<div class="border-b px-3 py-2 text-xs text-muted-foreground">{@render notice()}</div>{/if}
				<Command.List class="max-h-72 overflow-y-auto p-1">
					{#each groups as [name, rows] (name)}
						<Command.Group value={name || 'all'}>
							{#if name}
								<Command.GroupHeading class="px-2 pt-2 pb-1 text-xs text-muted-foreground">{name}</Command.GroupHeading>
							{/if}
							<Command.GroupItems>
								{#each rows as i (i.value)}{@render row(i)}{/each}
							</Command.GroupItems>
						</Command.Group>
					{/each}
					{#if offerTyped && custom}
						{@render row({ value: typed, label: custom(typed) })}
					{:else if found.length === 0 && typed}
						<p class="px-2 py-4 text-center text-sm text-muted-foreground">{$t('picker.none')}</p>
					{/if}
				</Command.List>
				{#if found.length > SHOWN}
					<p class="border-t px-3 py-1.5 text-xs text-muted-foreground">
						{$t('picker.more').replace('{n}', String(found.length - SHOWN))}
					</p>
				{/if}
			</Command.Root>
		</Popover.Content>
	</Popover.Portal>
</Popover.Root>
