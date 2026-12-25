import { describe, it, expect, vi, beforeEach } from 'vitest';

// `apiFetch` is stubbed, but `ApiError` is kept REAL — the assertions below
// are about the error object the module constructs, so mocking it would test
// the mock.
vi.mock('$lib/api/client', async (importOriginal) => ({
	...(await importOriginal<typeof import('$lib/api/client')>()),
	apiFetch: vi.fn()
}));
vi.mock('$lib/api/csrf', () => ({ getCsrfHeaders: () => ({}) }));

import { apiFetch } from '$lib/api/client';
import { copyFiles, copyFolders, copyItems } from './batch';

const fetchMock = apiFetch as unknown as ReturnType<typeof vi.fn>;

describe('batch copy', () => {
	beforeEach(() => {
		vi.clearAllMocks();
		fetchMock.mockResolvedValue({ ok: true, status: 200, json: async () => ({}) });
	});

	it('short-circuits on empty input', async () => {
		await copyFiles([], null);
		await copyFolders([], 'x');
		expect(fetchMock).not.toHaveBeenCalled();
	});

	it('posts copy requests for files and folders', async () => {
		await copyFiles(['a'], 't');
		await copyFolders(['b'], null);
		expect(fetchMock).toHaveBeenCalledTimes(2);
		expect(fetchMock).toHaveBeenCalledWith(
			'/api/batch/files/copy',
			expect.objectContaining({ method: 'POST' })
		);
	});

	it('throws the server error/message on failure', async () => {
		fetchMock.mockResolvedValue({ ok: false, status: 400, json: async () => ({ error: 'bad' }) });
		await expect(copyFiles(['a'], 't')).rejects.toThrow('bad');
		fetchMock.mockResolvedValue({ ok: false, status: 500, json: async () => ({}) });
		await expect(copyFolders(['b'], 't')).rejects.toThrow(/500/);
	});

	// A failed batch answers in its own shape — `{ successful, failed[], stats }`
	// — not the `{ error }` the rest of the API uses. Reading only `error`
	// always missed, so every batch failure read as "…/copy failed: 400"
	// regardless of cause. The `error_type` must survive onto the thrown
	// `ApiError`: that is what `errorMessage` keys the user-facing sentence on.
	it('carries the first failure and its error_type off a batch response', async () => {
		fetchMock.mockResolvedValue({
			ok: false,
			status: 507,
			statusText: 'Insufficient Storage',
			json: async () => ({
				successful: [],
				stats: { total: 1, successful: 0, failed: 1 },
				failed: [
					{
						id: 'a91ac3a7',
						error: 'Quota Exceeded: Drive quota exceeded: 419764746 + 207929028 > 536870912 bytes',
						error_type: 'QuotaExceeded'
					}
				]
			})
		});
		await expect(copyFiles(['a91ac3a7'], 't')).rejects.toMatchObject({
			name: 'ApiError',
			status: 507,
			errorType: 'QuotaExceeded'
		});
	});

	// #100: a partial failure answers 206, which `res.ok` accepts, so copying
	// five items with one refused was reported as "Copied".
	it('rejects a partially failed batch (206)', async () => {
		fetchMock.mockResolvedValue({
			ok: true,
			status: 206,
			statusText: 'Partial Content',
			json: async () => ({
				successful: [{ id: 'a' }],
				stats: { total: 2, successful: 1, failed: 1 },
				failed: [{ id: 'b', error: 'denied', error_type: 'AccessDenied' }]
			})
		});
		await expect(copyFiles(['a', 'b'], 't')).rejects.toMatchObject({
			status: 206,
			errorType: 'AccessDenied'
		});
	});
});

// #100: a retry after a partial failure must not copy the finished items again.
describe('copyItems', () => {
	const items = [
		{ id: 'f', kind: 'file' as const },
		{ id: 'd', kind: 'folder' as const }
	];
	const answer = (status: number) => ({
		ok: status < 400,
		status,
		statusText: '',
		json: async () => ({ failed: [{ id: 'x', error: 'denied', error_type: 'AccessDenied' }] })
	});

	it.each([
		{ files: 200, folders: 201, failed: false, copied: true },
		{ files: 403, folders: 201, failed: true, copied: true },
		{ files: 403, folders: 206, failed: true, copied: true },
		{ files: 403, folders: 403, failed: true, copied: false }
	])('files $files, folders $folders', async ({ files, folders, failed, copied }) => {
		fetchMock.mockImplementation(async (url: string) =>
			answer(url.includes('/files/') ? files : folders)
		);
		const result = await copyItems(items, 't');
		expect(result.copied).toBe(copied);
		expect(result.error !== null).toBe(failed);
	});

	it('does not count the kind that was not asked for', async () => {
		fetchMock.mockResolvedValue(answer(403));
		expect((await copyItems([items[0]], 't')).copied).toBe(false);
	});
});
