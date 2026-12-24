import { get } from 'svelte/store';
import { selectedRepo } from './stores';
import { tr } from './i18n';

const BASE = '/api/v1';

function repoParams(): Record<string, string> {
	const repo = get(selectedRepo);
	return repo ? { repo } : {};
}

/** A read the server refused. `message` is ready to show to the user. */
export class ApiError extends Error {
	constructor(readonly status: number) {
		super(
			status === 401 ? tr('error.session')
				: status === 403 ? tr('error.forbidden')
				: status === 404 ? tr('error.notFound')
				: `${tr('error.server')} ${status}`
		);
	}
}

/** The JSON body, or the error the daemon put in it as a readable Error, or
 * the status when a proxy answered with something else than JSON. */
async function jsonOrThrow<T>(res: Response): Promise<T> {
	const json = await res.json().catch(() => null);
	if (!res.ok || !json) throw new Error(json?.error || json?.message || `HTTP ${res.status}`);
	return json as T;
}

async function apiGet<T>(path: string, params?: Record<string, string | number>): Promise<T> {
	// `new URL` already splits "/logs?tail=100" into pathname="/logs" and
	// searchParams="tail=100". We prepend BASE to `url.pathname` (NOT the
	// raw `path`) so a literal '?' in the original path is not
	// percent-encoded into the pathname (oauth2-proxy then sees a path
	// that doesn't match any backend route and falls through to the SPA).
	const url = new URL(path, window.location.origin);
	url.pathname = `${BASE}${url.pathname}`;
	const merged = { ...repoParams(), ...params };
	for (const [key, value] of Object.entries(merged)) {
		url.searchParams.set(key, String(value));
	}
	// fetch() only rejects when no answer came back at all.
	const res = await fetch(url.toString()).catch(() => {
		throw new Error(tr('error.network'));
	});
	if (!res.ok) throw new ApiError(res.status);
	// oauth2-proxy returns HTML (200 or 302→follow→HTML) when the SSO
	// session expired silently. Without this guard `res.json()` throws
	// "Unexpected token '<'". Surface a clean message instead of
	// auto-redirecting (auto-redirect caused a re-login loop on the
	// /logs polling page).
	const ct = res.headers.get('content-type') ?? '';
	if (ct.includes('text/html')) {
		throw new Error(tr('error.session'));
	}
	return res.json();
}

export interface RepoInfo {
	slug: string;
	open_issues: number;
	untriaged: number;
	open_prs: number;
	unanalyzed: number;
	conflicts: number;
	last_sync: string | null;
	apply: boolean;
	/** Forge of the repo (github, gitlab, gitea, forgejo, azure-devops). */
	git_provider?: string;
}

export interface DailyCount {
	date: string;
	repo: string;
	issues: number;
	prs: number;
}

export interface Status {
	open_issues: number;
	untriaged: number;
	open_prs: number;
	unanalyzed: number;
	conflicts: number;
	issues_new_7d: number;
	prs_new_7d: number;
	daily_activity: DailyCount[];
	last_sync: string | null;
	repos: RepoInfo[];
}

export interface Issue {
	repo: string;
	/** Public web URL on the source forge (GitHub/GitLab/Gitea/Forgejo/Azure DevOps).
	 *  Optional because older daemon versions didn't include it. */
	url?: string | null;
	number: number;
	title: string;
	body: string | null;
	state: string;
	labels: string[];
	author: string | null;
	priority: string | null;
	category: string | null;
	pr_status: string | null;
	created_at: string;
	updated_at: string;
	/** GitHub 👍 (+1) reaction count. Sizes the issue node in the label graph. */
	reactions_plus1?: number | null;
	/** "Grand domains" the AI triage tagged this issue with. */
	domains?: string[] | null;
}

export interface PullRequest {
	repo: string;
	/** Public web URL on the source forge. Optional for backward compat. */
	url?: string | null;
	number: number;
	title: string;
	body: string | null;
	state: string;
	labels: string[];
	author: string | null;
	head_ref: string | null;
	base_ref: string | null;
	risk: string | null;
	risk_level: string | null;
	pr_type: string | null;
	summary: string | null;
	ci_status: string | null;
	mergeable: boolean | null;
	created_at: string;
	updated_at: string;
	/** GitHub review decision: "approved" | "changes_requested" | "review_required" | null. */
	review_decision?: string | null;
	/** When the current review decision was first observed (RFC3339). */
	review_decision_at?: string | null;
	/** GitHub 👍 (+1) reaction count on the PR. Optional — filled by the
	 *  pulls-reactions sync pass; sizes the PR node in the label graph. */
	reactions_plus1?: number | null;
	/** "Grand domains" the AI review tagged this PR with (codex, bun, …).
	 *  Optional — present once the PR has been analyzed. Drives the domain
	 *  filters in the PR network graph. */
	domains?: string[] | null;
}

export interface TriageResult {
	repo: string;
	issue_number: number;
	category: string;
	confidence: number;
	priority: string;
	summary: string | null;
	acted_at: string | null;
}

export interface QueueEntry {
	repo: string;
	number: number;
	title: string;
	score: number;
	ci_status: string | null;
	mergeable: boolean | null;
	risk_level: string | null;
	pr_type: string | null;
	created_at: string;
}

export interface ActivityEntry {
	repo: string;
	action: string;
	target_type: 'issue' | 'pr';
	target_number: number;
	summary: string;
	created_at: string;
}

/** Row as the daemon sends it (`ActivityEntry` in web.rs). */
interface RawActivity {
	type: 'triage' | 'pr_analysis';
	repo: string;
	number: number;
	summary: string | null;
	at: string;
}

export function fetchStatus(): Promise<Status> {
	return apiGet<Status>('/status');
}

