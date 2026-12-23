<script lang="ts">
	import { onMount, type Snippet } from 'svelte';
	import { fetchStatus } from '$lib/api';
	import { buttonVariants } from '$lib/components/ui/button';
	import { t } from '$lib/i18n';

	/** Text of an empty list. When wshm follows no repo at all, that is the
	 *  reason: say it and link to the page where one is added. `filtered`: the
	 *  list has rows, but the filters hide them all. The button color is forced:
	 *  app.css paints every link blue, on a blue button here. */
	let { children, filtered = false }: { children: Snippet; filtered?: boolean } = $props();

	let noRepo = $state(false);
	onMount(async () => {
		// Only a hint: the usual text stays when the status does not load.
		noRepo = await fetchStatus().then((s) => s.repos.length === 0, () => false);
	});
</script>

{#if noRepo}
	<p class="mb-3 text-muted-foreground">{$t('empty.noRepo')}</p>
	<a href="/settings?tab=repositories" class="{buttonVariants({ size: 'sm' })} text-primary-foreground!">{$t('empty.addRepo')}</a>
{:else if filtered}
	{$t('empty.noMatch')}
{:else}
	{@render children()}
{/if}
