<script lang="ts">
	import { onMount } from 'svelte';
	import {
		fetchBackups,
		createBackup,
		restoreBackup,
		type BackupEntry,
		type BackupsResult,
		type RestoreResult
	} from '$lib/api';
	import * as Alert from '$lib/components/ui/alert';
	import { Button } from '$lib/components/ui/button';
	import * as Dialog from '$lib/components/ui/dialog';
	import * as Table from '$lib/components/ui/table';
	import { t } from '$lib/i18n';
	import { exactTime } from '$lib/time';

	let result = $state<BackupsResult | null>(null);
	let error = $state<string | null>(null);
	let created = $state<string | null>(null);
	let creating = $state(false);

	let target = $state<BackupEntry | null>(null);
	let confirmOpen = $state(false);
	let restoring = $state(false);
	let restoreError = $state<string | null>(null);
	let restored = $state<RestoreResult | null>(null);

	const text = (e: unknown) => (e instanceof Error ? e.message : String(e));

	async function load() {
		try {
			result = await fetchBackups();
		} catch (e) {
			error = text(e);
		}
	}

	async function handleCreate() {
		creating = true;
		error = created = restored = null;
		try {
			const res = await createBackup();
			created = `${res.name} (${formatSize(res.size)})`;
			await load();
		} catch (e) {
			error = text(e);
		}
		creating = false;
	}

	function askRestore(b: BackupEntry) {
		target = b;
		restoreError = null;
		confirmOpen = true;
	}

	async function handleRestore() {
		if (!target) return;
		restoring = true;
		error = created = restored = restoreError = null;
		try {
			restored = await restoreBackup(target.name);
			confirmOpen = false;
		} catch (e) {
			restoreError = text(e);
		}
		restoring = false;
		// The previous state is a new backup, even after some failures.
		await load();
	}

	function formatSize(bytes: number): string {
		if (bytes > 1024 * 1024) return (bytes / (1024 * 1024)).toFixed(1) + ' MB';
		return (bytes / 1024).toFixed(1) + ' KB';
	}

	onMount(load);
</script>

<svelte:head>
	<title>wshm - Backups</title>
</svelte:head>

<div class="mb-6 flex flex-wrap items-start justify-between gap-3">
	<div class="max-w-2xl">
		<h2 class="text-xl font-semibold text-foreground mb-1">{$t('backups.title')}</h2>
		<p class="text-sm text-muted-foreground">{$t('backups.helper')}</p>
	</div>
	<Button onclick={handleCreate} disabled={creating}>
		{creating ? $t('backups.creating') : $t('backups.create')}
	</Button>
</div>

{#if created}
	<Alert.Root class="mb-6 border-green-500/30 bg-green-500/10">
		<Alert.Title>{$t('backups.created')}</Alert.Title>
		<Alert.Description class="break-all">{created}</Alert.Description>
	</Alert.Root>
{/if}

{#if restored}
	<Alert.Root class="mb-6 border-green-500/30 bg-green-500/10">
		<Alert.Title>{$t('backups.restored')}</Alert.Title>
		<Alert.Description class="space-y-1">
			{#if restored.restart_needed}
				<p class="font-medium text-foreground">{$t('backups.restart')}</p>
			{/if}
			{#if restored.previous}
				<p>{$t('backups.previous')} <span class="break-all">{restored.previous}</span></p>
			{/if}
			{#if restored.skipped.length > 0}
				<p>{$t('backups.skipped')} <span class="break-all">{restored.skipped.join(', ')}</span></p>
			{/if}
		</Alert.Description>
	</Alert.Root>
{/if}

{#if error}
	<Alert.Root variant="destructive" class="mb-6">
		<Alert.Description>{error}</Alert.Description>
	</Alert.Root>
{/if}

{#if result && result.backups.length > 0}
	<div class="rounded-lg border">
		<Table.Root>
			<Table.Header>
				<Table.Row>
					<Table.Head>{$t('backups.col.date')}</Table.Head>
					<Table.Head>{$t('backups.col.size')}</Table.Head>
					<Table.Head class="hidden sm:table-cell">{$t('backups.col.file')}</Table.Head>
					<Table.Head><span class="sr-only">{$t('backups.restore')}</span></Table.Head>
				</Table.Row>
			</Table.Header>
			<Table.Body>
				{#each result.backups as b (b.name)}
					<Table.Row>
						<Table.Cell>{exactTime(b.created_at)}</Table.Cell>
						<Table.Cell class="text-muted-foreground">{formatSize(b.size)}</Table.Cell>
						<Table.Cell class="hidden font-mono text-xs text-muted-foreground sm:table-cell">{b.name}</Table.Cell>
						<Table.Cell class="text-end">
							<Button
								variant="outline"
								size="sm"
								aria-label="{$t('backups.restore')} {b.name}"
								onclick={() => askRestore(b)}
							>
								{$t('backups.restore')}
							</Button>
						</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>
{:else if result}
	<div class="rounded-lg border bg-card p-10 text-center text-muted-foreground">
		{$t('backups.none')}
	</div>
{:else if !error}
	<div class="text-center py-10 text-muted-foreground">{$t('common.loading')}</div>
{/if}

<div class="mt-6 rounded-lg border bg-card p-5">
	<p class="text-sm text-muted-foreground mb-2">{$t('backups.cli')}</p>
	<code class="block bg-muted/40 px-4 py-2 rounded text-xs text-foreground/90 font-mono mb-1">wshm backup</code>
	<code class="block bg-muted/40 px-4 py-2 rounded text-xs text-foreground/90 font-mono break-all">wshm restore .wshm/{result?.backups[0]?.name ?? 'backup-….tar.gz'} --force</code>
</div>

<!-- Stays open while the restore runs, so that its outcome is seen. -->
<Dialog.Root bind:open={() => confirmOpen, (open) => (confirmOpen = open || restoring)}>
	<Dialog.Content class="sm:max-w-md">
		<Dialog.Header>
			<Dialog.Title>{$t('backups.confirm.title')}</Dialog.Title>
			<Dialog.Description>
				{exactTime(target?.created_at)} · {formatSize(target?.size ?? 0)}
				<span class="block break-all font-mono text-xs">{target?.name}</span>
			</Dialog.Description>
		</Dialog.Header>
		<div class="space-y-2 text-sm">
			<p>{$t('backups.confirm.replace')}</p>
			<p>{$t('backups.confirm.safety')}</p>
		</div>
		{#if restoreError}
			<Alert.Root variant="destructive">
				<Alert.Description class="break-words">{restoreError}</Alert.Description>
			</Alert.Root>
		{/if}
		<Dialog.Footer>
			<Button variant="outline" onclick={() => (confirmOpen = false)} disabled={restoring}>
				{$t('common.cancel')}
			</Button>
			<Button variant="destructive" onclick={handleRestore} disabled={restoring}>
				{restoring ? $t('backups.restoring') : $t('backups.restore')}
			</Button>
		</Dialog.Footer>
	</Dialog.Content>
</Dialog.Root>
