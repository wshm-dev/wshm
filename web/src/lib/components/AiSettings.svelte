<script lang="ts">
	import { onMount, tick } from 'svelte';
	import { toast } from 'svelte-sonner';
	import {
		ApiError,
		deleteSecret,
		fetchAiConfig,
		fetchAiModels,
		fetchAiProviders,
		fetchMe,
		fetchSecrets,
		putSecret,
		removeAnthropicToken,
		resolveAiModel,
		saveAiConfig,
		setAnthropicToken,
		testAiProvider,
		type AiChoice,
		type AiProvider,
		type AiRepo,
		type AiTask,
		type AiTaskStatus,
		type Me,
		type SecretRecord
	} from '$lib/api';
	import { t } from '$lib/i18n';
	import { can } from '$lib/permissions';
	import { authStatus, refreshAuthStatus, selectedRepo } from '$lib/stores';
	import ModelPicker, { type ModelList } from '$lib/components/ModelPicker.svelte';
	import SearchPicker from '$lib/components/SearchPicker.svelte';
	import * as Alert from '$lib/components/ui/alert';
	import { Button } from '$lib/components/ui/button';
	import * as Card from '$lib/components/ui/card';
	import * as Collapsible from '$lib/components/ui/collapsible';
	import { Input } from '$lib/components/ui/input';
	import { Label } from '$lib/components/ui/label';
	import * as RadioGroup from '$lib/components/ui/radio-group';
	import ChevronRightIcon from '@lucide/svelte/icons/chevron-right';
	import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert';

	/** `onkeyschange`: a key was saved or removed in the secret store. */
	let { onkeyschange }: { onkeyschange?: () => void } = $props();

	const TASKS: AiTask[] = ['triage', 'analysis', 'review', 'fix'];

	let me = $state<Me | null>(null);
	let all = $state<AiRepo[] | null>(null);
	let providers: AiProvider[] = $state([]);
	let loadError = $state<string | null>(null);

	/** `secrets` is null while unknown, or when the store is closed. */
	let secrets = $state<SecretRecord[] | null>(null);
	let storeClosed = $state(false);

	let admin = $derived(can(me?.role, 'editAiProvider'));
	let repos = $derived.by(() => {
		const one = all?.filter((r) => r.repo === $selectedRepo) ?? [];
		return one.length ? one : (all ?? []);
	});
	/** Inside a sentence. */
	let scope = $derived(repos.length === 1 ? repos[0].repo : $t('settings.ai.scope.every'));

	const byId = (id: string) => providers.find((p) => p.id === id);
	const nameOf = (id: string) => byId(id)?.name ?? id;
	const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

	async function load() {
		try {
			[all, providers] = await Promise.all([fetchAiConfig(), fetchAiProviders()]);
			loadError = null;
		} catch (e) {
			loadError = message(e);
		}
	}
	async function loadSecrets() {
		if (!admin) return;
		try {
			secrets = (await fetchSecrets()).secrets;
			storeClosed = false;
		} catch (e) {
			secrets = null;
			storeClosed = e instanceof ApiError && e.status === 503;
		}
	}

	onMount(async () => {
		me = await fetchMe().catch(() => null);
		void loadSecrets();
	});
	// The providers and the lists follow the config of the repo.
	$effect(() => {
		void $selectedRepo;
		draft = null;
		lists = {};
		real = {};
		void load();
	});

	// ---- What serves now -------------------------------------------------

	/** Tasks with the same answer share a row. */
	function rows(r: AiRepo): { tasks: AiTask[]; s: AiTaskStatus }[] {
		const same = new Map<string, AiTask[]>();
		for (const task of TASKS) {
			const key = JSON.stringify(r.effective[task]);
			same.set(key, [...(same.get(key) ?? []), task]);
		}
		return [...same.values()].map((tasks) => ({ tasks, s: r.effective[tasks[0]] }));
	}
	/** Repos with the same answer share a block. */
	let blocks = $derived.by(() => {
		const same = new Map<string, AiRepo[]>();
		for (const r of repos) {
			const key = JSON.stringify([r.effective, r.override]);
			same.set(key, [...(same.get(key) ?? []), r]);
		}
		return [...same.values()];
	});
	let chosenHere = $derived(repos.filter((r) => r.override));

	const lacksKey = (id: string) => {
		const p = byId(id);
		return !!p && p.needs_key && !p.has_key;
	};

	/** Models behind the patterns the daemon has not looked up yet. */
	let real: Record<string, { model: string | null; error: string | null }> = $state({});
	$effect(() => {
		const found = real; // an answer that comes after a reset is lost
		for (const r of repos) {
			for (const s of Object.values(r.effective)) {
				const key = `${s.provider} ${s.model}`;
				if (s.resolved || s.warning || !s.model.includes('*') || lacksKey(s.provider) || key in found) continue;
				found[key] = { model: null, error: null };
				resolveAiModel(s.provider, s.model)
					.then((i) => (found[key] = { model: i.resolved, error: i.error }))
					.catch((e) => (found[key] = { model: null, error: message(e) }));
			}
		}
	});

	// ---- The form --------------------------------------------------------

	type Draft = { provider: string; model: string | null; tasks: Partial<Record<AiTask, string>> };
	let draft = $state<Draft | null>(null);
	let lists: Record<string, ModelList> = $state({});
	let tasksOpen = $state(false);
	let saving = $state(false);
	let saveError = $state<string | null>(null);
	let testing = $state(false);
	let tested = $state<Awaited<ReturnType<typeof testAiProvider>> | null>(null);

	let provider = $derived(draft ? byId(draft.provider) : undefined);
	/** Auto-fix runs in a tool of its own, set by `[fix] tool`. */
	let fixProvider = $derived(repos[0] ? byId(repos[0].effective.fix.provider) : undefined);

	async function open(focus = 'ai-provider', change: Partial<Draft> = {}) {
		const r = repos[0];
		// Repos that differ have no common choice to start from.
		const saved = blocks.length === 1 ? r.override : null;
		draft = {
			provider: saved?.provider ?? r.toml.provider,
			model: saved?.model ?? null,
			tasks: { ...saved?.tasks },
			...change
		};
		tasksOpen = Object.keys(draft.tasks).length > 0;
		resetProvider();
		await tick();
		(document.getElementById(focus) ?? document.getElementById('ai-provider'))?.focus();
	}
	/** The model the daemon proposes instead of one that is gone. */
	function replace(tasks: AiTask[], model: string) {
		if (tasks.includes('triage') && tasks.includes('analysis') && tasks.includes('review')) {
			return open('ai-model', { model });
		}
		const saved = repos[0].override?.tasks;
		return open('ai-save', { tasks: { ...saved, ...Object.fromEntries(tasks.map((task) => [task, model])) } });
	}
	async function close() {
		draft = null;
		await tick();
		document.getElementById('ai-change')?.focus();
	}

	function resetProvider() {
		tested = null;
		saveError = null;
		keyValue = '';
		keyError = null;
		replacingKey = false;
		if (provider) void loadModels(provider);
		if (fixProvider) void loadModels(fixProvider);
	}

	function pickProvider(id: string) {
		if (!draft || id === draft.provider) return;
		// The models of the other provider mean nothing here.
		const fix = draft.tasks.fix;
		draft = { provider: id, model: null, tasks: fix ? { fix } : {} };
		if (!inherit) draft.model = byId(id)?.default_model ?? null;
		resetProvider();
	}

	async function loadModels(p: AiProvider, refresh = false) {
		if (!p.lists_models || p.model_aliases.length || (lists[p.id] && !refresh)) return;
		lists[p.id] = { state: 'loading' };
		try {
			lists[p.id] = { state: 'ok', models: await fetchAiModels(p.id, refresh) };
		} catch (e) {
			lists[p.id] = { state: 'error', error: message(e) };
		}
	}

	/** What an unset model means. null: not the same thing in every repo. */
	let inherit = $derived.by(() => {
		if (!provider) return null;
		const own = repos.filter((r) => r.toml.provider === provider.id);
		const toml = new Set(own.map((r) => r.toml.model));
		if (own.length && (own.length < repos.length || toml.size > 1)) return null;
		const [model] = toml;
		if (model) return { model, label: $t('settings.ai.model.fromToml') };
		const { default_model } = provider;
		if (!default_model && provider.needs_key) return null;
		return { model: default_model ?? '', label: $t('settings.ai.model.default').replace('{provider}', provider.name) };
	});
	function inheritTask(task: AiTask) {
		const toml = new Set(repos.map((r) => r.toml.tasks[task] ?? ''));
		const [model] = toml;
		const fromToml = toml.size === 1 && model && { model, label: $t('settings.ai.model.fromToml') };
		if (task === 'fix') {
			return fromToml || { model: '', label: $t('settings.ai.model.default').replace('{provider}', fixProvider?.name ?? '') };
		}
		const same = repos.every((r) => r.toml.provider === draft?.provider);
		if (!draft?.model && same && fromToml) return fromToml;
		return { model: draft?.model ?? inherit?.model ?? '', label: $t('settings.ai.model.same'), same: true };
	}
	function setTask(task: AiTask, model: string | null) {
		if (!draft) return;
		if (model) draft.tasks[task] = model;
		else delete draft.tasks[task];
	}

	let ready = $derived(!!provider && (!!draft?.model || !!inherit));

	async function save() {
		if (!draft) return;
		saving = true;
		saveError = null;
		const { provider: id, model, tasks } = draft;
		const asToml = !model && !Object.keys(tasks).length && repos.every((r) => r.toml.provider === id);
		const choice: AiChoice = { provider: id, model: model ?? undefined, tasks };
		try {
			await saveAiConfig(asToml ? null : choice);
			await load();
			toast.success($t('settings.ai.saved').replace('{scope}', scope));
			void close();
		} catch (e) {
			saveError = message(e);
		}
		saving = false;
	}

	async function reset() {
		if (!confirm($t('settings.ai.reset.confirm').replace('{scope}', scope))) return;
		try {
			await saveAiConfig(null);
			await load();
			toast.success($t('settings.ai.reset.done').replace('{scope}', scope));
		} catch (e) {
			toast.error(message(e));
		}
	}

	async function test() {
		if (!draft) return;
		testing = true;
		tested = null;
		try {
			tested = await testAiProvider(draft.provider, draft.model ?? inherit?.model ?? null);
		} catch (e) {
			tested = { ok: false, error: message(e), duration_ms: 0 };
		}
		testing = false;
	}

	// ---- The key ---------------------------------------------------------

	let keyValue = $state('');
	let keyKind: 'oauth' | 'api_key' = $state('oauth');
	let replacingKey = $state(false);
	let savingKey = $state(false);
	let keyError = $state<string | null>(null);

	let takesKey = $derived(!!provider && (provider.key_env.length > 0 || provider.subscription !== null));
	let savedKey = $derived(
		secrets?.find((s) => s.scope === 'global' && provider?.key_env.some((k) => k.toLowerCase() === s.key))
	);
	/** The routes of Anthropic also keep its token without a secret store. */
	let ownRoutes = $derived(!!provider && provider.subscription !== null);
	let removable = $derived(ownRoutes ? !!$authStatus?.anthropic : !!savedKey);
	let keyState = $derived.by(() => {
		if (!provider) return '';
		if (provider.subscription) return $t('settings.ai.key.subscription');
		if (savedKey) return $t('settings.ai.key.saved');
		if (provider.has_key) return $t('settings.ai.key.server');
		return provider.needs_key ? $t('settings.ai.key.none') : $t('settings.ai.key.optional');
	});
	let keyForm = $derived(!!provider && (replacingKey || (provider.needs_key && !provider.has_key)));

	async function toggleKey() {
		replacingKey = !replacingKey;
		keyValue = '';
		await tick();
		document.getElementById('ai-key')?.focus();
	}
	async function changeKey(change: (p: AiProvider) => Promise<unknown>) {
		if (!provider) return;
		savingKey = true;
		keyError = null;
		try {
			await change(provider);
			keyValue = '';
			replacingKey = false;
			await Promise.all([load(), loadSecrets(), refreshAuthStatus()]);
			onkeyschange?.();
			tested = null;
			await loadModels(provider, true);
			real = {};
		} catch (e) {
			keyError = message(e);
		}
		savingKey = false;
	}
	function saveKey() {
		const value = keyValue.trim();
		if (!value) return;
		void changeKey((p) =>
			ownRoutes
				? setAnthropicToken(value, keyKind)
				: putSecret({ scope: 'global', key: p.key_env[0].toLowerCase(), value })
		);
	}
	function removeKey() {
		if (!provider || !confirm($t('settings.ai.key.remove.confirm').replace('{provider}', provider.name))) return;
		void changeKey(async () => {
			if (ownRoutes) await removeAnthropicToken();
			else if (savedKey) await deleteSecret(savedKey.id);
		});
	}
