<script lang="ts">
	import { useSidebar } from '$lib/components/ui/sidebar/context.svelte.js';

	// The layout renders <Sidebar.Provider> itself, so it cannot read the
	// sidebar context; this child reports the desktop icon-only state up and
	// lets the layout ask about and close the mobile menu.
	let { collapsed = $bindable(false) }: { collapsed: boolean } = $props();
	const sidebar = useSidebar();
	$effect(() => {
		collapsed = sidebar.state === 'collapsed' && !sidebar.isMobile;
	});

	export function isMobile(): boolean {
		return sidebar.isMobile;
	}

	export function closeMobile() {
		sidebar.setOpenMobile(false);
	}
</script>
