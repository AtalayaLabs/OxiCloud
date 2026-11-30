/**
 * Fixtures shared by the My Profile section tests.
 *
 * The sections are separate routes, so each has its own spec — and each
 * needed the same 40-line session double. `vi.mock` and `vi.hoisted` have to
 * stay in the test file that uses them (they are hoisted per module), but the
 * SHAPE of the session is plain data and belongs in one place: it tracks the
 * three-layer UserDto refactor (`docs/plan/userdto-refactor.md`), where
 * production `session.user` is a derived accessor over
 * `session.me.full.user`. Three copies would drift the moment that tree
 * changes again.
 */

/** The `SelfUser` tree as the server returns it for a local admin. */
export const buildSelfMe = () => ({
	full: {
		user: {
			id: '1',
			username: 'admin',
			email: 'a@x.test',
			given_name: 'A',
			family_name: 'B',
			role: 'admin',
			is_external: false
		},
		storage_used_bytes: 100,
		storage_quota_bytes: 1000,
		has_password: true
	}
});

/**
 * The session double. `me` carries the whole tree and `user` mirrors
 * `me.full.user`, so a legacy `session.user.foo` read on a page under test
 * keeps working without reproducing the derived mechanism.
 */
export const buildSessionDouble = () => {
	const me = buildSelfMe();
	return { loaded: true, load: () => {}, me, user: me.full.user };
};