export interface IssueBrief {
	repo: string;
	number: number;
	title: string;
	priority: string | null;
	category: string | null;
	labels: string[];
	age_days: number;
}

export interface PrBrief {
	repo: string;
	number: number;
	title: string;
	risk_level: string | null;
	ci_status: string | null;
	has_conflicts: boolean;
	age_days: number;
}

export interface Summary {
	repos: string[];
	/** Sync of the repo synced longest ago; null when one never was. */
	last_sync: string | null;
	open_issues: number;
	untriaged_issues: number;
	/** The most urgent ones; `high_priority_total` counts them all. */
	high_priority_issues: IssueBrief[];
	high_priority_total: number;
	/** What comes after the urgent ones, by priority then age. */
	top_issues: IssueBrief[];
	open_prs: number;
	unanalyzed_prs: number;
	/** High risk or in conflict; `high_risk_total` counts them all. */
	high_risk_prs: PrBrief[];
	high_risk_total: number;
	top_prs: PrBrief[];
	conflicts: number;
}

export function fetchSummary(): Promise<Summary> {
	return apiGet<Summary>('/summary');
}

/** Standard envelope for paginated list endpoints. */
export interface Page<T> {
	items: T[];
	total: number;
	limit: number;
	offset: number;
}

export interface PageOpts {
	limit?: number;
	offset?: number;
	/** `/issues` and `/pulls`: leave the markdown bodies out of the list. */
	body?: false;
}

function pageParams(opts?: PageOpts): Record<string, string | number> {
	const p: Record<string, string | number> = {};
	if (opts?.limit !== undefined) p.limit = opts.limit;
	if (opts?.offset !== undefined) p.offset = opts.offset;
	if (opts?.body === false) p.body = 'false';
	return p;
}

export function fetchIssues(opts?: PageOpts & { state?: string }): Promise<Page<Issue>> {
	return apiGet<Page<Issue>>('/issues', { state: opts?.state ?? 'open', ...pageParams(opts) });
}

export function fetchPulls(opts?: PageOpts & { state?: string }): Promise<Page<PullRequest>> {
	return apiGet<Page<PullRequest>>('/pulls', { state: opts?.state ?? 'open', ...pageParams(opts) });
}

/** Issues with this number, whatever their state: one per repo that has it. */
export async function fetchIssuesByNumber(number: number, repo?: string | null): Promise<Issue[]> {
	return (await apiGet<Page<Issue>>('/issues', repo ? { number, repo } : { number })).items;
}

/** PRs with this number, whatever their state: one per repo that has it. */
export async function fetchPullsByNumber(number: number, repo?: string | null): Promise<PullRequest[]> {
	return (await apiGet<Page<PullRequest>>('/pulls', repo ? { number, repo } : { number })).items;
}

export function fetchTriage(opts?: PageOpts): Promise<Page<TriageResult>> {
	return apiGet<Page<TriageResult>>('/triage', pageParams(opts));
}

export function fetchQueue(opts?: PageOpts): Promise<Page<QueueEntry>> {
	return apiGet<Page<QueueEntry>>('/queue', pageParams(opts));
}

export async function fetchActivity(opts?: PageOpts): Promise<Page<ActivityEntry>> {
	const page = await apiGet<Page<RawActivity>>('/activity', pageParams(opts));
	return {
		...page,
		items: page.items.map((r) => ({
			repo: r.repo,
			action: r.type === 'triage' ? 'triage' : 'analyze',
			target_type: r.type === 'triage' ? 'issue' : 'pr',
			target_number: r.number,
			summary: r.summary ?? '',
			created_at: r.at
		}))
	};
}

/** One observed mutation of an issue / PR field (see `db::history`). */
export interface HistoryEvent {
	id: number;
	repo: string;
	kind: 'issue' | 'pr' | string;
	number: number;
	field: string;
	/** JSON array for `labels`, raw value otherwise; null when unknown. */
	old_value: string | null;
	new_value: string | null;
	source: 'sync' | 'webhook' | 'wshm' | string;
	actor: string | null;
	observed_at: string;
}

export interface HistoryOpts extends PageOpts {
	kind?: string;
	source?: string;
	field?: string;
	number?: number;
	since?: string;
	until?: string;
}

export function fetchHistory(opts?: HistoryOpts): Promise<Page<HistoryEvent>> {
	const p: Record<string, string | number> = pageParams(opts);
	for (const k of ['kind', 'source', 'field', 'since', 'until'] as const) {
		const v = opts?.[k];
		if (v) p[k] = v;
	}
	if (opts?.number !== undefined) p.number = opts.number;
	return apiGet<Page<HistoryEvent>>('/history', p);
}

// ---------------------------------------------------------------------------
// Changelog
// ---------------------------------------------------------------------------

export interface ChangelogPr {
	repo: string;
	number: number;
	title: string;
	author: string | null;
	labels: string[];
	/** null: closed, and wshm does not know whether it was merged. */
	merged_at: string | null;
	/** Merge date, else last update. */
	date: string;
}

export interface ChangelogSection {
	name: string;
	pull_requests: ChangelogPr[];
}

export interface ChangelogResult {
	sections: ChangelogSection[];
	/** Repos whose closed PRs are listed, merged or not. */
	unknown_merges: string[];
}

export function fetchChangelog(): Promise<ChangelogResult> {
	return apiGet<ChangelogResult>('/changelog');
}

// ---------------------------------------------------------------------------
// Revert
// ---------------------------------------------------------------------------

export interface RevertRepo {
	repo: string;
	triage_results: number;
	pr_analyses: number;
	labels_to_remove: number;
}

export interface RevertPreview {
	repos: RevertRepo[];
}

