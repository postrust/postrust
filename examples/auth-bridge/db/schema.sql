-- The application: a table of notes, each owned by the user who wrote it.
-- Row-level security holds on REST and GraphQL alike. metadata.json, which
-- only GraphQL reads, narrows it further by Hasura role.

-- Not in PGRST_DB_SCHEMAS, so nothing here is served.
CREATE SCHEMA app;
GRANT USAGE ON SCHEMA app TO anon, authenticated, nhost_request;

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

-- Grants are on the whole table, not on columns: GraphQL reads `SELECT *` and
-- offers no insert for a table whose INSERT is granted by column only.

-- Signed in: your own rows, to read, write and delete.
CREATE POLICY own_notes ON public.notes TO authenticated
    USING (owner = app.user_id()) WITH CHECK (owner = app.user_id());
GRANT SELECT, INSERT, DELETE ON public.notes TO authenticated;

-- Not signed in: public rows, read only.
CREATE POLICY public_notes ON public.notes FOR SELECT TO anon USING (is_public);
GRANT SELECT ON public.notes TO anon;

-- Owned by nobody who can sign in.
INSERT INTO public.notes (owner, body, is_public) VALUES
    ('00000000-0000-0000-0000-000000000000', 'welcome', true),
    ('00000000-0000-0000-0000-000000000000', 'not for you', false);
