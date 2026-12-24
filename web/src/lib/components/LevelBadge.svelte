<script lang="ts">
	import OctagonAlertIcon from '@lucide/svelte/icons/octagon-alert';
	import SignalHighIcon from '@lucide/svelte/icons/signal-high';
	import SignalMediumIcon from '@lucide/svelte/icons/signal-medium';
	import SignalLowIcon from '@lucide/svelte/icons/signal-low';
	import { colorConfig, priorityColor, riskColor } from '$lib/colors';
	import { t } from '$lib/i18n';

	/** Priority of an issue or risk of a PR. The AI writes the level: an
	 *  unexpected one is shown as is, without an icon. */
	let { kind, level }: { kind: 'priority' | 'risk'; level: string | null | undefined } = $props();

	const ICONS: Record<string, typeof SignalLowIcon> = {
		critical: OctagonAlertIcon,
		high: SignalHighIcon,
		medium: SignalMediumIcon,
		low: SignalLowIcon
	};
	let name = $derived(level?.toLowerCase() ?? '');
	let Icon = $derived(ICONS[name]);
	let color = $derived((kind === 'risk' ? riskColor : priorityColor)($colorConfig, name));
</script>

{#if level}
	<span class="inline-flex items-center gap-1 align-middle text-xs whitespace-nowrap">
		{#if Icon}<Icon class="size-4 shrink-0" strokeWidth={2.5} style="color: {color}" aria-hidden="true" />{$t(`level.${name}`)}{:else}{level}{/if}
	</span>
{:else}
	<span class="text-muted-foreground">-</span>
{/if}