export function fetchRevertPreview(): Promise<RevertPreview> {
	return apiGet<RevertPreview>('/revert/preview');
}

// ---------------------------------------------------------------------------
// Backups
// ---------------------------------------------------------------------------

export interface BackupEntry {
	name: string;
	path: string;
	size: number;
	created_at: string;
}

export interface BackupsResult {
	backups: BackupEntry[];
}

export function fetchBackups(): Promise<BackupsResult> {
	return apiGet<BackupsResult>('/backups');
}

export function createBackup(): Promise<{ name: string; size: number; files: string[] }> {
	return apiPost('/backup', {});
}

export interface RestoreResult {
	files: string[];
	/** Files of repositories this server does not track. */
	skipped: string[];
	/** Backup of the replaced data; null when there was none. */
	previous: string | null;
	/** config.toml or credentials changed: the daemon reads them at startup. */
	restart_needed: boolean;
}

export function restoreBackup(filename: string): Promise<RestoreResult> {
	return apiPost('/restore', { path: filename });
}

// ---------------------------------------------------------------------------
// Sync (manual)
// ---------------------------------------------------------------------------

export interface SyncResult {
	status: string;
	synced: string[];
	errors: { repo: string; error: string; cause?: string }[];
}

async function sync(kind: 'full' | 'incremental'): Promise<SyncResult> {
	const repo = get(selectedRepo);
	const query = repo ? `?repo=${encodeURIComponent(repo)}` : '';
	return jsonOrThrow(await apiMutate(`/sync/${kind}${query}`, { method: 'POST' }));
}

export function syncFull(): Promise<SyncResult> {
	return sync('full');
}

export function syncIncremental(): Promise<SyncResult> {
	return sync('incremental');
}

// ---------------------------------------------------------------------------
// License
// ---------------------------------------------------------------------------

export interface LicenseFeature {
	id: string;
	label: string;
	enabled: boolean;
}

export interface LicenseInfo {
	/** Enterprise binary (drives the Enterprise-only pages). */
	is_pro: boolean;
	/** A license unlocks at least one Enterprise feature. Older daemons
	 *  don't send it. */
	licensed?: boolean;
	plan: string;
	features: LicenseFeature[];
	oss_features: string[];
	/** Version of the running daemon (CARGO_PKG_VERSION). Set in
	 *  v0.30.1+; older deploys return undefined and the SPA falls
	 *  back to a generic label. */
	version?: string;
}

