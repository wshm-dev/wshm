<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo, itemRef } from '$lib/stores';
	import {
		fetchSummary,
		fetchIssues,
		fetchPulls,
		type Summary,
		type Issue,
		type PullRequest,
		type IssueBrief,
		type PrBrief
	} from '$lib/api';
	import { Badge } from '$lib/components/ui/badge';
	import * as Card from '$lib/components/ui/card';
	import * as Dialog from '$lib/components/ui/dialog';
	import * as Tooltip from '$lib/components/ui/tooltip';
	import IssueDetail from '$lib/components/IssueDetail.svelte';
	import PrDetail from '$lib/components/PrDetail.svelte';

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

	function priorityBadge(p: string | null | undefined): { variant: 'outline' | 'secondary'; class: string } {
		if (p === 'critical' || p === 'high')
			return { variant: 'outline', class: 'border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400' };
		if (p === 'medium')
			return { variant: 'outline', class: 'border-yellow-500/30 bg-yellow-500/15 text-yellow-600 dark:text-yellow-400' };
		if (p === 'low') return { variant: 'outline', class: 'bg-primary/15 text-primary' };
		return { variant: 'secondary', class: '' };
	}

	// Bucket items by urgency. The page answers "what should I do right now?",
	// not "what's the full inventory" — that's what /issues and /prs are for.
	// NOW = critical / high priority issues, plus PRs that are either flagged
	// high-risk or have merge conflicts. TODAY = the rest of the curated
	// top_* lists, deduped against NOW. THIS WEEK is just counters.
	type Bucketed = {
		nowIssues: IssueBrief[];
		nowPrs: PrBrief[];
		todayIssues: IssueBrief[];
		todayPrs: PrBrief[];
	};

	let bucketed = $derived.by<Bucketed>(() => {
		if (!summary) return { nowIssues: [], nowPrs: [], todayIssues: [], todayPrs: [] };
		const nowIssues = summary.high_priority_issues.slice(0, 10);
		const nowIssueSet = new Set(nowIssues.map((i) => i.number));

		const nowPrSet = new Set<number>();
		const nowPrs: PrBrief[] = [];
		for (const pr of summary.high_risk_prs) {
			if (!nowPrSet.has(pr.number)) {
				nowPrSet.add(pr.number);
				nowPrs.push(pr);
			}
		}
		for (const pr of summary.top_prs) {
			if (pr.has_conflicts && !nowPrSet.has(pr.number)) {
				nowPrSet.add(pr.number);
				nowPrs.push(pr);
			}
		}

		const todayIssues = summary.top_issues
			.filter((i) => !nowIssueSet.has(i.number))
			.slice(0, 8);
		const todayPrs = summary.top_prs.filter((p) => !nowPrSet.has(p.number)).slice(0, 8);

		return { nowIssues, nowPrs: nowPrs.slice(0, 10), todayIssues, todayPrs };
	});

	function relativeMinutes(iso: string | undefined): string {
		if (!iso) return '';
		const t = new Date(iso).getTime();
		if (isNaN(t)) return '';
		const mins = Math.max(0, Math.floor((Date.now() - t) / 60000));
		if (mins < 1) return 'just now';
		if (mins < 60) return `${mins} min ago`;
		const hrs = Math.floor(mins / 60);
		if (hrs < 24) return `${hrs}h ago`;
		return `${Math.floor(hrs / 24)}d ago`;
	}

	let issueModalOpen = $state(false);
	let activeIssue: Issue | null = $state(null);
	let issueLoading = $state(false);
	let issueError: string | null = $state(null);

	let prModalOpen = $state(false);
	let activePr: PullRequest | null = $state(null);
	let prLoading = $state(false);
	let prError: string | null = $state(null);

	async function openIssue(num: number) {
		issueModalOpen = true;
		activeIssue = null;
		issueError = null;
		issueLoading = true;
		try {
			const all = await fetchIssues({ limit: 500 });
			activeIssue = all.items.find((i) => i.number === num) ?? null;
			if (!activeIssue) issueError = `Issue #${num} not found`;
		} catch (e) {
			issueError = e instanceof Error ? e.message : 'Failed to load';
		}
		issueLoading = false;
	}

	async function openPr(num: number) {
		prModalOpen = true;
		activePr = null;
		prError = null;
		prLoading = true;
		try {
			const all = await fetchPulls({ limit: 500 });
			activePr = all.items.find((p) => p.number === num) ?? null;
			if (!activePr) prError = `PR #${num} not found`;
		} catch (e) {
			prError = e instanceof Error ? e.message : 'Failed to load';
		}
		prLoading = false;
	}
</script>

<svelte:head>
	<title>wshm - Summary</title>
</svelte:head>

