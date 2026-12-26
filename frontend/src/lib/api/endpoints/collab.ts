/** Text of a collaborative session that never reached its file. */
import { apiErrorFromResponse, apiFetch } from '$lib/api/client';

export interface UnsavedText {
	hash: string;
	text: string;
}

/** The oldest one waiting for this file, or `null`. Needs write access. */
export async function getUnsavedText(fileId: string): Promise<UnsavedText | null> {
	const res = await apiFetch(`/api/files/${fileId}/unsaved-text`);
	if (!res.ok) throw await apiErrorFromResponse(res);
	return res.status === 204 ? null : ((await res.json()) as UnsavedText);
}

/** Only after exactly this text has been stored: the server drops it. */
export async function confirmUnsavedText(fileId: string, hash: string): Promise<void> {
	const query = new URLSearchParams({ hash });
	const res = await apiFetch(`/api/files/${fileId}/unsaved-text?${query}`, { method: 'DELETE' });
	if (!res.ok) throw await apiErrorFromResponse(res);
}