export function fetchLicense(): Promise<LicenseInfo> {
	return apiGet<LicenseInfo>('/license');
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

export interface SearchHit {
	kind: 'issue' | 'pull' | 'triage' | 'comment';
	repo: string;
	number: number;
	title: string;
	/** Plain text with `<mark>` match markers, not HTML: render via `snippetParts`. */
	snippet: string;
	updated_at: string;
	rank?: number;
}

export function searchAll(opts: {
	q: string;
	limit?: number;
	offset?: number;
}): Promise<Page<SearchHit>> {
	const params: Record<string, string | number> = { q: opts.q };
	if (opts.limit !== undefined) params.limit = opts.limit;
	if (opts.offset !== undefined) params.offset = opts.offset;
	return apiGet<Page<SearchHit>>('/search', params);
}

export async function activateLicense(key: string): Promise<{ status: string; plan?: string; message: string }> {
	const res = await fetch(`${BASE}/license/activate`, {
		method: 'POST',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify({ license_key: key }),
	});
	return res.json();
}

// ---------------------------------------------------------------------------
// Repos & Auth (Settings page)
// ---------------------------------------------------------------------------

export interface RepoListEntry {
	slug: string;
	apply: boolean;
	wshm_dir: string;
}

export interface ReposListResponse {
	repos: RepoListEntry[];
	dynamic_add_supported: boolean;
}

export function fetchRepos(): Promise<ReposListResponse> {
	return apiGet<ReposListResponse>('/repos');
}

/** CSRF-defeating header injected on every state-changing request.
 * The daemon rejects POST/PATCH/PUT/DELETE under /api/v1/ that lack
 * this (or X-Requested-With). Browsers cannot set custom headers
 * cross-origin without a CORS preflight that we never grant. */
const CSRF_HEADERS = { 'X-Wshm-Csrf': '1' } as const;

async function apiPost<T>(path: string, body: unknown): Promise<T> {
	const res = await fetch(`${BASE}${path}`, {
		method: 'POST',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(body),
	});
	return jsonOrThrow(res);
}

/** Issue a state-changing fetch with the CSRF header pre-filled. Use
 * for ad-hoc PATCH/PUT/DELETE/POST that don't go through `apiPost`. */
export async function apiMutate(
	path: string,
	init: RequestInit & { method: 'POST' | 'PATCH' | 'PUT' | 'DELETE' },
): Promise<Response> {
	return fetch(`${BASE}${path}`, {
		...init,
		headers: { ...(init.headers ?? {}), ...CSRF_HEADERS },
	});
}

export function addRepo(slug: string, path?: string): Promise<{ status: string; slug: string; path: string; message: string }> {
	return apiPost('/repos', path ? { slug, path } : { slug });
}

export async function removeRepo(slug: string): Promise<{ status: string; slug: string; message: string }> {
	const res = await apiMutate(`/repos/${encodeURIComponent(slug)}`, { method: 'DELETE' });
	const json = await res.json();
	if (!res.ok) {
		throw new Error((json && (json.error || json.message)) || `HTTP ${res.status}`);
	}
	return json;
}

export interface AuthStatus {
	github: boolean;
	anthropic: 'oauth' | 'api_key' | null;
	/** Forges of tracked repos running without a token (anonymous mode). */
	forge_tokens_missing?: string[];
}

export function fetchAuthStatus(): Promise<AuthStatus> {
	return apiGet<AuthStatus>('/auth/status');
}

export function setGithubToken(token: string): Promise<{ status: string; message: string; backend?: string }> {
	return apiPost('/auth/github', { token });
}

export function setAnthropicToken(token: string, kind: 'oauth' | 'api_key'): Promise<{ status: string; message: string; backend?: string }> {
	return apiPost('/auth/anthropic', { token, kind });
}

export async function removeGithubToken(): Promise<{ status: string; removed: boolean; message: string }> {
	return jsonOrThrow(await apiMutate('/auth/github', { method: 'DELETE' }));
}

export async function removeAnthropicToken(): Promise<{ status: string; removed: boolean; message: string }> {
	return jsonOrThrow(await apiMutate('/auth/anthropic', { method: 'DELETE' }));
}

export type Role = 'admin' | 'operator' | 'member' | 'viewer';

export interface RepoFilters {
	skip_authors: string[];
	target_branches: string[];
	skip_drafts: boolean;
	triage_only_labels: string[];
	triage_skip_labels: string[];
	triage_max_age_days: number;
	analyze_min_loc: number;
	analyze_max_loc: number;
	auto_pr_only_labels: string[];
	auto_pr_target_branch: string;
	auto_merge_only_authors: string[];
	auto_merge_only_labels: string[];
	auto_merge_min_approvals: number;
	auto_merge_max_loc: number;
}

export interface RepoFeatures {
	collect_issues: boolean;
	collect_prs: boolean;
	triage_issues: boolean;
	analyze_prs: boolean;
	related_history: boolean;
	review_prs: boolean;
	review_post_comments: boolean;
	auto_pr: boolean;
	auto_merge: boolean;
	/** Automatic reproduction of triaged bug reports (Pro sandbox). Off by default. */
	repro_issues?: boolean;
	filters: RepoFilters;
	/// Master apply-mode toggle. `true` posts to GitHub; `false` is
	/// DRY-RUN (compute results visible in the dashboard, no writes).
	/// Lives on `RepoEntry`, surfaced through the same endpoint for
	/// UI symmetry. Server may include or omit it depending on version.
	apply?: boolean;
}

export async function fetchRepoFeatures(slug: string): Promise<RepoFeatures> {
	return apiGet<RepoFeatures>(`/repos/${encodeURIComponent(slug)}/features`);
}

/** Generated file of an automatic reproduction. */
export interface ReproFile {
	path: string;
	content: string;
}

/** Latest automatic reproduction of an issue (#229). */
export interface ReproRun {
	id: number;
	issue_number: number;
	outcome: 'pending' | 'confirmed' | 'not-reproduced' | 'needs-info' | 'error';
	reason: string;
	head_sha: string | null;
	default_branch: string | null;
	command: string | null;
	files: ReproFile[];
	expected_failure: string | null;
	output: string | null;
	exit_code: number | null;
	missing_info: string[];
	comment_posted: boolean;
	test_pr: number | null;
	created_at: string;
}

export async function fetchIssueRepro(
	slug: string,
	number: number
): Promise<{ enabled: boolean; run: ReproRun | null }> {
	return apiGet(`/repos/${encodeURIComponent(slug)}/issues/${number}/repro`);
}

export async function updateRepoFeatures(
	slug: string,
	patch: Partial<RepoFeatures>
): Promise<RepoFeatures> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/features`, {
		method: 'PATCH',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(patch)
	});
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/** A configured review "grand domain" (codex, bun, c#…). */
export interface ReviewDomain {
	name: string;
	description?: string | null;
	/** Human-approved. Only validated domains are applied as `domain:*` labels. */
	validated?: boolean;
	/** How many PRs/issues this domain groups (live title-corpus match, server-computed). */
	count?: number;
}
/** Per-repo review-domains config, stored in the DB (works on stateless pods). */
export interface RepoDomains {
	domains: ReviewDomain[];
	review_prompt: string | null;
	/** How many top subjects `discover` proposes (the "Top N" slider). */
	limit?: number;
}

export async function fetchRepoDomains(slug: string): Promise<RepoDomains> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/domains`);
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

export async function updateRepoDomains(
	slug: string,
	patch: { domains?: ReviewDomain[]; review_prompt?: string; limit?: number }
): Promise<RepoDomains> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/domains`, {
		method: 'PATCH',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(patch)
	});
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/**
 * Regenerate the repo's grand domains from PR/issue subject frequency and merge
 * them in as proposed. `limit` overrides (and persists) the "Top N" slider.
 */
export async function discoverRepoDomains(slug: string, limit?: number): Promise<RepoDomains> {
	const qs = limit != null ? `?limit=${encodeURIComponent(limit)}` : '';
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/domains/discover${qs}`, {
		method: 'POST',
		headers: CSRF_HEADERS
	});
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/** A standing instruction block the AI review loads when it applies —
 *  the same idea as an Anthropic Agent Skill, scoped to wshm's own
 *  triage/PR-review prompts. Stored in the DB (works on stateless pods). */
export interface Skill {
	name: string;
	description?: string | null;
	content: string;
	/** Which pipelines this applies to: any of "triage", "pr_review", "review", "diagrams". Empty = all. */
	pipelines: string[];
	enabled: boolean;
}

