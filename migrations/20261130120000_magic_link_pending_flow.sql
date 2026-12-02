-- A magic link can carry a pending flow.
--
-- Why this column exists: a pairing started with "sign in by email" used to
-- lose its continuation entirely. `SendMagicLinkDto` took only an email, and
-- redemption hard-coded its destination to `/files/{id}` or `/files`, so the
-- user clicked the link, got a session, landed on their files — and the
-- NextCloud client went on polling a flow nobody would ever complete. Silent,
-- and indistinguishable from a slow client.
--
-- **Why it is stored rather than put in the link.** The flow token could have
-- ridden in the emailed URL as a query parameter, which needs no migration.
-- But then any caller could aim a redemption at a flow of their choosing: an
-- attacker who learned a victim's flow token could redeem their OWN magic
-- link against it and complete the pairing as themselves, handing the
-- victim's client a credential for the attacker's account. Associating the
-- flow at SEND time, server-side, with the row that already identifies the
-- recipient, removes that input entirely — there is nothing for a crafted URL
-- to carry.
ALTER TABLE auth.magic_link_tokens
    ADD COLUMN IF NOT EXISTS pending_flow TEXT;

COMMENT ON COLUMN auth.magic_link_tokens.pending_flow IS
    'Pending-flow token to resume after redemption (NextCloud pairing today). '
    'NULL for an ordinary sign-in link. Set at send time, never from a request '
    'parameter, so a crafted redemption cannot aim at someone else''s flow.';

-- A link has ONE destination. A resource deep-link and a pending flow are two
-- different answers to "where does this land", and a row carrying both would
-- make the redemption's choice arbitrary — so the database refuses it rather
-- than leaving the handler to pick.
ALTER TABLE auth.magic_link_tokens
    DROP CONSTRAINT IF EXISTS magic_link_tokens_one_destination;
ALTER TABLE auth.magic_link_tokens
    ADD CONSTRAINT magic_link_tokens_one_destination
    CHECK (pending_flow IS NULL OR resource_type IS NULL);
