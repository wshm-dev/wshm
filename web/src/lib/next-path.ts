/** Page to open after sign-in, from `?next=`. Internal paths only: anything
 *  that could lead to another site ("//host", "/\host", "https:") gives "/". */
export function nextPath(next: string | null, origin: string): string {
	if (!next?.startsWith('/')) return '/';
	try {
		const url = new URL(next, origin);
		const path = url.pathname + url.search;
		// "/.//host" is same-origin but its path reads as "//host".
		return url.origin === origin && !path.startsWith('//') && url.pathname !== '/login' ? path : '/';
	} catch {
		return '/';
	}
}
