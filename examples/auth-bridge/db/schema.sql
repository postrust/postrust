-- The application: a table of notes, each owned by the user who wrote it.
-- Row-level security holds on REST and GraphQL alike. metadata.json, which
-- only GraphQL reads, narrows it further by Hasura role.
--
-- :"signed_in" is the database role of a signed-in user, set by init.sql:
-- `authenticated`, or `user` behind Nhost Auth.

-- Not in PGRST_DB_SCHEMAS, so nothing here is served.
CREATE SCHEMA app;
GRANT USAGE ON SCHEMA app TO anon, :"signed_in";

-- The user's id: `sub` in all three providers' tokens, NULL without a token.
CREATE FUNCTION app.user_id() RETURNS uuid LANGUAGE sql STABLE AS $$
    SELECT (nullif(current_setting('request.jwt.claims', true), '')::json ->> 'sub')::uuid
$$;

CREATE TABLE public.notes (
    id        bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner     uuid NOT NULL DEFAULT app.user_id(),
    body      text NOT NULL,
    is_public boolean NOT NULL DEFAULT false
);
ALTER TABLE public.notes ENABLE ROW LEVEL SECURITY;

-- Signed in: your own rows, to read, write and delete. `is_public` cannot be
-- written. `owner` can, because metadata.json sets it on a GraphQL insert; the
-- policy accepts no value but the user's own id.
CREATE POLICY own_notes ON public.notes TO :"signed_in"
    USING (owner = app.user_id()) WITH CHECK (owner = app.user_id());
GRANT SELECT, DELETE, INSERT (body, owner) ON public.notes TO :"signed_in";

-- Not signed in: public rows, read only, without their owner. `is_public` is
-- granted because metadata.json filters on it.
CREATE POLICY public_notes ON public.notes FOR SELECT TO anon USING (is_public);
GRANT SELECT (id, body, is_public) ON public.notes TO anon;

-- Owned by nobody who can sign in.
INSERT INTO public.notes (owner, body, is_public) VALUES
    ('00000000-0000-0000-0000-000000000000', 'welcome', true),
    ('00000000-0000-0000-0000-000000000000', 'not for you', false);
