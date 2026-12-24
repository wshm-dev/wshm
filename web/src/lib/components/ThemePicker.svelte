<script lang="ts">
	import { RadioGroup } from 'bits-ui';
	import * as Card from '$lib/components/ui/card';
	import { theme, themeMode, palette, PALETTES, type Palette, type ThemeMode } from '$lib/stores';
	import SunIcon from '@lucide/svelte/icons/sun';
	import MoonIcon from '@lucide/svelte/icons/moon';
	import MonitorIcon from '@lucide/svelte/icons/monitor';
	import CheckIcon from '@lucide/svelte/icons/check';

	const modes: { id: ThemeMode; label: string; icon: typeof SunIcon }[] = [
		{ id: 'light', label: 'Light', icon: SunIcon },
		{ id: 'dark', label: 'Dark', icon: MoonIcon },
		{ id: 'system', label: 'System', icon: MonitorIcon }
	];

	// Swatches for the cards. They mirror the palette blocks in app.css so a
	// card can preview a theme without applying it.
	type Swatch = { accent: string; bg: string; sidebar: string; line: string };
	const previews: Record<Palette, { label: string; hint: string; light: Swatch; dark: Swatch }> = {
		default: {
			label: 'Default',
			hint: 'Blue accent on neutral zinc',
			light: { accent: 'oklch(0.53 0.245 262.881)', bg: 'oklch(1 0 0)', sidebar: 'oklch(0.975 0.002 286)', line: 'oklch(0.92 0.004 286.32)' },
			dark: { accent: 'oklch(0.57 0.24 261.5)', bg: 'oklch(0.141 0.005 285.823)', sidebar: 'oklch(0.185 0.005 285.885)', line: 'oklch(0.274 0.006 286.033)' }
		},
		violet: {
			label: 'Violet',
			hint: 'The wshm brand color',
			light: { accent: 'oklch(0.541 0.247 293.009)', bg: 'oklch(1 0 0)', sidebar: 'oklch(0.975 0.002 286)', line: 'oklch(0.92 0.004 286.32)' },
			dark: { accent: 'oklch(0.58 0.25 292.717)', bg: 'oklch(0.141 0.005 285.823)', sidebar: 'oklch(0.185 0.005 285.885)', line: 'oklch(0.274 0.006 286.033)' }
		},
		emerald: {
			label: 'Emerald',
			hint: 'Calm green accent',
			light: { accent: 'oklch(0.475 0.11 164)', bg: 'oklch(1 0 0)', sidebar: 'oklch(0.975 0.002 286)', line: 'oklch(0.92 0.004 286.32)' },
			dark: { accent: 'oklch(0.696 0.17 162.48)', bg: 'oklch(0.141 0.005 285.823)', sidebar: 'oklch(0.185 0.005 285.885)', line: 'oklch(0.274 0.006 286.033)' }
		},
		amber: {
			label: 'Amber',
			hint: 'Warm accent',
			light: { accent: 'oklch(0.666 0.179 58.318)', bg: 'oklch(1 0 0)', sidebar: 'oklch(0.975 0.002 286)', line: 'oklch(0.92 0.004 286.32)' },
			dark: { accent: 'oklch(0.769 0.188 70.08)', bg: 'oklch(0.141 0.005 285.823)', sidebar: 'oklch(0.185 0.005 285.885)', line: 'oklch(0.274 0.006 286.033)' }
		},
		rose: {
			label: 'Rose',
			hint: 'Vivid pink-red accent',
			light: { accent: 'oklch(0.555 0.24 17.585)', bg: 'oklch(1 0 0)', sidebar: 'oklch(0.975 0.002 286)', line: 'oklch(0.92 0.004 286.32)' },
			dark: { accent: 'oklch(0.57 0.24 17)', bg: 'oklch(0.141 0.005 285.823)', sidebar: 'oklch(0.185 0.005 285.885)', line: 'oklch(0.274 0.006 286.033)' }
		},
		graphite: {
			label: 'Graphite',
			hint: 'No color, just ink',
			light: { accent: 'oklch(0.21 0.006 285.885)', bg: 'oklch(1 0 0)', sidebar: 'oklch(0.975 0.002 286)', line: 'oklch(0.92 0.004 286.32)' },
			dark: { accent: 'oklch(0.92 0.004 286.32)', bg: 'oklch(0.141 0.005 285.823)', sidebar: 'oklch(0.185 0.005 285.885)', line: 'oklch(0.274 0.006 286.033)' }
		},
		midnight: {
			label: 'Midnight',
			hint: 'Navy surfaces, cyan accent',
			light: { accent: 'oklch(0.5 0.105 223.128)', bg: 'oklch(0.985 0.004 250)', sidebar: 'oklch(0.955 0.014 252)', line: 'oklch(0.915 0.022 252)' },
			dark: { accent: 'oklch(0.715 0.143 215.221)', bg: 'oklch(0.16 0.03 262)', sidebar: 'oklch(0.185 0.034 262)', line: 'oklch(0.28 0.045 262)' }
		},
		contrast: {
			label: 'High contrast',
			hint: 'Black and white, strong borders',
			light: { accent: 'oklch(0.45 0.25 264)', bg: 'oklch(1 0 0)', sidebar: 'oklch(1 0 0)', line: 'oklch(0.45 0 0)' },
			dark: { accent: 'oklch(0.78 0.16 250)', bg: 'oklch(0 0 0)', sidebar: 'oklch(0.06 0 0)', line: 'oklch(1 0 0 / 50%)' }
		}
	};
