<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo, itemRef } from '$lib/stores';
	import { exactTime, timeAgo } from '$lib/time';
	import { t } from '$lib/i18n';
	import {
		fetchSummary,
		type Summary,
		type IssueBrief,
		type PrBrief
	} from '$lib/api';
	import type { ItemTarget } from '$lib/items';
	import ItemDialog from '$lib/components/ItemDialog.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import { Badge } from '$lib/components/ui/badge';
	import * as Card from '$lib/components/ui/card';
	import * as Tooltip from '$lib/components/ui/tooltip';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import LevelBadge from '$lib/components/LevelBadge.svelte';

	let summary: Summary | null = $state(null);
	let error: string | null = $state(null);

	async function load() {
		try {
			error = null;
			summary = await fetchSummary();
		} catch (e) {
			error = e instanceof Error ? e.message : 'Failed to load summary';
		}
	}

	onMount(() => {
		// subscribe() calls back at once: this is also the first load.
		const unsub = selectedRepo.subscribe(() => {
			load();
		});
		return unsub;
	});

	let target: ItemTarget | null = $state(null);
</script>

<svelte:head>
	<title>wshm - Summary</title>
</svelte:head>

<div class="mb-6 flex flex-wrap items-end justify-between gap-3">
	<div>
		<h2 class="text-xl font-semibold text-foreground mb-1">Daily summary</h2>
		<p class="text-sm text-muted-foreground">What needs your attention, sorted by urgency.</p>
	</div>
	{#if summary && summary.repos.length > 0}
		<p class="text-xs text-muted-foreground" title={exactTime(summary.last_sync)}>
			{$t(summary.repos.length > 1 ? 'summary.oldestSync' : 'summary.lastSync')} {timeAgo(summary.last_sync)}
		</p>
	{/if}
</div>

{#snippet repoName(repo: string)}
	{#if summary && summary.repos.length > 1}
		<span class="shrink-0 text-xs text-muted-foreground">{repo.split('/').at(-1)}</span>
	{/if}
{/snippet}

{#snippet issueRow(issue: IssueBrief)}
	<li>
		<button
			type="button"
			class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-sm hover:bg-muted/50"
			onclick={() => (target = { ...issue, kind: 'issue' })}
		>
			<span class="mono text-yellow-600 dark:text-yellow-400 text-xs w-12 shrink-0">#{issue.number}</span>
			{@render repoName(issue.repo)}
			{#if issue.priority}
				<LevelBadge kind="priority" level={issue.priority} />
			{/if}
			<Tooltip.Provider>
				<Tooltip.Root>
					<Tooltip.Trigger>
						{#snippet child({ props })}
							<span {...props} class="text-foreground/90 flex-1 truncate">{issue.title}</span>
						{/snippet}
					</Tooltip.Trigger>
					<Tooltip.Content class="max-w-sm text-xs leading-snug">{issue.title}</Tooltip.Content>
				</Tooltip.Root>
			</Tooltip.Provider>
			{#if issue.age_days > 0}
				<span class="text-muted-foreground text-xs mono shrink-0">{issue.age_days}d</span>
			{/if}
			<span class="text-muted-foreground shrink-0">→</span>
		</button>
	</li>
{/snippet}

{#snippet prRow(pr: PrBrief)}
	<li>
		<button
			type="button"
			class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-sm hover:bg-muted/50"
			onclick={() => (target = { ...pr, kind: 'pr' })}
		>
			<span class="mono text-yellow-600 dark:text-yellow-400 text-xs w-12 shrink-0">{$itemRef(pr.number, 'pr', pr.repo)}</span>
			{@render repoName(pr.repo)}
			{#if pr.has_conflicts}
				<Badge variant="outline" class="shrink-0 border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400">conflict</Badge>
			{:else if pr.risk_level}
				<LevelBadge kind="risk" level={pr.risk_level} />
			{/if}
			<Tooltip.Provider>
				<Tooltip.Root>
					<Tooltip.Trigger>
						{#snippet child({ props })}
							<span {...props} class="text-foreground/90 flex-1 truncate">{pr.title}</span>
						{/snippet}
					</Tooltip.Trigger>
					<Tooltip.Content class="max-w-sm text-xs leading-snug">{pr.title}</Tooltip.Content>
				</Tooltip.Root>
			</Tooltip.Provider>
			{#if pr.age_days > 0}
				<span class="text-muted-foreground text-xs mono shrink-0">{pr.age_days}d</span>
			{/if}
			<span class="text-muted-foreground shrink-0">→</span>
		</button>
	</li>
{/snippet}

{#snippet rest(shown: number, total: number, href: string)}
	{#if shown < total}
		<li class="px-2 pb-2 text-xs text-muted-foreground">
			{shown} / {total} · <a {href} class="text-primary hover:underline">{$t('summary.seeAll')}</a>
		</li>
	{/if}
{/snippet}

{#if error}
	<LoadError message={error} onretry={load} />
{:else if summary}
	{@const nowCount = summary.high_priority_total + summary.high_risk_total}
	{@const todayCount = summary.top_issues.length + summary.top_prs.length}

	<div class="grid grid-cols-1 gap-4 mb-4 lg:grid-cols-[1fr_1.3fr_0.8fr]">
		<!-- NOW column: red accent — drop everything and look at this. -->
		<Card.Root
			class="border-l-4 {nowCount > 0 ? 'border-l-red-500' : 'border-l-border'}"
		>
			<Card.Content>
				<div class="flex items-baseline justify-between mb-3">
					<h3 class="text-sm font-semibold {nowCount > 0 ? 'text-red-600 dark:text-red-400' : 'text-muted-foreground'}">
						NOW
					</h3>
					<span class="text-xs text-muted-foreground mono">{nowCount}</span>
				</div>
				<p class="text-xs text-muted-foreground mb-3">Critical and high priority &middot; conflicts &middot; high risk</p>
				{#if nowCount === 0}
					<div class="text-sm text-muted-foreground"><EmptyState>Nothing urgent. Nice.</EmptyState></div>
				{:else}
					<ul class="space-y-1">
						{#each summary.high_priority_issues as issue (issue.repo + issue.number)}
							{@render issueRow(issue)}
						{/each}
						{@render rest(summary.high_priority_issues.length, summary.high_priority_total, '/actions')}
						{#each summary.high_risk_prs as pr (pr.repo + pr.number)}
							{@render prRow(pr)}
						{/each}
						{@render rest(summary.high_risk_prs.length, summary.high_risk_total, '/pr-insights/list')}
					</ul>
				{/if}
			</Card.Content>
		</Card.Root>

		<!-- TODAY column: amber accent — work through these next. -->
		<Card.Root
			class="border-l-4 {todayCount > 0 ? 'border-l-amber-500' : 'border-l-border'}"
		>
			<Card.Content>
				<div class="flex items-baseline justify-between mb-3">
					<h3 class="text-sm font-semibold {todayCount > 0 ? 'text-amber-600 dark:text-amber-400' : 'text-muted-foreground'}">
						TODAY
					</h3>
					<span class="text-xs text-muted-foreground mono">{todayCount}</span>
				</div>
				<p class="text-xs text-muted-foreground mb-3">Next issues by priority &middot; oldest PRs</p>
				{#if todayCount === 0}
					<p class="text-sm text-muted-foreground italic">Nothing left after the urgent items.</p>
				{:else}
					<ul class="space-y-1">
						{#each summary.top_issues as issue (issue.repo + issue.number)}
							{@render issueRow(issue)}
						{/each}
						{#each summary.top_prs as pr (pr.repo + pr.number)}
							{@render prRow(pr)}
						{/each}
					</ul>
				{/if}
			</Card.Content>
		</Card.Root>

		<!-- BACKLOG column: counters — context, not action. -->
		<Card.Root class="border-l-4 border-l-border">
			<Card.Content>
				<div class="flex items-baseline justify-between mb-3">
					<h3 class="text-sm font-semibold text-foreground/90">BACKLOG</h3>
					
				</div>
				<p class="text-xs text-muted-foreground mb-3">Volume, not an action list.</p>
				<dl class="space-y-2 text-sm">
					<div class="flex items-center justify-between">
						<dt class="text-muted-foreground">Open issues</dt>
						<dd>
							<a href="/issues" class="mono text-primary hover:text-primary/80">
								{summary.open_issues}
							</a>
						</dd>
					</div>
					<div class="flex items-center justify-between">
						<dt class="text-muted-foreground">Untriaged</dt>
						<dd>
							<a href="/issue-insights/list?triage=untriaged" class="mono text-primary hover:text-primary/80">
								{summary.untriaged_issues}
							</a>
						</dd>
					</div>
					<div class="flex items-center justify-between">
						<dt class="text-muted-foreground">Open PRs</dt>
						<dd>
							<a href="/prs" class="mono text-primary hover:text-primary/80">{summary.open_prs}</a>
						</dd>
					</div>
					<div class="flex items-center justify-between">
						<dt class="text-muted-foreground">Unanalyzed</dt>
						<dd>
							<a href="/prs" class="mono text-primary hover:text-primary/80">
								{summary.unanalyzed_prs}
							</a>
						</dd>
					</div>
					<div class="flex items-center justify-between">
						<dt class="text-muted-foreground">Conflicts</dt>
						<dd>
							<a href="/conflicts" class="mono text-primary hover:text-primary/80">{summary.conflicts}</a>
						</dd>
					</div>
				</dl>
			</Card.Content>
		</Card.Root>
	</div>
{:else}
	<p class="text-muted-foreground">Loading…</p>
{/if}

<ItemDialog bind:target />
