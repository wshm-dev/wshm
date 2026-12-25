<script lang="ts" module>
	import type { AiModel } from '$lib/api';

	export type ModelList =
		| { state: 'loading' }
		| { state: 'ok'; models: AiModel[] }
		| { state: 'error'; error: string };
</script>

<script lang="ts">
	import { resolveAiModel, type AiProvider, type AiResolved } from '$lib/api';
	import { t } from '$lib/i18n';
	import SearchPicker, { type PickerItem } from '$lib/components/SearchPicker.svelte';
	import { Button } from '$lib/components/ui/button';
	import { Label } from '$lib/components/ui/label';
	import { Switch } from '$lib/components/ui/switch';

	let {
		id,
		label,
		provider,
		list,
		value,
		inherit,
		listErrorShown = false,
		onchange,
		onretry
	}: {
		id: string;
		/** Accessible name. */
		label: string;
		provider: AiProvider;
		list: ModelList | undefined;
		/** null: what `inherit` says. */
		value: string | null;
		/** `same`: the field above, which already tells about the versions. */
		inherit: { model: string; label: string; same?: boolean } | null;
		/** Another field already shows why the list cannot be read. */
		listErrorShown?: boolean;
		onchange: (value: string | null) => void;
		onretry: () => void;
	} = $props();

	const INHERIT = '(inherit)'; // no model has parentheses

	let noKey = $derived(provider.needs_key && !provider.has_key);
	let shown = $derived(value ?? inherit?.model ?? '');
	let isPattern = $derived(shown.includes('*'));

	let info = $state<AiResolved | null>(null);
	$effect(() => {
		const [p, model, state] = [provider.id, shown, list?.state];
		let current = true;
		info = null;
		// Without a key there is no list; while it loads, wait for it.
		if (model && state !== 'loading' && !(noKey && state !== 'ok')) {
			resolveAiModel(p, model)
				.catch((e) => ({ resolved: null, error: String(e.message ?? e), listed: null, latest: null }))
				.then((r) => {
					if (current) info = r;
				});
		}
		return () => (current = false);
	});

	let models = $derived(list?.state === 'ok' ? list.models : []);
	let items: PickerItem[] = $derived([
		...(inherit ? [{ value: INHERIT, label: inherit.label, hint: inherit.model }] : []),
		...provider.model_aliases.map((m) => ({
			value: m,
			label: m,
			mono: true,
			group: $t('settings.ai.model.latestGroup')
		})),
		...models.map((m) => ({
			value: m.id,
			label: m.id,
			mono: true,
			group: $t('settings.ai.model.listGroup'),
			hint: m.deprecated ? $t('settings.ai.model.ending') : tokens(m.context)
		}))
	]);

	function tokens(n?: number): string | undefined {
		if (!n) return undefined;
		return n >= 1e6 ? `${+(n / 1e6).toFixed(1)}M` : `${Math.round(n / 1000)}k`;
	}

	function pick(v: string) {
		onchange(v === INHERIT || v === inherit?.model ? null : v);
	}

	let sameAsAbove = $derived(value === null && !!inherit?.same);
	/** Newest version, when the list tells. */
	let follow = $derived(list?.state === 'error' ? null : isPattern ? info?.resolved : info?.latest?.model);
</script>

{#snippet notice()}
	{#if list?.state === 'loading'}
		<span role="status">{$t('settings.ai.model.loading')}</span>
	{:else if noKey}
		{$t('settings.ai.model.noKey')}
	{:else if list?.state === 'error'}
		<p class="break-words">{list.error}</p>
		<Button variant="outline" size="sm" class="mt-2 h-7 text-foreground" onclick={onretry}>{$t('settings.ai.model.retry')}</Button>
	{:else}
		{$t('settings.ai.model.noList')}
	{/if}
{/snippet}

<SearchPicker
	{id}
	{items}
	value={value ?? INHERIT}
	{label}
	placeholder={$t('settings.ai.model.search')}
	custom={(typed) => $t('settings.ai.model.use').replace('{model}', typed)}
	notice={list?.state === 'ok' || provider.model_aliases.length ? undefined : notice}
	onpick={pick}
>
	{#if value === null && inherit}
		{inherit.label}{#if inherit.model}<span class="ml-2 font-mono text-xs text-muted-foreground">{inherit.model}</span>{/if}
	{:else if shown}
		<span class="font-mono text-xs">{shown}</span>
	{:else}
		<span class="text-muted-foreground">{$t('settings.ai.model.choose')}</span>
	{/if}
</SearchPicker>

{#if follow && !sameAsAbove}
	<div class="mt-2 flex items-start gap-2">
		<Switch
			id="{id}-latest"
			size="sm"
			class="mt-0.5"
			bind:checked={() => isPattern, (on) => pick(on ? (info?.latest?.pattern ?? shown) : follow)}
		/>
		<div class="min-w-0 text-xs">
			<Label for="{id}-latest" class="text-xs">{$t('settings.ai.model.latest')}</Label>
			<p class="mt-0.5 break-words text-muted-foreground">
				{(isPattern ? $t('settings.ai.model.latestOn') : $t('settings.ai.model.latestOff')).replace('{model}', follow)}
			</p>
		</div>
	</div>
{/if}
{#if list?.state === 'error' && !noKey && !provider.model_aliases.length}
	{#if !listErrorShown}
		<div class="mt-2 text-xs text-destructive">{@render notice()}</div>
	{/if}
{:else if sameAsAbove}
	<!-- The field above says it all. -->
{:else if info?.error}
	<p class="mt-2 text-xs break-words text-destructive">{info.error}</p>
{:else if info?.listed === false}
	<p class="mt-2 text-xs text-muted-foreground">{$t('settings.ai.model.unlisted').replace('{provider}', provider.name)}</p>
{/if}