export async function fetchRepoSkills(slug: string): Promise<{ skills: Skill[] }> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/skills`);
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

export async function updateRepoSkills(
	slug: string,
	skills: Skill[]
): Promise<{ skills: Skill[]; warnings?: string[] }> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/skills`, {
		method: 'PATCH',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify({ skills })
	});
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/** `[pr.review_diagrams.publish]` — where the interactive page goes. */
export interface DiagramPublishSettings {
	target: 'off' | 'local' | 'github-pages' | 'wshm' | 's3' | 'gcs' | 'azure';
	prefix: string;
	public_url: string | null;
	dir: string | null;
	pages_repo: string | null;
	bucket: string | null;
	region: string | null;
	endpoint: string | null;
	container: string | null;
	account: string | null;
	retention_days: number;
	max_pages: number;
	max_diff_kb: number;
	allow_private: boolean;
}

/** `[pr.review_diagrams]` — architecture diagram of the PR analysis comment. */
export interface DiagramSettings {
	enabled: boolean;
	kinds: string[];
	text: 'short' | 'normal' | 'full';
	language: string;
	comment: 'mermaid' | 'none';
	diff_viewer: boolean;
	active_days: number;
	max_mermaid_chars: number;
	timeout_secs: number;
	max_summary_calls: number;
	publish: DiagramPublishSettings;
}

/** Per-repo storage of the diagrams (graphs in the DB, published pages). */
export interface DiagramStats {
	graphs: number;
	pages: number;
	db_bytes: number;
	page_bytes: number;
}

export interface RepoDiagramsResponse {
	stats: DiagramStats;
	/** What the next PR pass uses: DB override merged over the TOML. */
	effective: DiagramSettings;
	/** The per-repo DB override, null when the TOML applies as is. */
	override: Partial<DiagramSettings> | null;
	toml: DiagramSettings;
	/** Enterprise license feature `diagram_hosting` (publish target "wshm"). */
	hosting_available: boolean;
	/** Enterprise license feature `exports` (publish targets s3, gcs, azure).
	 *  Older daemons don't send it. */
	storage_available?: boolean;
}

