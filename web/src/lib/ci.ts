export type CiState = 'passed' | 'failed' | 'running' | 'unknown';

/** CI state of a pull request, from the `ci_status` the daemon stores. */
export function ciState(status: string | null | undefined): CiState {
	switch (status) {
		case 'success':
			return 'passed';
		case 'failure':
		case 'error':
			return 'failed';
		case 'pending':
			return 'running';
		default:
			return 'unknown';
	}
}
