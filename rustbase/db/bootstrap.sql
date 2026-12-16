-- Rustbase database bootstrap. Idempotent: safe to run on every deploy.
-- Run as a superuser (or the database owner) before starting the server:
--   psql "$RB_ADMIN_DATABASE_URL" -v ON_ERROR_STOP=1 -f db/bootstrap.sql
--
-- Role model
--   authenticator  LOGIN role used by the server's connection pool. It has no
--                  privileges of its own (NOINHERIT); per request it switches
--                  to one of the three API roles below.
--   anon           requests carrying the public (anon) key.
--   authenticated  requests carrying a signed-in user's token.
--   service_role   trusted backend requests. Bypasses Row Level Security.
--
-- The authenticator password is NOT set here. Set it from your secret store:
--   alter role authenticator password '<from secret store>';

do $$
begin
  if not exists (select 1 from pg_roles where rolname = 'anon') then
    create role anon nologin noinherit;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'authenticated') then
    create role authenticated nologin noinherit;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'service_role') then
    create role service_role nologin noinherit bypassrls;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'authenticator') then
    create role authenticator login noinherit;
  end if;
end
$$;

grant anon, authenticated, service_role to authenticator;

-- Nobody but the owner may create objects in public.
revoke create on schema public from public;
grant usage on schema public to anon, authenticated, service_role;

-- Helpers for Row Level Security policies.
create schema if not exists auth;
grant usage on schema auth to anon, authenticated, service_role;

create or replace function auth.jwt() returns jsonb
language sql stable
as $$
  select coalesce(nullif(current_setting('request.jwt.claims', true), ''), '{}')::jsonb
$$;

create or replace function auth.uid() returns uuid
language sql stable
as $$
  select case
    when auth.jwt() ->> 'sub' ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
    then (auth.jwt() ->> 'sub')::uuid
  end
$$;

create or replace function auth.role() returns text
language sql stable
as $$
  select auth.jwt() ->> 'role'
$$;

grant execute on function auth.jwt(), auth.uid(), auth.role() to anon, authenticated, service_role;