export async function fetchRepoDiagrams(slug: string): Promise<RepoDiagramsResponse> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/diagrams`);
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/** Save the per-repo override (`null` drops it and falls back to the TOML). */
export async function updateRepoDiagrams(
	slug: string,
	settings: DiagramSettings | null
): Promise<RepoDiagramsResponse> {
	const res = await fetch(`/api/v1/repos/${encodeURIComponent(slug)}/diagrams`, {
		method: 'PUT',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(settings)
	});
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/** A pull request referenced by a subgroup in the PR network graph. */
export interface PrGroupPr {
	number: number;
	title: string;
	repo: string;
	/** Web URL on the repo's forge, built server-side. */
	url?: string | null;
}
/** A secondary subject inside a grand groupe. */
export interface PrSubGroup {
	name: string;
	count: number;
	prs: PrGroupPr[];
}
/** A grand groupe (top-level subject), its subgroups, and a sample of its PRs. */
export interface PrGroup {
	name: string;
	count: number;
	subgroups: PrSubGroup[];
	prs: PrGroupPr[];
}
export interface PrGroupsResponse {
	groups: PrGroup[];
	groups_limit: number;
	subs_limit: number;
}

/**
 * PR subject hierarchy for the network graph, computed server-side across ALL
 * PRs in the DB. `groups` overrides the number of grand groupes, `subs` the
 * subgroups per group.
 */
export async function fetchPrGroups(
	opts: { repo?: string | null; groups?: number; subs?: number } = {}
): Promise<PrGroupsResponse> {
	const qs = new URLSearchParams();
	if (opts.repo) qs.set('repo', opts.repo);
	if (opts.groups != null) qs.set('groups', String(opts.groups));
	if (opts.subs != null) qs.set('subs', String(opts.subs));
	const q = qs.toString();
	const res = await fetch(`/api/v1/pr-groups${q ? `?${q}` : ''}`);
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/** Same subject hierarchy as fetchPrGroups, but over ISSUE titles (open issues). */
export async function fetchIssueGroups(
	opts: { repo?: string | null; groups?: number; subs?: number } = {}
): Promise<PrGroupsResponse> {
	const qs = new URLSearchParams();
	if (opts.repo) qs.set('repo', opts.repo);
	if (opts.groups != null) qs.set('groups', String(opts.groups));
	if (opts.subs != null) qs.set('subs', String(opts.subs));
	const q = qs.toString();
	const res = await fetch(`/api/v1/issue-groups${q ? `?${q}` : ''}`);
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

/// HTTP retry policy, shared by every outbound call (poller, git
/// providers, AI, self-update). Editable from Settings -> Reliability;
/// changes apply live without a daemon restart.
export interface RetrySettings {
	enabled: boolean;
	max_attempts: number;
	initial_backoff_ms: number;
	max_backoff_ms: number;
}

export function fetchRetrySettings(): Promise<RetrySettings> {
	return apiGet<RetrySettings>('/config/retry');
}

export async function updateRetrySettings(
	patch: Partial<RetrySettings>
): Promise<RetrySettings> {
	const res = await fetch('/api/v1/config/retry', {
		method: 'PATCH',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(patch)
	});
	if (!res.ok) {
		const body = await res.json().catch(() => ({}));
		throw new Error(body.error ?? `HTTP ${res.status}`);
	}
	return res.json();
}

// ---------------------------------------------------------------- AI

export interface AiProvider {
	id: string;
	name: string;
	/** Request format; `cli` and `local` run on the server and take no key. */
	api: string;
	key_env: string[];
	/** Page where a key is created. */
	key_url: string | null;
	needs_key: boolean;
	has_key: boolean;
	/** null: only keys. Otherwise, whether a subscription is used now. */
	subscription: boolean | null;
	default_model: string | null;
	/** Names a tool without a list takes, each the newest of its kind. */
	model_aliases: string[];
	lists_models: boolean;
}

export interface AiModel {
	id: string;
	context?: number;
	deprecated?: boolean;
}

/** What a model name or a pattern stands for. */
export interface AiResolved {
	resolved: string | null;
	error: string | null;
	/** null: the provider has no list to compare with. */
	listed: boolean | null;
	/** How to follow the next versions of the model. */
	latest: { pattern: string; model: string } | null;
}

export type AiTask = 'triage' | 'analysis' | 'review' | 'fix';

export interface AiTaskStatus {
	provider: string;
	model: string;
	source: 'database' | 'toml' | 'default';
	resolved: string | null;
	warning: string | null;
	replacements: string[];
}

export interface AiChoice {
	provider?: string;
	model?: string;
	tasks?: Partial<Record<AiTask, string>>;
}

export interface AiRepo {
	repo: string;
	/** Saved from the dashboard; null: the TOML decides. */
	override: AiChoice | null;
	toml: { provider: string; model: string; tasks: Record<AiTask, string | null> };
	effective: Record<AiTask, AiTaskStatus>;
}

/** Not `apiGet`: the text of an error says what to fix, so it is kept. */
async function aiGet<T>(path: string, params: Record<string, string> = {}): Promise<T> {
	return jsonOrThrow(await fetch(`${BASE}/ai${path}?${new URLSearchParams(params)}`));
}

function aiProviderPath(id: string, action: string): string {
	return `/providers/${encodeURIComponent(id)}/${action}`;
}

/** Every repo, whatever the one selected. */
export async function fetchAiConfig(): Promise<AiRepo[]> {
	return (await aiGet<{ repos: AiRepo[] }>('/config')).repos;
}

/** Replace the choice of the selected repo, or of all; null: back to the TOML. */
export async function saveAiConfig(choice: AiChoice | null): Promise<void> {
	await jsonOrThrow(
		await apiMutate(`/ai/config?${new URLSearchParams(repoParams())}`, {
			method: 'PUT',
			headers: { 'Content-Type': 'application/json' },
			body: JSON.stringify(choice)
		})
	);
}

export async function fetchAiProviders(): Promise<AiProvider[]> {
	return (await aiGet<{ providers: AiProvider[] }>('/providers', repoParams())).providers;
}

/** `refresh`: do not take the answer kept by the daemon. */
export async function fetchAiModels(id: string, refresh: boolean): Promise<AiModel[]> {
	const params = { ...repoParams(), ...(refresh ? { refresh: 'true' } : {}) };
	return (await aiGet<{ models: AiModel[] }>(aiProviderPath(id, 'models'), params)).models;
}

export function resolveAiModel(id: string, model: string): Promise<AiResolved> {
	return aiGet(aiProviderPath(id, 'resolve'), { ...repoParams(), model });
}

/** One tiny paid call. */
export async function testAiProvider(
	id: string,
	model: string | null
): Promise<{ ok: boolean; model?: string | null; error?: string; duration_ms: number }> {
	return jsonOrThrow(
		await apiMutate(`/ai${aiProviderPath(id, 'test')}?${new URLSearchParams(repoParams())}`, {
			method: 'POST',
			headers: { 'Content-Type': 'application/json' },
			body: JSON.stringify(model ? { model } : {})
		})
	);
}

export interface Me {
	id?: number;
	email: string | null;
	username: string | null;
	role?: Role;
	auth_method: 'sso' | 'local';
}

export function fetchMe(): Promise<Me> {
	return apiGet<Me>('/auth/me');
}

export interface UserRecord {
	id: number;
	email: string;
	username: string | null;
	role: Role;
	sso_provider: string | null;
	created_at: string;
	last_login_at: string | null;
}

export interface UsersListResponse {
	users: UserRecord[];
}

export function fetchUsers(): Promise<UsersListResponse> {
	return apiGet<UsersListResponse>('/users');
}

export async function createUser(payload: {
	email: string;
	username?: string;
	password: string;
	role: Role;
}): Promise<{ id: number }> {
	return apiPost('/users', payload);
}

export async function updateUser(
	id: number,
	payload: { role?: Role; password?: string }
): Promise<{ status: string }> {
	const res = await fetch(`/api/v1/users/${id}`, {
		method: 'PATCH',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(payload)
	});
	return jsonOrThrow(res);
}

export async function deleteUser(id: number): Promise<{ status: string }> {
	return jsonOrThrow(await apiMutate(`/users/${id}`, { method: 'DELETE' }));
}

export interface LogEntry {
	id: number;
	at: string;
	level: 'ERROR' | 'WARN' | 'INFO' | 'DEBUG' | 'TRACE';
	target: string;
	message: string;
}

export interface LogsResponse {
	entries: LogEntry[];
	last_id: number | null;
}

export function fetchLogs(opts: { tail?: number; level?: string; since?: number } = {}): Promise<LogsResponse> {
	// Params go through apiGet's second argument so they get attached via
	// URLSearchParams. Putting them in the path string causes apiGet's
	// `url.pathname = ${BASE}${path}` to percent-encode the `?`, which
	// makes oauth2-proxy hand the request to the SPA fallback (returns
	// HTML and breaks JSON parsing).
	const params: Record<string, string> = {};
	if (opts.tail !== undefined) params.tail = String(opts.tail);
	if (opts.level) params.level = opts.level;
	if (opts.since !== undefined) params.since = String(opts.since);
	return apiGet<LogsResponse>('/logs', params);
}

export interface SecretRecord {
	id: number;
	scope: 'global' | 'repo';
	slug: string | null;
	key: string;
	value: string;     // always "••••••••" except after a reveal
	updated_at: string;
	updated_by: number | null;
}

export function fetchSecrets(): Promise<{ secrets: SecretRecord[] }> {
	return apiGet('/secrets');
}

export function putSecret(input: {
	scope: 'global' | 'repo';
	slug?: string;
	key: string;
	value: string;
}): Promise<{ id: number }> {
	return apiPost('/secrets', input);
}

export async function revealSecret(id: number): Promise<{ value: string }> {
	const res = await fetch(`${BASE}/secrets/${id}/reveal`, { method: 'POST', headers: CSRF_HEADERS });
	const json = await res.json();
	if (!res.ok) throw new Error(json.error ?? `HTTP ${res.status}`);
	return json;
}

export async function deleteSecret(id: number): Promise<{ status: string }> {
	const res = await fetch(`${BASE}/secrets/${id}`, { method: 'DELETE', headers: CSRF_HEADERS });
	const json = await res.json();
	if (!res.ok) throw new Error(json.error ?? `HTTP ${res.status}`);
	return json;
}

// ---------------------------------------------------------------------------
// PR Insights
// ---------------------------------------------------------------------------

/** A single open PR as returned by the PR insights endpoint. */
export interface PrInsightItem {
	repo: string;
	number: number;
	title: string;
	author: string | null;
	head_ref: string | null;
	base_ref: string | null;
	/** GitHub mergeability: true = mergeable, false = conflict, null = pending. */
	mergeable: boolean | null;
	/** What it waits for; 'unknown' = checks still running. */
	status: 'mergeable' | 'conflict' | 'failing' | 'unknown';
	/** Targets the default branch of its repo; null when not known yet. */
	to_default: boolean | null;
	ci_status: string | null;
	risk_level: string | null;
	summary: string | null;
	created_at: string;
	updated_at: string;
	url?: string | null;
}

export interface PrInsights {
	items: PrInsightItem[];
}

export function fetchPrInsights(): Promise<PrInsights> {
	return apiGet<PrInsights>('/pr-insights');
}

/** PRs open today that were created on `day` or before. */
export interface PrTrendPoint {
	day: string;
	open: number;
}

export interface PrTrend {
	points: PrTrendPoint[];
}

export function fetchPrTrend(): Promise<PrTrend> {
	return apiGet<PrTrend>('/pr-insights/trend');
}

// ---------------------------------------------------------------------------
// Issue Insights
// ---------------------------------------------------------------------------

/** A single open issue as returned by the issue insights endpoint. */
export interface IssueInsightItem {
	repo: string;
	number: number;
	title: string;
	author: string | null;
	labels: string[];
	/** Triage category (bug / feature / ...); null when not triaged. */
	category: string | null;
	/** Triage priority (high / medium / low); null when none or not triaged. */
	priority: string | null;
	/** Triage confidence 0..1; null when not triaged. */
	confidence: number | null;
	summary: string | null;
	/** True when the issue has a triage result. */
	triaged: boolean;
	created_at: string;
	updated_at: string;
	url?: string | null;
}

export interface IssueInsights {
	items: IssueInsightItem[];
}

export function fetchIssueInsights(): Promise<IssueInsights> {
	return apiGet<IssueInsights>('/issue-insights');
}

/** Issues open today that were created on `day` or before. */
export interface IssueTrendPoint {
	day: string;
	total: number;
}

export interface IssueTrend {
	points: IssueTrendPoint[];
}

export function fetchIssueTrend(): Promise<IssueTrend> {
	return apiGet<IssueTrend>('/issue-insights/trend');
}

// ---------------------------------------------------------------------------
// Inline review, conflicts, improvements
// ---------------------------------------------------------------------------

export interface ReviewComment {
	path: string;
	line: number;
	body: string;
	severity: string;
	category: string;
	suggestion: string | null;
}

export interface ReviewStats {
	errors: number;
	warnings: number;
	infos: number;
}

export interface ReviewEntry {
	repo: string;
	pr_number: number;
	title: string;
	author: string | null;
	head_ref: string | null;
	base_ref: string | null;
	summary: string;
	stats: ReviewStats;
	comments: ReviewComment[];
	posted_to_github: boolean;
	reviewed_at: string;
	ci_status: string | null;
	mergeable: boolean | null;
}

export interface ConflictPr {
	repo: string;
	number: number;
	title: string;
	author: string | null;
	base_ref: string | null;
	head_ref: string | null;
	ci_status: string | null;
	created_at: string;
	updated_at: string;
}

export interface ConflictScan {
	total: number;
	clean: number;
	conflicts: ConflictPr[];
	unknown: number;
}

export interface Suggestion {
	repo: string;
	title: string;
	body: string | null;
	category: string;
	effort: string;
	issue_number: number | null;
	priority: string | null;
	created_at: string;
}

export interface ImprovementsResult {
	suggestions: Suggestion[];
}

export function fetchReviews(): Promise<ReviewEntry[]> {
	return apiGet<ReviewEntry[]>('/reviews');
}

export function fetchConflicts(): Promise<ConflictScan> {
	return apiGet<ConflictScan>('/conflicts');
}

export function fetchImprovements(): Promise<ImprovementsResult> {
	return apiGet<ImprovementsResult>('/improvements');
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

export interface SlaMetrics {
	avg_pr_age_days: number;
	avg_issue_age_days: number;
	prs_over_7d: number;
	prs_over_30d: number;
	issues_over_7d: number;
	issues_over_30d: number;
}

export interface RepoReport {
	slug: string;
	open_issues: number;
	untriaged: number;
	open_prs: number;
	unanalyzed: number;
	conflicts: number;
	sla: SlaMetrics;
	categories: Record<string, number>;
	risks: Record<string, number>;
}

export interface ReportsResult {
	repos: RepoReport[];
}

export function fetchReports(): Promise<ReportsResult> {
	return apiGet<ReportsResult>('/reports');
}

// ---------------------------------------------------------------------------
// Auto-fix
// ---------------------------------------------------------------------------

export interface AutofixCandidate {
	repo: string;
	number: number;
	title: string;
	category: string;
	confidence: number;
	priority: string | null;
	summary: string | null;
	created_at: string;
}

export interface AutofixResult {
	candidates: AutofixCandidate[];
}

export function fetchAutofixCandidates(): Promise<AutofixResult> {
	return apiGet<AutofixResult>('/autofix/candidates');
}


// ---------------------------------------------------------------------------
// Usage dashboard
// ---------------------------------------------------------------------------

export interface UsageByKind {
	kind: string;
	total: number;
	last_24h: number;
	last_7d: number;
	last_30d: number;
}

export interface UsageByRepo {
	repo: string;
	total: number;
	last_24h: number;
	last_7d: number;
	last_30d: number;
}

export interface UsageLlmResponse {
	total: number;
	last_24h: number;
	last_7d: number;
	last_30d: number;
	by_kind: UsageByKind[];
	by_repo: UsageByRepo[];
}

export function fetchUsageLlm(): Promise<UsageLlmResponse> {
	return apiGet<UsageLlmResponse>('/usage/llm');
}

export interface UsageGithubResource {
	limit: number;
	remaining: number;
	reset: number;
	used: number;
}

export interface UsageGithubRateLimit {
	resources?: Record<string, UsageGithubResource>;
	rate?: UsageGithubResource;
	error?: string;
}

export interface UsageGithubRepo {
	repo: string;
	last_issue_sync: string | null;
	last_pull_sync: string | null;
}

export interface UsageGithubResponse {
	rate_limit: UsageGithubRateLimit;
	by_repo: UsageGithubRepo[];
}

export function fetchUsageGithub(): Promise<UsageGithubResponse> {
	return apiGet<UsageGithubResponse>('/usage/github');
}

// ── Pipelines (#234) ────────────────────────────────────────────────

/** A step as planned when the run started (the run graph). */
export interface PlannedStep {
	id: string;
	uses: string;
	needs?: string[];
	/** Ordering only (#246): runs after these whatever their outcome. */
	after?: string[];
}

export interface PipelineStepRun {
	run_id: number;
	seq: number;
	step_id: string;
	uses: string;
	/** `done`, `skipped` or `failed`. */
	status: string;
	/** Skip reason or error message. */
	reason: string | null;
	summary: string | null;
	findings: number;
	ai_calls: number;
	started_at: string;
	finished_at: string;
	duration_ms: number;
}

export interface PipelineRun {
	id: number;
	/** `issue`, `pr`, or `repo` (nightly review). */
	item_kind: string;
	item_number: number;
	template: string;
	trigger: string;
	event_id: number | null;
	head_sha: string | null;
	/** `running`, `done` or `failed`. */
	status: string;
	error: string | null;
	plan: PlannedStep[];
	ai_calls: number;
	started_at: string;
	finished_at: string | null;
	duration_ms: number | null;
	steps: PipelineStepRun[];
}

async function repoJson<T>(slug: string, path: string, init?: RequestInit): Promise<T> {
	const res = await fetch(`${BASE}/repos/${encodeURIComponent(slug)}${path}`, init);
	const body = await res.json().catch(() => ({}));
	if (!res.ok) throw new Error(body.error ?? `HTTP ${res.status}`);
	return body as T;
}

/** Runs of one issue / PR, newest first. */
export function fetchRuns(slug: string, item: number, kind: 'issue' | 'pr'): Promise<{ runs: PipelineRun[] }> {
	return repoJson(slug, `/runs?item=${item}&kind=${kind}&limit=20`);
}

/** `when = { ... }` of a step or route. */
export type PipelineCondition = Record<string, unknown>;

export interface PipelineStepDef {
	id: string;
	uses: string;
	needs?: string[];
	after?: string[];
	when?: PipelineCondition;
	on_failure?: 'abort' | 'continue';
	timeout_secs?: number;
	max_rounds?: number;
	max_ai_calls?: number;
	with?: Record<string, unknown>;
}

export interface PipelineTemplate {
	name: string;
	description?: string;
	max_ai_calls?: number;
	parallel?: boolean;
	steps: PipelineStepDef[];
}

export interface PipelineRoute {
	template: string;
	priority: number;
	when?: PipelineCondition;
}

export interface PipelinesConfig {
	pipelines: PipelineTemplate[];
	pipeline_routes: PipelineRoute[];
	pipeline_runs: { retention_days: number; max_per_item: number };
	pipeline_nightly?: Record<string, unknown>;
}

/** `GET /api/v1/repos/{slug}/pipelines`. */
export interface PipelinesSettings {
	effective: PipelinesConfig;
	override: Record<string, unknown> | null;
	toml: PipelinesConfig;
	toml_error: string | null;
	override_errors: string[];
	template_errors: string[];
	warnings: string[];
	builtin: PipelineTemplate[];
	/** Template of a run no conditional route matches. Absent before the
	 *  review-steps release: then `standard`. */
	default_template?: string;
	step_kinds: string[];
}

export function fetchPipelines(slug: string): Promise<PipelinesSettings> {
	return repoJson(slug, '/pipelines');
}

/** Set (object) or drop (`null`) the DB override. Rejected overrides
 *  throw with the server's validation message. */
export function updatePipelines(slug: string, override: Record<string, unknown> | null): Promise<PipelinesSettings> {
	return repoJson(slug, '/pipelines', {
		method: 'PUT',
		headers: { 'Content-Type': 'application/json', ...CSRF_HEADERS },
		body: JSON.stringify(override)
	});
}
