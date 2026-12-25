<script lang="ts">
	import { Input } from '$lib/components/ui/input';
	import { t } from '$lib/i18n';

	/** Text filter of a list column; `label` names the column. */
	let {
		value = $bindable(),
		label,
		placeholder = 'filter...'
	}: { value: string; label: string; placeholder?: string } = $props();
</script>

<Input type="text" bind:value {placeholder} class="h-8 px-2 text-xs" aria-label="{$t('filter.by')} {label}" />
