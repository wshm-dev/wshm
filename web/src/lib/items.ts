/** An issue or a PR as the pages point at it. Two repos can hold the same
 *  number, so a number never goes without its repo when the repo is known. */
export interface ItemTarget {
	kind: 'issue' | 'pr';
	number: number;
	repo?: string | null;
	title?: string | null;
}

/** Address of the full page of an issue or PR. */
export function itemHref({ kind, number, repo }: ItemTarget): string {
	const query = repo ? `?repo=${encodeURIComponent(repo)}` : '';
	return `/${kind === 'pr' ? 'prs' : 'issues'}/${number}${query}`;
}
