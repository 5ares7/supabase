-- Core roles, schemas and helpers. Applied by `olimpobase migrate` as a
-- superuser. Roles are cluster-wide, so every role statement is idempotent.
--
-- Role model
--   authenticator  LOGIN role used by the server's connection pool. It has no
--                  privileges of its own (NOINHERIT); per request it switches
--                  to one of the three API roles below.
--   anon           requests carrying the public (anon) key.
--   authenticated  requests carrying a signed-in user's token.
--   service_role   trusted backend requests. Bypasses Row Level Security.
--   supabase_*_admin  owners of the internal schemas. Only the server's own
--                  code switches to them; a token can never select them. Names
--                  match the upstream project so its dumps restore cleanly.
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
  if not exists (select 1 from pg_roles where rolname = 'supabase_auth_admin') then
    create role supabase_auth_admin nologin noinherit;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'supabase_storage_admin') then
    create role supabase_storage_admin nologin noinherit;
  end if;
  if not exists (select 1 from pg_roles where rolname = 'supabase_realtime_admin') then
    create role supabase_realtime_admin nologin noinherit;
  end if;
end
$$;

grant anon, authenticated, service_role to authenticator;
grant supabase_auth_admin, supabase_storage_admin, supabase_realtime_admin to authenticator;

-- Nobody but the owner may create objects in public.
revoke create on schema public from public;
grant usage on schema public to anon, authenticated, service_role;

-- service_role reaches every table created later by the migrating superuser.
-- anon and authenticated do not: exposing a table is an explicit GRANT.
alter default privileges in schema public grant all on tables to service_role;
alter default privileges in schema public grant all on sequences to service_role;
alter default privileges in schema public grant execute on functions to service_role;

create schema if not exists extensions;
grant usage on schema extensions to anon, authenticated, service_role;
create extension if not exists pgcrypto with schema extensions;
create extension if not exists "uuid-ossp" with schema extensions;
do $$
begin
  execute format('alter database %I set search_path = "$user", public, extensions', current_database());
end
$$;

-- Helpers for Row Level Security policies.
create schema if not exists auth authorization supabase_auth_admin;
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
