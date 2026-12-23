<script lang="ts">
	import CircleCheckIcon from '@lucide/svelte/icons/circle-check';
	import CircleXIcon from '@lucide/svelte/icons/circle-x';
	import CircleDotIcon from '@lucide/svelte/icons/circle-dot';
	import CircleDashedIcon from '@lucide/svelte/icons/circle-dashed';
	import { ciState } from '$lib/ci';
	import { t } from '$lib/i18n';

	let { status }: { status: string | null | undefined } = $props();

	const LOOK = {
		passed: { icon: CircleCheckIcon, class: 'text-green-600 dark:text-green-400' },
		failed: { icon: CircleXIcon, class: 'text-red-600 dark:text-red-400' },
		running: { icon: CircleDotIcon, class: 'text-foreground' },
		unknown: { icon: CircleDashedIcon, class: 'text-muted-foreground' }
	};
	let state = $derived(ciState(status));
	let Icon = $derived(LOOK[state].icon);
</script>

<span class="inline-flex items-center gap-1 align-middle text-xs whitespace-nowrap {LOOK[state].class}">
	<Icon class="size-3.5 shrink-0" aria-hidden="true" />{$t(`ci.${state}`)}
</span>
