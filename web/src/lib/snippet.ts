/**
 * A search snippet is plain text in which the backend wraps the matched
 * words in `<mark>`…`</mark>`. It is not HTML: the rest is raw issue, PR or
 * comment text written by anyone, so it must never go through `{@html}`.
 * Split it here and render each part as a text node.
 */
export interface SnippetPart {
	text: string;
	mark: boolean;
}

export function snippetParts(snippet: string): SnippetPart[] {
	const parts: SnippetPart[] = [];
	let mark = false;
	for (const piece of snippet.split(/(<mark>|<\/mark>)/)) {
		if (piece === '<mark>') mark = true;
		else if (piece === '</mark>') mark = false;
		else if (piece) parts.push({ text: piece, mark });
	}
	return parts;
}

/** The snippet without its match markers (for client-side filtering). */
export function snippetText(snippet: string): string {
	return snippetParts(snippet)
		.map((p) => p.text)
		.join('');
}
