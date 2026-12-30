-- Live reload of the proxy's configuration, and TLS to backends.
--
-- Safe to run more than once, like the migrations before it.

-- ---------------------------------------------------------------------------
-- 1. How to verify a backend reached over TLS.
--
-- An operator's backend may name a CA file and a server name. A tenant's may
-- name only the server name: a path is a file on the proxy's own disk, and a
-- tenant who could write one could have the proxy open any file and learn from
-- the outcome whether it is there. There is deliberately no column for it on
-- proxy_domain_backends, rather than a rule somewhere saying not to use it.
--
-- Checked first rather than left to ADD COLUMN IF NOT EXISTS, which takes an
-- ACCESS EXCLUSIVE lock even with nothing to add; see
-- 20261030000001_proxy_control_plane.sql.
-- ---------------------------------------------------------------------------
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'proxy_upstream_backends'
          AND column_name = 'tls_ca_file'
    ) THEN
        ALTER TABLE proxy_upstream_backends
            ADD COLUMN tls_ca_file TEXT,
            ADD COLUMN tls_server_name VARCHAR(253),
            -- TLS settings on a cleartext backend mean somebody believes the
            -- link is encrypted when it is not.
            ADD CONSTRAINT proxy_upstream_backends_tls_scheme CHECK (
                scheme = 'https' OR num_nonnulls(tls_ca_file, tls_server_name) = 0
            );
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = current_schema()
          AND table_name = 'proxy_domain_backends'
          AND column_name = 'tls_server_name'
    ) THEN
        ALTER TABLE proxy_domain_backends
            ADD COLUMN tls_server_name VARCHAR(253),
            ADD CONSTRAINT proxy_domain_backends_tls_scheme CHECK (
                scheme = 'https' OR tls_server_name IS NULL
            );
    END IF;
END $$;

-- ---------------------------------------------------------------------------
-- 2. Every table the proxy routes by announces its changes.
--
-- The tenant tables have notified `proxy_config_change` since the first
-- migration, with nothing listening. The proxy listens now, so the tables that
-- never notified have to: the global routes, upstreams and backends, and the
-- tenants, whose status decides whether any of their domains is served.
--
-- The payload is a hint for whoever is watching the channel. The proxy reads
-- nothing from it: any notification means "read the configuration again".
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION proxy_notify_config_change()
RETURNS TRIGGER AS $$
DECLARE
    row_data JSONB;
    tenant UUID;
BEGIN
    IF TG_OP = 'DELETE' THEN
        row_data := to_jsonb(OLD);
    ELSE
        row_data := to_jsonb(NEW);
    END IF;

    IF TG_TABLE_NAME = 'proxy_tenants' THEN
        tenant := (row_data ->> 'id')::uuid;
    ELSIF row_data ? 'tenant_id' THEN
        tenant := (row_data ->> 'tenant_id')::uuid;
    ELSIF TG_TABLE_NAME = 'proxy_domain_backends' THEN
        SELECT u.tenant_id INTO tenant
        FROM proxy_domain_upstreams u
        WHERE u.id = (row_data ->> 'upstream_id')::uuid;
    END IF;

    PERFORM pg_notify('proxy_config_change', json_build_object(
        'table', TG_TABLE_NAME,
        'operation', TG_OP,
        'tenant_id', tenant
    )::text);

    -- AFTER ... FOR EACH ROW: the return value is ignored.
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

-- Replaced only where they are not already so, for the reason given above:
-- DROP TRIGGER takes the same lock.
DO $$
DECLARE
    wanted RECORD;
BEGIN
    FOR wanted IN
        SELECT * FROM (VALUES
            -- Only the columns that decide whether and where a domain is
            -- served. The issuance worker and every verification attempt
            -- update other columns of this table, and none of that is a reason
            -- to reload.
            ('proxy_domains', 'INSERT OR DELETE OR UPDATE OF domain, tenant_id, verification_status, enabled', TRUE),
            ('proxy_tenants', 'INSERT OR DELETE OR UPDATE OF status', TRUE),
            ('proxy_routes', 'INSERT OR UPDATE OR DELETE', FALSE),
            ('proxy_upstreams', 'INSERT OR UPDATE OR DELETE', FALSE),
            ('proxy_upstream_backends', 'INSERT OR UPDATE OR DELETE', FALSE)
        ) AS t (table_name, events, by_column)
    LOOP
        CONTINUE WHEN EXISTS (
            SELECT 1 FROM pg_trigger
            WHERE tgrelid = wanted.table_name::regclass
              AND tgname = wanted.table_name || '_change'
              AND (array_length(tgattr::int2[], 1) IS NOT NULL) = wanted.by_column
        );
        EXECUTE format('DROP TRIGGER IF EXISTS %I ON %I',
                       wanted.table_name || '_change', wanted.table_name);
        EXECUTE format('CREATE TRIGGER %I AFTER %s ON %I '
                       'FOR EACH ROW EXECUTE FUNCTION proxy_notify_config_change()',
                       wanted.table_name || '_change', wanted.events, wanted.table_name);
    END LOOP;
END $$;