</script>

{#snippet field(id: string, label: string, control: import('svelte').Snippet)}
	<div class="grid gap-1.5 sm:grid-cols-[8.5rem_minmax(0,1fr)] sm:gap-4">
		<Label for={id} class="self-start text-sm sm:pt-2.5">{label}</Label>
		<div class="min-w-0">{@render control()}</div>
	</div>
{/snippet}

{#snippet status(r: AiRepo)}
	<dl class="divide-y">
		{#each rows(r) as { tasks, s } (tasks[0])}
			{const looked = $derived(real[`${s.provider} ${s.model}`])}
			{const model = $derived(s.resolved ?? looked?.model)}
			<div class="grid gap-1 py-2.5 first:pt-0 last:pb-0 sm:grid-cols-[12rem_minmax(0,1fr)] sm:gap-4">
				<dt class="text-sm text-muted-foreground">
					{tasks.map((task) => $t(`settings.ai.task.${task}`)).join(', ')}
				</dt>
				<dd class="min-w-0 text-sm">
					<div class="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
						<span class="font-medium">{nameOf(s.provider)}</span>
						{#if s.model}
							<span class="font-mono text-xs break-all">{s.model}</span>
							{#if model && model !== s.model}
								<span class="text-xs text-muted-foreground">
									{$t('settings.ai.now.today')} <span class="font-mono break-words text-foreground">{model}</span>
								</span>
							{/if}
							<span class="text-xs text-muted-foreground sm:ml-auto">{$t(`settings.ai.source.${s.source}`)}</span>
						{:else}
							<span class="text-xs text-muted-foreground">{$t('settings.ai.now.ownModel')}</span>
						{/if}
					</div>
					{#if lacksKey(s.provider)}
						{@render warn($t('settings.ai.now.noKey').replace('{provider}', nameOf(s.provider)))}
						{#if admin && blocks.length === 1}
							<Button variant="outline" size="sm" class="mt-1.5 h-7 text-xs" onclick={() => open('ai-key')}>
								{$t('settings.ai.addKey')}
							</Button>
						{/if}
					{:else if s.warning || (!model && looked?.error)}
						{@render warn(s.warning ?? looked?.error ?? '')}
						{#if admin && blocks.length === 1 && s.replacements.length}
							<div class="mt-1.5 flex flex-wrap gap-1.5">
								{#each s.replacements as m (m)}
									<Button variant="outline" size="sm" class="h-7 text-xs" onclick={() => replace(tasks, m)}>
										{$t('settings.ai.now.replace').replace('{model}', m)}
									</Button>
								{/each}
							</div>
						{/if}
					{/if}
				</dd>
			</div>
		{/each}
	</dl>
{/snippet}

{#snippet warn(text: string)}
	<p class="mt-1 flex items-start gap-1.5 text-xs text-amber-700 dark:text-amber-400">
		<TriangleAlertIcon class="mt-px size-3.5 shrink-0" />
		<span class="min-w-0 break-words">{text}</span>
	</p>
{/snippet}

{#snippet providerControl()}
	<SearchPicker
		id="ai-provider"
		label={$t('settings.ai.provider')}
		placeholder={$t('settings.ai.provider.search')}
		value={draft?.provider ?? null}
		items={providers
			.map((p) => ({ p, rank: p.has_key ? 0 : p.needs_key ? 2 : 1 }))
			.sort((a, b) => a.rank - b.rank || a.p.name.localeCompare(b.p.name))
			.map(({ p, rank }) => ({
				value: p.id,
				label: p.name,
				group: $t(`settings.ai.provider.group${rank}`)
			}))}
		onpick={pickProvider}
	>
		{draft ? nameOf(draft.provider) : ''}
	</SearchPicker>
{/snippet}

{#snippet keyControl()}
	{#if provider}
		{const names = $derived(provider.key_env.join(' / '))}
		<div class="flex flex-wrap items-center gap-x-2 gap-y-1.5 sm:min-h-9">
			<span class="text-sm">{keyState}</span>
			{#if provider.has_key || !provider.needs_key}
				<Button variant="outline" size="sm" class="h-7 text-xs" aria-expanded={keyForm} onclick={toggleKey}>
					{keyForm ? $t('common.cancel') : provider.has_key ? $t('settings.ai.key.replace') : $t('settings.ai.addKey')}
				</Button>
			{/if}
			{#if removable}
				<Button variant="ghost" size="sm" class="h-7 text-xs text-destructive" disabled={savingKey} onclick={removeKey}>
					{$t('settings.ai.key.remove')}
				</Button>
			{/if}
		</div>
		{#if keyForm}
			{#if storeClosed && !ownRoutes}
				<div class="mt-1.5 space-y-1 text-xs text-muted-foreground">
					<p>{$t('settings.ai.key.closed')}</p>
					<ul class="list-disc space-y-1 pl-4">
						<li>{$t('settings.ai.key.closed.env')} <code class="font-mono break-words text-foreground">{names}</code></li>
						<li>
							{$t('settings.ai.key.closed.store')} <code class="font-mono break-words text-foreground">WSHM_MASTER_KEY</code>
							({$t('settings.ai.key.closed.make')} <code class="font-mono text-foreground">openssl rand -hex 32</code>)
						</li>
					</ul>
					<p>{$t('settings.ai.key.closed.restart')}</p>
				</div>
			{:else}
				<form
					class="mt-1.5 space-y-2"
					onsubmit={(e) => {
						e.preventDefault();
						saveKey();
					}}
				>
					{#if ownRoutes}
						<RadioGroup.Root
							value={keyKind}
							onValueChange={(v) => (keyKind = v as typeof keyKind)}
							aria-label={$t('settings.ai.key')}
							class="flex flex-wrap gap-x-4 gap-y-1"
						>
							<div class="flex items-center gap-2">
								<RadioGroup.Item value="oauth" id="ai-key-oauth" />
								<Label for="ai-key-oauth" class="text-xs font-normal">{$t('settings.ai.key.kind.oauth')}</Label>
							</div>
							<div class="flex items-center gap-2">
								<RadioGroup.Item value="api_key" id="ai-key-api" />
								<Label for="ai-key-api" class="text-xs font-normal">{$t('settings.ai.key.kind.api')}</Label>
							</div>
						</RadioGroup.Root>
					{/if}
					<div class="flex gap-2">
						<Input
							id="ai-key"
							type="password"
							autocomplete="new-password"
							aria-label={ownRoutes && keyKind === 'oauth' ? $t('settings.ai.key.kind.oauth') : names}
							placeholder={ownRoutes && keyKind === 'oauth' ? '' : names}
							bind:value={keyValue}
							disabled={savingKey}
							class="min-w-0 flex-1"
						/>
						<Button type="submit" variant="outline" disabled={savingKey || !keyValue.trim()}>
							{savingKey ? $t('common.saving') : $t('settings.ai.key.save')}
						</Button>
					</div>
					<p class="text-xs text-muted-foreground">
						{#if ownRoutes && keyKind === 'oauth'}
							{$t('settings.ai.key.oauthHow')} <code class="font-mono text-foreground">claude setup-token</code>.
						{:else if provider.key_url}
							<a href={provider.key_url} target="_blank" rel="noopener noreferrer" class="underline"
								>{$t('settings.ai.key.create').replace('{provider}', provider.name)}</a
							>.
						{/if}
						{storeClosed ? $t('settings.ai.key.plain') : $t('settings.ai.key.encrypted')}
					</p>
				</form>
			{/if}
		{/if}
		{#if keyError}
			<p class="mt-1.5 text-xs break-words text-destructive" role="alert">{keyError}</p>
		{/if}
	{/if}
{/snippet}

{#snippet modelControl()}
	{#if provider && draft}
		<ModelPicker
			id="ai-model"
			label={$t('settings.ai.model')}
			{provider}
			list={lists[provider.id]}
			value={draft.model}
			{inherit}
			onchange={(m) => {
				if (draft) draft.model = m;
				tested = null;
				saveError = null;
			}}
			onretry={() => provider && loadModels(provider, true)}
		/>
	{/if}
{/snippet}

{#if loadError}
	<Alert.Root variant="destructive">
		<Alert.Description>
			<p>{loadError}</p>
			<Button variant="outline" size="sm" class="mt-2 h-7" onclick={load}>{$t('settings.ai.model.retry')}</Button>
		</Alert.Description>
	</Alert.Root>
{:else if !all}
	<p class="text-sm text-muted-foreground">{$t('common.loading')}</p>
{:else if all.length === 0}
	<p class="text-sm text-muted-foreground">
		{$t('settings.ai.noRepo')} <a href="/settings?tab=repos" class="underline">{$t('settings.tabs.repos')}</a>
	</p>
{:else}
	<div class="max-w-3xl space-y-3">
		{#if all.length > 1}
			<div class="grid gap-1.5 sm:grid-cols-[8.5rem_minmax(0,20rem)] sm:items-center sm:gap-4">
				<Label for="ai-scope" class="text-sm">{$t('settings.ai.scope')}</Label>
				<SearchPicker
					id="ai-scope"
					label={$t('settings.ai.scope')}
					placeholder={$t('settings.ai.scope.search')}
					value={repos.length === 1 ? repos[0].repo : '(all)'}
					items={[
						{ value: '(all)', label: $t('settings.ai.scope.all') },
						...all.map((r) => ({ value: r.repo, label: r.repo }))
					]}
					onpick={(v) => selectedRepo.set(v === '(all)' ? null : v)}
				>
					{repos.length === 1 ? scope : $t('settings.ai.scope.all')}
				</SearchPicker>
			</div>
		{/if}

		{#if !draft}
			<Card.Root>
				<Card.Header>
					<Card.Title>{$t('settings.ai.now')}</Card.Title>
				</Card.Header>
				<Card.Content class="space-y-4">
					{#if blocks.length > 1}
						<p class="text-sm text-muted-foreground">{$t('settings.ai.now.differ')}{admin ? ` ${$t('settings.ai.now.differ.pick')}` : ''}</p>
					{/if}
					{#each blocks as block (block[0].repo)}
						<div>
							{#if blocks.length > 1}
								<h3 class="mb-2 text-sm font-semibold break-words">{block.map((r) => r.repo).join(', ')}</h3>
							{/if}
							{@render status(block[0])}
						</div>
					{/each}
					{#if admin}
						<div class="flex flex-wrap items-center gap-2 border-t pt-3">
							<Button id="ai-change" size="sm" onclick={() => open()}>{$t('settings.ai.change')}</Button>
							{#if chosenHere.length}
								<Button variant="outline" size="sm" onclick={reset}>{$t('settings.ai.reset')}</Button>
							{/if}
						</div>
					{/if}
				</Card.Content>
			</Card.Root>
		{:else}
			<Card.Root>
				<Card.Header>
					<Card.Title>{$t('settings.ai.form').replace('{scope}', scope)}</Card.Title>
					{#if repos.length > 1 && chosenHere.length && blocks.length > 1}
						<Card.Description>
							{$t('settings.ai.form.replaces').replace('{repos}', chosenHere.map((r) => r.repo).join(', '))}
						</Card.Description>
					{/if}
				</Card.Header>
				<Card.Content class="space-y-4">
					{@render field('ai-provider', $t('settings.ai.provider'), providerControl)}
					{#if provider}
						{#if takesKey}
							{@render field('ai-key', $t('settings.ai.key'), keyControl)}
						{:else}
							<p class="text-xs text-muted-foreground sm:pl-[9.5rem]">
								{$t(['cli', 'local'].includes(provider.api) ? 'settings.ai.key.tool' : 'settings.ai.key.unnamed')}
							</p>
						{/if}
						{@render field('ai-model', $t('settings.ai.model'), modelControl)}

						<Collapsible.Root bind:open={tasksOpen}>
							<Collapsible.Trigger class="flex items-center gap-1 rounded-sm text-sm text-muted-foreground hover:text-foreground">
								<ChevronRightIcon class="size-4 transition-transform {tasksOpen ? 'rotate-90' : ''}" />
								{$t('settings.ai.tasks')}
							</Collapsible.Trigger>
							<Collapsible.Content class="space-y-4 pt-3">
								{#each TASKS as task (task)}
									{const p = $derived(task === 'fix' ? fixProvider : provider)}
									{#if p}
										{#snippet control()}
											<ModelPicker
												id="ai-model-{task}"
												label={$t(`settings.ai.task.${task}`)}
												provider={p}
												list={lists[p.id]}
												value={draft?.tasks[task] ?? null}
												inherit={inheritTask(task)}
												listErrorShown={p === provider}
												onchange={(m) => setTask(task, m)}
												onretry={() => loadModels(p, true)}
											/>
											{#if task === 'fix'}
												<p class="mt-1.5 text-xs text-muted-foreground">{$t('settings.ai.tasks.fix').replace('{tool}', p.name)}</p>
											{/if}
										{/snippet}
										{@render field(`ai-model-${task}`, $t(`settings.ai.task.${task}`), control)}
									{/if}
								{/each}
							</Collapsible.Content>
						</Collapsible.Root>
					{/if}

					<div class="space-y-3 border-t pt-4">
						<div class="flex flex-wrap items-center gap-2">
							<Button id="ai-save" disabled={saving || !ready} onclick={save}>
								{saving ? $t('common.saving') : $t('settings.ai.save').replace('{scope}', scope)}
							</Button>
							<Button variant="ghost" onclick={close}>{$t('common.cancel')}</Button>
						</div>
						{#if saveError}
							<p class="text-sm break-words text-destructive" role="alert">{saveError}</p>
						{/if}
						{#if provider}
							<div class="flex flex-wrap items-center gap-x-3 gap-y-1.5">
								<Button variant="outline" size="sm" disabled={testing || !ready || lacksKey(provider.id)} onclick={test}>
									{testing ? $t('settings.ai.test.running') : $t('settings.ai.test')}
								</Button>
								<span class="text-xs text-muted-foreground">
									{$t(provider.needs_key ? 'settings.ai.test.cost' : 'settings.ai.test.plan').replace('{provider}', provider.name)}
								</span>
							</div>
						{/if}
						<div role="status" class="text-sm">
							{#if tested?.ok}
								<p class="text-green-700 dark:text-green-400">
									{$t('settings.ai.test.ok')
										.replace('{model}', tested.model ?? provider?.name ?? '')
										.replace('{seconds}', (tested.duration_ms / 1000).toFixed(1))}
								</p>
							{:else if tested}
								<p class="text-destructive">{$t('settings.ai.test.failed')}</p>
								<pre class="mt-1 rounded-md bg-muted px-2 py-1.5 font-mono text-xs break-words whitespace-pre-wrap">{tested.error}</pre>
							{/if}
						</div>
					</div>
				</Card.Content>
			</Card.Root>
		{/if}
	</div>
{/if}