</script>

<div class="space-y-4">
	<Card.Root>
		<Card.Header>
			<Card.Title>Mode</Card.Title>
			<Card.Description>System follows your operating system and switches automatically.</Card.Description>
		</Card.Header>
		<Card.Content>
			<RadioGroup.Root
				class="inline-flex rounded-lg border p-0.5"
				aria-label="Color mode"
				value={$themeMode}
				onValueChange={(v) => themeMode.set(v as ThemeMode)}
			>
				{#each modes as m (m.id)}
					{@const Icon = m.icon}
					<RadioGroup.Item
						value={m.id}
						class="flex items-center gap-1.5 rounded-md px-3 py-1.5 text-sm text-muted-foreground transition-colors not-data-checked:hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none data-checked:bg-primary data-checked:text-primary-foreground"
					>
						<Icon class="size-4" />
						{m.label}
					</RadioGroup.Item>
				{/each}
			</RadioGroup.Root>
		</Card.Content>
	</Card.Root>

	<Card.Root>
		<Card.Header>
			<Card.Title>Theme</Card.Title>
			<Card.Description>Accent and surface colors. Every theme has a light and a dark variant.</Card.Description>
		</Card.Header>
		<Card.Content>
			<RadioGroup.Root
				class="grid grid-cols-2 gap-3 sm:grid-cols-3 xl:grid-cols-4"
				aria-label="Theme"
				value={$palette}
				onValueChange={(v) => palette.set(v as Palette)}
			>
				{#each PALETTES as id (id)}
					{@const p = previews[id]}
					{@const sw = $theme === 'dark' ? p.dark : p.light}
					<RadioGroup.Item
						value={id}
						class="overflow-hidden rounded-lg border text-left transition-shadow hover:shadow-md focus-visible:outline-2 focus-visible:outline-offset-4 focus-visible:outline-ring data-checked:ring-2 data-checked:ring-primary"
					>
						<!-- Mini app: sidebar with an active item, content with a button. -->
						<div class="flex h-20" style="background: {sw.bg}">
							<div class="flex w-1/3 flex-col gap-1 p-1.5" style="background: {sw.sidebar}; border-right: 1px solid {sw.line}">
								<span class="h-1.5 w-3/4 rounded-full" style="background: {sw.line}"></span>
								<span class="h-1.5 w-full rounded-full" style="background: {sw.accent}"></span>
								<span class="h-1.5 w-2/3 rounded-full" style="background: {sw.line}"></span>
								<span class="h-1.5 w-3/4 rounded-full" style="background: {sw.line}"></span>
							</div>
							<div class="flex flex-1 flex-col gap-1.5 p-2">
								<span class="h-2 w-2/3 rounded-full" style="background: {sw.line}"></span>
								<span class="h-1.5 w-full rounded-full" style="background: {sw.line}"></span>
								<span class="mt-auto h-3 w-10 rounded" style="background: {sw.accent}"></span>
							</div>
						</div>
						<div class="flex items-start gap-2 border-t p-2">
							<div class="min-w-0 flex-1">
								<div class="truncate text-sm font-medium">{p.label}</div>
								<div class="truncate text-xs text-muted-foreground">{p.hint}</div>
							</div>
							{#if $palette === id}<CheckIcon class="size-4 shrink-0 text-primary" />{/if}
						</div>
					</RadioGroup.Item>
				{/each}
			</RadioGroup.Root>
		</Card.Content>
	</Card.Root>
</div>
