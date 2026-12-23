<script lang="ts">
	import type { Snippet } from 'svelte';
	import { onMount } from 'svelte';
	import { page } from '$app/state';
	import {
		selectedRepo,
		theme,
		themeMode,
		collapseSidebarSignal,
		forgeBySlug,
		authStatus,
		refreshAuthStatus,
		type Theme
	} from '$lib/stores';
	import { t } from '$lib/i18n';
	import {
		fetchStatus,
		fetchMe,
		fetchLicense,
		syncIncremental,
		syncFull,
		type SyncResult,
		type RepoInfo,
		type Status,
		type Me,
		type LicenseInfo
	} from '$lib/api';
	import { canAccessRoute, can } from '$lib/permissions';
	import { timeAgo } from '$lib/time';
	import { goto, afterNavigate } from '$app/navigation';
	import { toast } from 'svelte-sonner';
	import {
		allNavItems,
		sectionOrder,
		settingsItem,
		searchItem,
		activeHref,
		sectionIcons,
		type NavItem
	} from '$lib/nav';
	import CommandPalette from '$lib/components/CommandPalette.svelte';
	import SidebarCollapsedProbe from '$lib/components/SidebarCollapsedProbe.svelte';
	import { Button } from '$lib/components/ui/button';
	import { Toaster } from '$lib/components/ui/sonner';
	import * as Avatar from '$lib/components/ui/avatar';
	import * as Sidebar from '$lib/components/ui/sidebar';
	import * as Collapsible from '$lib/components/ui/collapsible';
	import * as DropdownMenu from '$lib/components/ui/dropdown-menu';
	import XIcon from '@lucide/svelte/icons/x';
	import ChevronRightIcon from '@lucide/svelte/icons/chevron-right';
	import ChevronsUpDownIcon from '@lucide/svelte/icons/chevrons-up-down';
	import CheckIcon from '@lucide/svelte/icons/check';
	import RefreshCwIcon from '@lucide/svelte/icons/refresh-cw';
	import RefreshCcwIcon from '@lucide/svelte/icons/refresh-ccw';
	import SearchIcon from '@lucide/svelte/icons/search';
	import LogOutIcon from '@lucide/svelte/icons/log-out';
	import SunIcon from '@lucide/svelte/icons/sun';
	import TimerIcon from '@lucide/svelte/icons/timer';
	import MoonIcon from '@lucide/svelte/icons/moon';
	import '../app.css';

	let { children }: { children: Snippet } = $props();
	let isLoginRoute = $derived(page.url.pathname === '/login');

	let repos: RepoInfo[] = $state([]);
	let status: Status | null = $state(null);
	let selectedRepoValue: string = $state('');
	selectedRepo.subscribe((v) => (selectedRepoValue = v ?? ''));
	const SIDEBAR_KEY = 'wshm-sidebar-collapsed';
	function readSidebarOpen(): boolean {
		try { return localStorage.getItem(SIDEBAR_KEY) !== 'true'; } catch { return true; }
	}
	let sidebarOpen: boolean = $state(readSidebarOpen());
	let currentTheme: Theme = $state('dark');
	let me: Me | null = $state(null);
	let license: LicenseInfo | null = $state(null);
	let bannerOpen: boolean = $state(true);
	let paletteOpen = $state(false);
	/** Desktop sidebar reduced to icons (never true on mobile). */
	let iconMode = $state(false);
	let sidebarProbe: SidebarCollapsedProbe | undefined = $state();
	theme.subscribe((t) => (currentTheme = t));

	function meLabel(m: Me): string {
		return m.email ?? m.username ?? 'signed in';
	}
	function meInitial(m: Me): string {
		const s = m.email ?? m.username ?? '?';
		return s.charAt(0).toUpperCase();
	}

	function toggleTheme() {
		themeMode.set(currentTheme === 'dark' ? 'light' : 'dark');
	}

	function isFeatureLicensed(featureId: string | undefined): boolean {
		if (!featureId) return true;
		const f = license?.features?.find((x) => x.id === featureId);
		return f?.enabled === true;
	}
	function visible(i: NavItem): boolean {
		return (
			canAccessRoute(me?.role, i.href) &&
			isFeatureLicensed(i.feature) &&
			(!i.proOnly || license?.is_pro === true)
		);
	}
	let navItems = $derived(allNavItems.filter(visible));
	let showSettings = $derived(visible(settingsItem));
	// Everything the palette can jump to, in sidebar order.
	let paletteItems = $derived([
		...navItems,
		...(showSettings ? [settingsItem] : []),
		searchItem
	]);
	let activeUrl = $derived(activeHref(page.url.pathname, paletteItems));
	let pageLabel = $derived(paletteItems.find((i) => i.href === activeUrl)?.label ?? 'wshm');

	type Section = { name: string; items: { item: NavItem; children: NavItem[] }[] };
	let navSections: Section[] = $derived(
		sectionOrder
			.map((name) => ({
				name,
				items: navItems
					.filter((i) => i.section === name && !i.parent)
					.map((item) => ({
						item,
						children: navItems.filter((c) => c.parent === item.href)
					}))
			}))
			.filter((s) => s.items.length > 0)
	);

	// Per-section fold state (persisted). Admin starts folded to keep the
	// menu focused on daily work; a section containing the ACTIVE route is
	// always shown expanded so the current page never disappears from the
	// sidebar (it re-folds when you navigate away).
	const NAV_FOLD_KEY = 'wshm-nav-folded-sections-v2';
	let foldedSections: Record<string, boolean> = $state({ Admin: true });
	function loadFoldedSections() {
		try {
			const raw = localStorage.getItem(NAV_FOLD_KEY);
			if (raw) foldedSections = { Admin: true, ...JSON.parse(raw) };
		} catch { /* ignore */ }
	}
	function setSectionOpen(name: string, open: boolean) {
		foldedSections = { ...foldedSections, [name]: !open };
		try { localStorage.setItem(NAV_FOLD_KEY, JSON.stringify(foldedSections)); } catch { /* ignore */ }
	}
	function sectionOpen(section: Section): boolean {
		if (!foldedSections[section.name]) return true;
		return section.items.some(
			(e) => e.item.href === activeUrl || e.children.some((c) => c.href === activeUrl)
		);
	}

	function persistSidebarOpen(open: boolean) {
		try { localStorage.setItem(SIDEBAR_KEY, String(!open)); } catch { /* ignore */ }
	}

	// Auto-collapse: once the pointer has been away from the expanded sidebar
	// for AUTO_COLLAPSE_MS, fold it to icons. On by default, switchable from
	// the user menu. Not persisted as "collapsed", so a reload re-expands it.
	const AUTO_COLLAPSE_KEY = 'wshm-sidebar-autocollapse';
	const AUTO_COLLAPSE_MS = 10_000;
	let autoCollapse = $state(true);
	let collapseTimer: ReturnType<typeof setTimeout> | undefined;
	function stopCollapseTimer() {
		clearTimeout(collapseTimer);
		collapseTimer = undefined;
	}
	function armCollapseTimer() {
		stopCollapseTimer();
		if (!autoCollapse || !sidebarOpen) return;
		collapseTimer = setTimeout(() => {
			// Never fold on a phone, nor under an open repo/user menu or the palette.
			const menuOpen = document.querySelector('[data-slot="dropdown-menu-content"]');
			if (paletteOpen || menuOpen || sidebarProbe?.isMobile()) armCollapseTimer();
			else sidebarOpen = false;
		}, AUTO_COLLAPSE_MS);
	}
	function setAutoCollapse(on: boolean) {
		autoCollapse = on;
		try { localStorage.setItem(AUTO_COLLAPSE_KEY, String(on)); } catch { /* ignore */ }
		if (on) armCollapseTimer();
		else stopCollapseTimer();
	}
	// Re-arm whenever the sidebar is (re)opened.
	$effect(() => {
		if (sidebarOpen && !iconMode) armCollapseTimer();
	});

	async function handleLogout() {
		try {
			await fetch('/api/v1/auth/logout', { method: 'POST' });
		} catch { /* ignore */ }
		try {
			const xhr = new XMLHttpRequest();
			xhr.open('GET', '/api/v1/status', false, 'logout', 'logout');
			xhr.send();
		} catch { /* ignore */ }
		window.location.replace('/login');
	}

	function openPalette() {
		sidebarProbe?.closeMobile();
		paletteOpen = true;
	}

	// "G then <key>" jumps (Linear, GitHub). The G arms the sequence for
	// one second; typing in a field never triggers it.
	let gArmedUntil = 0;
	function isTyping(t: EventTarget | null): boolean {
		const el = t as HTMLElement | null;
		return !!el && (el.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(el.tagName));
	}
	function onGlobalKeydown(e: KeyboardEvent) {
		if (isLoginRoute) return;
		if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
			e.preventDefault();
			paletteOpen = !paletteOpen;
			return;
		}
		if (e.metaKey || e.ctrlKey || e.altKey || paletteOpen || isTyping(e.target)) return;
		const key = e.key.toLowerCase();
		if (Date.now() < gArmedUntil) {
			gArmedUntil = 0;
			const target = paletteItems.find((i) => i.shortcut === key);
			if (target) {
				e.preventDefault();
				goto(target.href);
			}
		} else if (key === 'g') {
			gArmedUntil = Date.now() + 1000;
		}
	}

	// Recently visited pages, newest first, for the palette.
	const RECENT_KEY = 'wshm-recent-pages';
	let recentPages: string[] = $state([]);
	afterNavigate(() => {
		sidebarProbe?.closeMobile();
		const href = activeHref(page.url.pathname, paletteItems);
		if (!href || href === '/search') return;
		recentPages = [href, ...recentPages.filter((h) => h !== href)].slice(0, 4);
		try { localStorage.setItem(RECENT_KEY, JSON.stringify(recentPages)); } catch { /* ignore */ }
	});

	// Badge counts follow the repo picked in the switcher.
	let counts = $derived.by(() => {
		if (!status) return null;
		if (selectedRepoValue === '') return status;
		return status.repos.find((r) => r.slug === selectedRepoValue) ?? null;
	});
	function countFor(item: NavItem): number | null {
		if (!item.count || !counts) return null;
		const n = counts[item.count];
		return typeof n === 'number' && n > 0 ? n : null;
	}
	function formatCount(n: number): string {
		return n > 999 ? `${Math.floor(n / 1000)}k` : String(n);
	}
	// Status and RepoInfo both carry last_sync.
	let lastSync = $derived(counts?.last_sync ?? null);

	async function refreshStatus() {
		try {
			status = await fetchStatus();
			repos = status.repos;
			// The remembered repo may have been removed since.
			if (selectedRepoValue && !repos.some((r) => r.slug === selectedRepoValue)) selectRepo('');
			forgeBySlug.set(
				Object.fromEntries(status.repos.map((r) => [r.slug, r.git_provider ?? 'github']))
			);
		} catch { /* ignore */ }
	}

	let isMac = $state(true);

	onMount(async () => {
		isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
		loadFoldedSections();
		try {
			autoCollapse = localStorage.getItem(AUTO_COLLAPSE_KEY) !== 'false';
		} catch { /* ignore */ }
		try {
			recentPages = JSON.parse(localStorage.getItem(RECENT_KEY) ?? '[]');
		} catch { /* ignore */ }
		theme.update((t) => t);
		// Independent calls: in parallel, so the menu (role + license) does
		// not wait for the slowest one.
		void refreshStatus();
		void fetchMe().then((m) => (me = m)).catch(() => {});
		void refreshAuthStatus().catch(() => {});
		void fetchLicense().then((l) => (license = l)).catch(() => {});
		try {
			bannerOpen = localStorage.getItem('wshm-anon-banner-dismissed') !== 'true';
		} catch { /* ignore */ }
	});

	// Keep the badge counts fresh while the app stays open.
	onMount(() => {
		// Not while the tab is hidden; catch up when it comes back.
		let lastPoll = Date.now();
		const tick = () => {
			if (document.hidden || Date.now() - lastPoll < 59_000) return;
			lastPoll = Date.now();
			void refreshStatus();
		};
		const poll = setInterval(tick, 60_000);
		document.addEventListener('visibilitychange', tick);
		return () => {
			clearInterval(poll);
			document.removeEventListener('visibilitychange', tick);
			stopCollapseTimer();
		};
	});

	function persistBannerDismiss() {
		try { localStorage.setItem('wshm-anon-banner-dismissed', 'true'); } catch { /* ignore */ }
	}

	let syncing = $state(false);

	async function runSync(full: boolean) {
		if (syncing) return;
		syncing = true;
		toast.dismiss(); // the previous result
		try {
			const { errors } = full ? await syncFull() : await syncIncremental();
			if (errors.length === 0) toast.success($t('sync.done'));
			else showSyncErrors(errors);
			await refreshStatus();
		} catch (e) {
			toast.error($t('sync.unknown'), { description: e instanceof Error ? e.message : undefined });
		}
		syncing = false;
	}

	// One message per cause and forge, with the repos it is about. It stays
	// until dismissed or until the next sync.
	function showSyncErrors(errors: SyncResult['errors']) {
		const groups: Record<string, string[]> = {};
		for (const e of errors) {
			const key = `${e.cause ?? 'unknown'} ${$forgeBySlug[e.repo] ?? 'github'}`;
			(groups[key] ??= []).push(e.repo);
		}
		for (const [key, slugs] of Object.entries(groups)) {
			const [cause, forge] = key.split(' ');
			const noToken = cause === 'rate_limit' && anonymousForges.includes(forge);
			toast.error($t(`sync.${cause}${noToken ? '.noToken' : ''}`).replace('{forge}', forgeLabel(forge)), {
				description: slugs.join(', '),
				duration: Infinity,
				action:
					(noToken || cause === 'bad_token') && canAccessRoute(me?.role, '/settings')
						? { label: $t('banner.addToken'), onClick: () => goto(tokenTab([forge])) }
						: undefined
			});
		}
	}

	// The Git providers tab only takes a GitHub token.
	function tokenTab(forges: string[]): string {
		return `/settings?tab=${forges.includes('github') ? 'git-providers' : 'secrets'}`;
	}

	// Forges running without a token. Older daemons only report GitHub.
	let anonymousForges: string[] = $derived.by(() => {
		const a = $authStatus;
		return a?.forge_tokens_missing ?? (a && !a.github ? ['github'] : []);
	});
	function forgeLabel(f: string): string {
		return (
			{ github: 'GitHub', gitlab: 'GitLab', gitea: 'Gitea', forgejo: 'Forgejo', 'azure-devops': 'Azure DevOps' }[f] ?? f
		);
	}

	// Auto-collapse the sidebar when a content page requests it (e.g. the graph
	// on interaction). Only reacts to real bumps (>0), so it never fires on load.
	let lastCollapseSignal = 0;
	$effect(() => {
		if ($collapseSidebarSignal > lastCollapseSignal) {
			lastCollapseSignal = $collapseSidebarSignal;
			sidebarOpen = false;
		}
	});

	$effect(() => {
		selectedRepo.set(selectedRepoValue === '' ? null : selectedRepoValue);
	});
	function selectRepo(slug: string) {
		selectedRepoValue = slug;
		sidebarProbe?.closeMobile();
	}
	let repoLabel = $derived(selectedRepoValue === '' ? 'All repos' : selectedRepoValue);
	// Icon mode has room for 3 letters: "rtk" for rtk, "wp" for wshm-pro.
	let repoShort = $derived.by(() => {
		if (selectedRepoValue === '') return 'All';
		const words = selectedRepoValue.split('/').pop()!.split(/[-_.]+/).filter(Boolean);
		return words.length > 1 ? words.map((w) => w[0]).join('').slice(0, 3) : (words[0] ?? '').slice(0, 3);
	});
	let repoSubtitle = $derived(
		syncing ? 'Syncing…' : (lastSync ? `${repoLabel} · ${timeAgo(lastSync)}` : repoLabel)
	);
