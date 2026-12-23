<script lang="ts">
	import { onMount } from 'svelte';
	import { selectedRepo, collapseSidebarSignal } from '$lib/stores';
	import * as Tabs from '$lib/components/ui/tabs';
	import EmptyState from '$lib/components/EmptyState.svelte';
	import GroupGraphTab from '$lib/components/GroupGraphTab.svelte';
	import LoadError from '$lib/components/LoadError.svelte';
	import { fetchIssueTrend, fetchPrTrend, type IssueTrendPoint, type PrTrendPoint } from '$lib/api';
	import { t } from '$lib/i18n';

	let prTrend = $state<PrTrendPoint[]>([]);
	let issueTrend = $state<IssueTrendPoint[]>([]);
	let trendError = $state<string | null>(null);

	async function loadTrends() {
		try {
			trendError = null;
			const [prs, issues] = await Promise.all([fetchPrTrend(), fetchIssueTrend()]);
			prTrend = prs.points;
			issueTrend = issues.points;
		} catch (e) {
			trendError = e instanceof Error ? e.message : 'Failed to load';
		}
	}

	// Current repo slug (null = all repos); passed to each graph tab.
	let repo = $state<string | null>(null);
	onMount(() => {
		const unsub = selectedRepo.subscribe((slug) => {
			repo = slug;
			loadTrends();
		});
		return unsub;
	});

	const collapseNav = () => collapseSidebarSignal.update((n) => n + 1);

	let charts = $derived([
		{
			key: 'prInsights',
			days: prTrend.map((p) => p.day),
			values: prTrend.map((p) => p.open),
			color: '#6366f1'
		},
		{
			key: 'issueInsights',
			days: issueTrend.map((p) => p.day),
			values: issueTrend.map((p) => p.total),
			color: '#10b981'
		}
	]);

	/** Build an SVG polyline path for `vals` over their order. */
	function pathFor(vals: number[], w: number, h: number): string {
		const max = Math.max(1, ...vals);
		const stepX = vals.length > 1 ? w / (vals.length - 1) : 0;
		return vals
			.map((v, i) => `${i === 0 ? 'M' : 'L'}${(i * stepX).toFixed(1)},${(h - (v / max) * h).toFixed(1)}`)
			.join(' ');
	}
</script>

<svelte:head>
	<title>wshm - Graphs</title>
</svelte:head>

<div class="mb-4">
	<h2 class="text-xl font-semibold text-foreground mb-1">Graphs</h2>
	<p class="text-sm text-muted-foreground">
		Pull requests and issues clustered by subject across the whole DB — top-level groups and their
		subgroups — plus how today's backlog built up.
	</p>
</div>

<Tabs.Root value="pr">
	<Tabs.List class="mb-3">
		<Tabs.Trigger value="pr">PR graph</Tabs.Trigger>
		<Tabs.Trigger value="issue">Issue graph</Tabs.Trigger>
		<Tabs.Trigger value="history">History</Tabs.Trigger>
	</Tabs.List>

	<Tabs.Content value="pr">
		<GroupGraphTab kind="pr" {repo} onInteract={collapseNav} />
	</Tabs.Content>

	<Tabs.Content value="issue">
		<GroupGraphTab kind="issue" {repo} onInteract={collapseNav} />
	</Tabs.Content>

	<Tabs.Content value="history">
		{#if trendError}
			<LoadError message={trendError} onretry={loadTrends} />
		{:else}
			<div class="grid gap-4 md:grid-cols-2">
				{#each charts as chart (chart.key)}
					<div class="rounded-lg border bg-card p-4">
						<div class="flex items-baseline justify-between gap-2">
							<span class="text-sm font-medium">{$t(`${chart.key}.trend.title`)}</span>
							<span class="mono text-xs text-muted-foreground">{chart.values.at(-1) ?? ''}</span>
						</div>
						<p class="mb-2 text-xs text-muted-foreground">{$t(`${chart.key}.trend.subtitle`)}</p>
						{#if chart.values.length}
							<svg viewBox="0 0 300 90" class="w-full" preserveAspectRatio="none" height="90">
								<path d={pathFor(chart.values, 300, 90)} fill="none" stroke={chart.color} stroke-width="2" />
							</svg>
							<div class="mt-1 flex justify-between text-[0.65rem] text-muted-foreground">
								<span>{chart.days[0]}</span>
								<span>{chart.days.at(-1)}</span>
							</div>
						{:else}
							<div class="py-6 text-center text-xs text-muted-foreground">
								<EmptyState>{$t(`${chart.key}.trend.empty`)}</EmptyState>
							</div>
						{/if}
					</div>
				{/each}
			</div>
		{/if}
	</Tabs.Content>
</Tabs.Root>