<div class="mb-6 flex flex-wrap items-end justify-between gap-3">
	<div>
		<h2 class="text-xl font-semibold text-foreground mb-1">Daily summary</h2>
		<p class="text-sm text-muted-foreground">What needs your attention, sorted by urgency.</p>
	</div>
	{#if summary?.timestamp}
		<p class="text-xs text-muted-foreground mono">Synced {relativeMinutes(summary.timestamp)}</p>
	{/if}
</div>

{#snippet issueRow(issue: IssueBrief)}
	<li>
		<button
			type="button"
			class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-left text-sm hover:bg-muted/50"
			onclick={() => openIssue(issue.number)}
		>
			<span class="mono text-yellow-600 dark:text-yellow-400 text-xs w-12 shrink-0">#{issue.number}</span>
			{#if issue.priority}
				{@const b = priorityBadge(issue.priority)}
				<Badge variant={b.variant} class="shrink-0 {b.class}">{issue.priority}</Badge>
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
			onclick={() => openPr(pr.number)}
		>
			<span class="mono text-yellow-600 dark:text-yellow-400 text-xs w-12 shrink-0">{$itemRef(pr.number)}</span>
			{#if pr.has_conflicts}
				<Badge variant="outline" class="shrink-0 border-red-500/30 bg-red-500/15 text-red-600 dark:text-red-400">conflict</Badge>
			{:else if pr.risk_level}
				{@const b = priorityBadge(pr.risk_level)}
				<Badge variant={b.variant} class="shrink-0 {b.class}">{pr.risk_level}</Badge>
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

{#if error}
	<Card.Root class="border-red-500">
		<Card.Content>
			<p class="text-red-600 dark:text-red-400">{error}</p>
			<p class="mt-2 text-sm text-muted-foreground">
				The wshm daemon must expose <code>/api/v1/summary</code>.
			</p>
		</Card.Content>
	</Card.Root>
{:else if summary}
	{@const nowCount = bucketed.nowIssues.length + bucketed.nowPrs.length}
	{@const todayCount = bucketed.todayIssues.length + bucketed.todayPrs.length}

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
				<p class="text-xs text-muted-foreground mb-3">Critical priority &middot; conflicts &middot; high risk</p>
				{#if nowCount === 0}
					<p class="text-sm text-muted-foreground italic">Nothing urgent. Nice.</p>
				{:else}
					<ul class="space-y-1">
						{#each bucketed.nowIssues as issue (issue.number)}
							{@render issueRow(issue)}
						{/each}
						{#each bucketed.nowPrs as pr (pr.number)}
							{@render prRow(pr)}
						{/each}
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
				<p class="text-xs text-muted-foreground mb-3">Medium priority &middot; PRs awaiting review</p>
				{#if todayCount === 0}
					<p class="text-sm text-muted-foreground italic">Inbox zero on the medium list.</p>
				{:else}
					<ul class="space-y-1">
						{#each bucketed.todayIssues as issue (issue.number)}
							{@render issueRow(issue)}
						{/each}
						{#each bucketed.todayPrs as pr (pr.number)}
							{@render prRow(pr)}
						{/each}
					</ul>
				{/if}
			</Card.Content>
		</Card.Root>

		<!-- THIS WEEK column: counters — context, not action. -->
		<Card.Root class="border-l-4 border-l-border">
			<Card.Content>
				<div class="flex items-baseline justify-between mb-3">
					<h3 class="text-sm font-semibold text-foreground/90">THIS WEEK</h3>
					<span class="text-xs text-muted-foreground mono">backlog</span>
				</div>
				<p class="text-xs text-muted-foreground mb-3">Volume across the repo, not an action list.</p>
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
							<a href="/triage" class="mono text-primary hover:text-primary/80">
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
							<span
								class="mono {summary.conflicts > 0 ? 'text-red-600 dark:text-red-400' : 'text-muted-foreground'}"
							>{summary.conflicts}</span>
						</dd>
					</div>
				</dl>
			</Card.Content>
		</Card.Root>
	</div>
{:else}
	<p class="text-muted-foreground">Loading…</p>
{/if}

<Dialog.Root bind:open={issueModalOpen}>
	<Dialog.Content class="max-h-[85vh] w-[80vw] max-w-[80vw] overflow-y-auto sm:max-w-[80vw]">
		<Dialog.Header>
			<Dialog.Title class="flex w-full items-center gap-3 pr-2">
				<span class="mono text-muted-foreground text-sm">#{activeIssue?.number ?? ''}</span>
				<span class="text-base font-semibold text-foreground truncate">
					{activeIssue?.title ?? (issueLoading ? 'Loading…' : '')}
				</span>
			</Dialog.Title>
		</Dialog.Header>
		{#if issueLoading}
			<p class="text-muted-foreground text-sm">Loading…</p>
		{:else if issueError}
			<p class="text-red-600 dark:text-red-400 text-sm">{issueError}</p>
		{:else if activeIssue}
			<IssueDetail issue={activeIssue} />
			<div class="text-right pt-2">
				<a href="/issues/{activeIssue.number}" class="text-xs text-primary hover:text-primary/80">
					Open full page →
				</a>
			</div>
		{/if}
	</Dialog.Content>
</Dialog.Root>

<Dialog.Root bind:open={prModalOpen}>
	<Dialog.Content class="max-h-[85vh] w-[80vw] max-w-[80vw] overflow-y-auto sm:max-w-[80vw]">
		<Dialog.Header>
			<Dialog.Title class="flex w-full items-center gap-3 pr-2">
				<span class="mono text-muted-foreground text-sm">{activePr ? $itemRef(activePr.number, 'pr', activePr.repo) : ''}</span>
				<span class="text-base font-semibold text-foreground truncate">
					{activePr?.title ?? (prLoading ? 'Loading…' : '')}
				</span>
			</Dialog.Title>
		</Dialog.Header>
		{#if prLoading}
			<p class="text-muted-foreground text-sm">Loading…</p>
		{:else if prError}
			<p class="text-red-600 dark:text-red-400 text-sm">{prError}</p>
		{:else if activePr}
			<PrDetail pr={activePr} />
			<div class="text-right pt-2">
				<a href="/prs/{activePr.number}" class="text-xs text-primary hover:text-primary/80">
					Open full page →
				</a>
			</div>
		{/if}
	</Dialog.Content>
</Dialog.Root>