</script>

<svelte:window onkeydown={onGlobalKeydown} />

{#snippet navLink(item: NavItem)}
	{@const Icon = item.icon}
	{@const n = countFor(item)}
	<Sidebar.MenuButton
		isActive={activeUrl === item.href}
		tooltipContent={item.shortcut ? `${item.label}  ·  G ${item.shortcut.toUpperCase()}` : item.label}
		class="relative h-7 text-[0.8125rem] text-sidebar-foreground/75 hover:text-sidebar-foreground data-active:bg-primary/12 data-active:text-sidebar-foreground data-active:[&>svg]:text-primary data-active:before:absolute data-active:before:inset-y-1.5 data-active:before:left-0 data-active:before:w-0.5 data-active:before:rounded-full data-active:before:bg-primary {n !== null ? 'pr-10' : ''}"
	>
		{#snippet child({ props })}
			<a href={item.href} aria-current={activeUrl === item.href ? 'page' : undefined} {...props}>
				<Icon />
				<span>{item.label}</span>
			</a>
		{/snippet}
	</Sidebar.MenuButton>
	{#if n !== null}
		<Sidebar.MenuBadge
			class="top-1 h-5 font-normal tabular-nums {item.countAttention
				? 'bg-primary/15 text-primary'
				: 'text-muted-foreground'}"
			title="{n} {item.count?.replace('_', ' ')}"
		>{formatCount(n)}</Sidebar.MenuBadge>
	{/if}
{/snippet}

{#if isLoginRoute}
	{@render children()}
{:else}
<Sidebar.Provider
	bind:open={sidebarOpen}
	onOpenChange={persistSidebarOpen}
	style="--sidebar-width: 15rem; --sidebar-width-icon: 3rem;"
>
	<a
		href="#main"
		class="sr-only rounded-md bg-primary px-3 py-2 text-sm text-primary-foreground focus:not-sr-only focus:fixed focus:top-2 focus:left-2 focus:z-50"
	>Skip to content</a>
	<Sidebar.Root collapsible="icon" onmouseenter={stopCollapseTimer} onmouseleave={armCollapseTimer}>
		<Sidebar.Header class="gap-1.5">
			<!-- Repo switcher: the "workspace" picker of Linear / Vercel. Sync
			     lives here because it acts on the selected repos. -->
			<div class="flex items-center gap-1 group-data-[collapsible=icon]:flex-col">
				<!-- The logo always goes home, also in icon mode. Dark backdrop keeps
				     the (dark) logo art visible on the light theme. -->
				<a
					href="/"
					title="Home (G D)"
					aria-label="Home"
					class="shrink-0 rounded-md p-1 ring-sidebar-ring transition-colors outline-hidden hover:bg-sidebar-accent focus-visible:ring-2 group-data-[collapsible=icon]:p-0"
				>
					<img src="/wizard-icon.png" alt="" class="size-8 rounded-md bg-gray-900 p-0.5" />
				</a>
			<Sidebar.Menu class="min-w-0 flex-1">
				<Sidebar.MenuItem>
					<DropdownMenu.Root>
						<DropdownMenu.Trigger>
							{#snippet child({ props })}
								<Sidebar.MenuButton
									size="lg"
									class="h-10 data-[state=open]:bg-sidebar-accent"
									title={iconMode ? repoSubtitle : undefined}
									aria-label="Repository: {repoLabel}"
									{...props}
								>
									{#if iconMode}
										<span class="w-full text-center text-[0.6875rem] font-semibold">{repoShort}</span>
									{:else}
										<div class="grid min-w-0 flex-1 text-left leading-tight">
											<span class="truncate text-sm font-semibold">wshm</span>
											<span class="truncate text-xs text-muted-foreground" title={lastSync ?? undefined}>{repoSubtitle}</span>
										</div>
										<ChevronsUpDownIcon class="ml-auto text-muted-foreground" />
									{/if}
								</Sidebar.MenuButton>
							{/snippet}
						</DropdownMenu.Trigger>
						<DropdownMenu.Content class="w-(--bits-dropdown-menu-anchor-width) min-w-56" align="start" sideOffset={4}>
							<DropdownMenu.Label class="text-xs text-muted-foreground">Repositories</DropdownMenu.Label>
							<DropdownMenu.Item onSelect={() => selectRepo('')}>
								<span class="flex-1 truncate">All repos</span>
								{#if selectedRepoValue === ''}<CheckIcon class="size-4" />{/if}
							</DropdownMenu.Item>
							{#each repos as r (r.slug)}
								<DropdownMenu.Item onSelect={() => selectRepo(r.slug)}>
									<span class="flex-1 truncate">{r.slug}</span>
									{#if selectedRepoValue === r.slug}<CheckIcon class="size-4" />{/if}
								</DropdownMenu.Item>
							{/each}
							<DropdownMenu.Separator />
							<DropdownMenu.Item
								disabled={syncing || !can(me?.role, 'syncIncremental')}
								onSelect={() => runSync(false)}
								title={can(me?.role, 'syncIncremental') ? undefined : 'Requires member role'}
							>
								<RefreshCwIcon class="size-4" />
								<span class="flex-1">Sync now</span>
								<span class="text-xs text-muted-foreground">changes</span>
							</DropdownMenu.Item>
							<DropdownMenu.Item
								disabled={syncing || !can(me?.role, 'syncFull')}
								onSelect={() => runSync(true)}
								title={can(me?.role, 'syncFull') ? undefined : 'Requires operator role'}
							>
								<RefreshCcwIcon class="size-4" />
								<span class="flex-1">Full re-sync</span>
								<span class="text-xs text-muted-foreground">slower</span>
							</DropdownMenu.Item>
						</DropdownMenu.Content>
					</DropdownMenu.Root>
				</Sidebar.MenuItem>
			</Sidebar.Menu>
			</div>
			<div class="flex items-center gap-1 group-data-[collapsible=icon]:flex-col">
				<Sidebar.Menu class="min-w-0 flex-1">
					<Sidebar.MenuItem>
						<Sidebar.MenuButton
							onclick={openPalette}
							tooltipContent="Search ({isMac ? '⌘' : 'Ctrl+'}K)"
							class="h-7 border border-sidebar-border text-[0.8125rem] text-muted-foreground group-data-[collapsible=icon]:border-0"
						>
							<SearchIcon />
							<span class="flex-1">Search…</span>
							<kbd class="pointer-events-none rounded border bg-background px-1 font-mono text-[0.625rem] group-data-[collapsible=icon]:hidden">
								{isMac ? '⌘' : 'Ctrl'} K
							</kbd>
						</Sidebar.MenuButton>
					</Sidebar.MenuItem>
				</Sidebar.Menu>
				<Sidebar.Trigger
					class="shrink-0 text-muted-foreground hover:text-foreground"
					title="Toggle sidebar ({isMac ? '⌘' : 'Ctrl+'}B)"
				/>
			</div>
		</Sidebar.Header>

		<Sidebar.Content class="gap-0">
			{#each navSections as section (section.name)}
				{#if section.name === 'Main'}
					<Sidebar.Group class="py-1">
						<Sidebar.Menu>
							{#each section.items as { item } (item.href)}
								<Sidebar.MenuItem>{@render navLink(item)}</Sidebar.MenuItem>
							{/each}
						</Sidebar.Menu>
						{#if iconMode}<Sidebar.Separator class="mx-auto mt-1 w-6!" />{/if}
					</Sidebar.Group>
				{:else if iconMode}
					<!-- Icon mode: one button per group, its pages in a flyout, so the
					     groups stay readable and the rail never overflows. -->
					{@const SectionIcon = sectionIcons[section.name as keyof typeof sectionIcons]}
					{@const flat = section.items.flatMap((e) => [e.item, ...e.children])}
					{@const groupActive = flat.some((i) => i.href === activeUrl)}
					{@const groupCount = flat.reduce((acc, i) => acc + (i.countAttention ? (countFor(i) ?? 0) : 0), 0)}
					<Sidebar.Group class="py-0.5">
						<Sidebar.Menu>
							<Sidebar.MenuItem>
								<DropdownMenu.Root>
									<DropdownMenu.Trigger>
										{#snippet child({ props })}
											<Sidebar.MenuButton
												{...props}
												isActive={groupActive}
												title={section.name}
												aria-label={section.name}
												class="relative text-sidebar-foreground/75 hover:text-sidebar-foreground data-active:bg-primary/12 data-active:text-sidebar-foreground data-active:[&>svg]:text-primary data-active:before:absolute data-active:before:inset-y-1.5 data-active:before:left-0 data-active:before:w-0.5 data-active:before:rounded-full data-active:before:bg-primary data-[state=open]:bg-sidebar-accent"
											>
												<SectionIcon />
												{#if groupCount > 0}
													<span class="absolute top-1 right-1 size-1.5 rounded-full bg-primary"></span>
												{/if}
											</Sidebar.MenuButton>
										{/snippet}
									</DropdownMenu.Trigger>
									<DropdownMenu.Content side="right" align="start" sideOffset={8} class="min-w-52">
										<DropdownMenu.Label class="text-xs text-muted-foreground">{section.name}</DropdownMenu.Label>
										{#each flat as i (i.href)}
											{@const ItemIcon = i.icon}
											{@const n = countFor(i)}
											<DropdownMenu.Item
												onSelect={() => goto(i.href)}
												class={activeUrl === i.href ? 'bg-primary/12 text-foreground [&>svg]:text-primary' : ''}
											>
												<ItemIcon class="size-4 {i.parent ? 'ml-3' : ''}" />
												<span class="flex-1">{i.label}</span>
												{#if n !== null}
													<span class="text-xs tabular-nums {i.countAttention ? 'text-primary' : 'text-muted-foreground'}">{formatCount(n)}</span>
												{:else if i.shortcut}
													<span class="text-xs text-muted-foreground">G {i.shortcut.toUpperCase()}</span>
												{/if}
											</DropdownMenu.Item>
										{/each}
									</DropdownMenu.Content>
								</DropdownMenu.Root>
							</Sidebar.MenuItem>
						</Sidebar.Menu>
					</Sidebar.Group>
				{:else}
					<Collapsible.Root
						open={sectionOpen(section)}
						onOpenChange={(o) => setSectionOpen(section.name, o)}
						class="group/collapsible"
					>
						<Sidebar.Group class="py-1">
							<Sidebar.GroupLabel class="h-7 text-xs font-medium text-muted-foreground hover:text-foreground">
								{#snippet child({ props })}
									<Collapsible.Trigger {...props}>
										{section.name}
										<ChevronRightIcon
											class="ml-1 size-3 opacity-0 transition-[transform,opacity] group-hover/collapsible:opacity-100 group-data-[state=closed]/collapsible:opacity-100 group-data-[state=open]/collapsible:rotate-90"
										/>
									</Collapsible.Trigger>
								{/snippet}
							</Sidebar.GroupLabel>
							<Collapsible.Content>
								<Sidebar.GroupContent>
									<Sidebar.Menu>
										{#each section.items as { item, children: subs } (item.href)}
											<Sidebar.MenuItem>
												{@render navLink(item)}
												{#if subs.length > 0}
													<Sidebar.MenuSub class="mr-0 border-l-primary/30 bg-black/[0.04] py-1 dark:bg-black/25">
														{#each subs as sub (sub.href)}
															{@const SubIcon = sub.icon}
															<Sidebar.MenuSubItem>
																<Sidebar.MenuSubButton
																	href={sub.href}
																	isActive={activeUrl === sub.href}
																	class="h-6 text-xs text-muted-foreground hover:text-sidebar-foreground data-active:bg-primary/12 data-active:font-medium data-active:text-primary data-active:[&>svg]:text-primary"
																	aria-current={activeUrl === sub.href ? 'page' : undefined}
																>
																	<SubIcon />
																	<span>{sub.label}</span>
																</Sidebar.MenuSubButton>
															</Sidebar.MenuSubItem>
														{/each}
													</Sidebar.MenuSub>
												{/if}
											</Sidebar.MenuItem>
										{/each}
									</Sidebar.Menu>
								</Sidebar.GroupContent>
							</Collapsible.Content>
						</Sidebar.Group>
					</Collapsible.Root>
				{/if}
			{/each}
		</Sidebar.Content>

		<Sidebar.Footer class="gap-1 border-t border-sidebar-border">
			<Sidebar.Menu>
				{#if showSettings}
					<Sidebar.MenuItem>{@render navLink(settingsItem)}</Sidebar.MenuItem>
				{/if}
				<Sidebar.MenuItem>
					<DropdownMenu.Root>
						<DropdownMenu.Trigger>
							{#snippet child({ props })}
								<Sidebar.MenuButton size="lg" class="data-[state=open]:bg-sidebar-accent" {...props}>
									<Avatar.Root class="size-8 shrink-0 rounded-md">
										<Avatar.Fallback class="rounded-md bg-primary text-xs font-semibold text-primary-foreground">
											{me ? meInitial(me) : '?'}
										</Avatar.Fallback>
									</Avatar.Root>
									<div class="grid min-w-0 flex-1 text-left leading-tight">
										<span class="truncate text-sm">{me ? meLabel(me) : 'Not signed in'}</span>
										<span class="truncate text-xs text-muted-foreground">
											{me?.role ?? ''}{me?.role ? ' · ' : ''}{license?.is_pro ? 'Enterprise' : 'OSS'} v{license?.version ?? '…'}
										</span>
									</div>
									<ChevronsUpDownIcon class="ml-auto text-muted-foreground" />
								</Sidebar.MenuButton>
							{/snippet}
						</DropdownMenu.Trigger>
						<DropdownMenu.Content class="w-(--bits-dropdown-menu-anchor-width) min-w-56" side="top" align="start" sideOffset={4}>
							{#if me}
								<DropdownMenu.Label class="font-normal">
									<div class="truncate text-sm">{meLabel(me)}</div>
									<div class="text-xs text-muted-foreground">
										{me.auth_method === 'sso' ? 'Signed in with SSO' : 'Local account'}
									</div>
								</DropdownMenu.Label>
								<DropdownMenu.Separator />
							{/if}
							<DropdownMenu.CheckboxItem
								checked={autoCollapse}
								onCheckedChange={(v) => setAutoCollapse(v === true)}
								closeOnSelect={false}
							>
								<TimerIcon class="size-4" />
								<span class="flex-1">Auto-collapse menu</span>
								<span class="text-xs text-muted-foreground">10 s</span>
							</DropdownMenu.CheckboxItem>
							<DropdownMenu.Item onSelect={toggleTheme}>
								{#if currentTheme === 'dark'}<SunIcon class="size-4" />{:else}<MoonIcon class="size-4" />{/if}
								<span class="flex-1">{currentTheme === 'dark' ? 'Light mode' : 'Dark mode'}</span>
							</DropdownMenu.Item>
							<DropdownMenu.Separator />
							<DropdownMenu.Item onSelect={handleLogout}>
								<LogOutIcon class="size-4" />
								<span>Sign out</span>
							</DropdownMenu.Item>
						</DropdownMenu.Content>
					</DropdownMenu.Root>
				</Sidebar.MenuItem>
			</Sidebar.Menu>
		</Sidebar.Footer>
		<Sidebar.Rail />
	</Sidebar.Root>

	<SidebarCollapsedProbe bind:this={sidebarProbe} bind:collapsed={iconMode} />
	<!-- Also read out by screen readers. -->
	<Toaster theme={currentTheme} closeButton />
	<CommandPalette bind:open={paletteOpen} items={paletteItems} recent={recentPages} />

	<div class="flex min-w-0 flex-1 flex-col">
		<!-- Phones: the sidebar is a sheet, opened from here. -->
		<header class="sticky top-0 z-20 flex h-12 shrink-0 items-center gap-1 border-b bg-background px-1 md:hidden">
			<Sidebar.Trigger class="size-10" aria-label="Open menu" />
			<span class="min-w-0 flex-1 truncate font-semibold">{pageLabel}</span>
			<Button variant="ghost" class="size-10" aria-label="Search" onclick={openPalette}><SearchIcon /></Button>
		</header>
		<main id="main" tabindex="-1" class="min-w-0 flex-1 p-3 outline-none">
			{#if anonymousForges.length > 0 && bannerOpen}
				<div class="mb-3 flex items-center gap-x-3 rounded-md border bg-muted/40 py-1 pr-1 pl-3 text-sm text-muted-foreground">
					<p class="flex-1">
						{$t('banner.noToken').replace('{forge}', anonymousForges.map(forgeLabel).join(' / '))}
						{#if canAccessRoute(me?.role, '/settings')}
							<a href={tokenTab(anonymousForges)} class="underline">{$t('banner.addToken')}</a>
						{/if}
					</p>
					<Button
						variant="ghost"
						size="icon-sm"
						onclick={() => {
							bannerOpen = false;
							persistBannerDismiss();
						}}
						aria-label={$t('common.dismiss')}
					>
						<XIcon />
					</Button>
				</div>
			{/if}
			{@render children()}
		</main>
	</div>
</Sidebar.Provider>
{/if}
