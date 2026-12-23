<script lang="ts">
	import TriangleAlertIcon from '@lucide/svelte/icons/triangle-alert';
	import { Button } from '$lib/components/ui/button';
	import { t } from '$lib/i18n';

	/** Data that did not load: what happened, and a way to try again. */
	let { message, onretry }: { message: string; onretry: () => void } = $props();
</script>

<div role="alert" class="mb-4 flex flex-wrap items-center gap-3 rounded-lg border bg-card p-4 text-sm">
	<TriangleAlertIcon class="size-4 shrink-0 text-red-600 dark:text-red-400" aria-hidden="true" />
	<p class="min-w-0 flex-1 break-words">{message}</p>
	<Button variant="outline" size="sm" onclick={onretry}>{$t('common.retry')}</Button>
</div>
