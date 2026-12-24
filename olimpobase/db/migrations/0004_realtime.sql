-- Realtime and schema change notifications. Applied by `olimpobase migrate`
-- as a superuser.

-- Tell the server to reload its schema cache after DDL. The function only
-- calls pg_notify, so it runs with the privileges of whoever ran the DDL.
create or replace function olimpo.notify_schema_reload() returns event_trigger
language plpgsql
set search_path = pg_catalog
as $$
begin
  -- Temporary objects are private to their session and never exposed.
  if tg_event = 'ddl_command_end'
     and not exists (select 1 from pg_event_trigger_ddl_commands() c
                      where c.schema_name is distinct from 'pg_temp') then
    return;
  end if;
  if tg_event = 'sql_drop'
     and not exists (select 1 from pg_event_trigger_dropped_objects() o where not o.is_temporary) then
    return;
  end if;
  perform pg_notify('olimpo', 'reload schema');
end
$$;

create event trigger olimpo_schema_reload_ddl on ddl_command_end
  execute function olimpo.notify_schema_reload();
create event trigger olimpo_schema_reload_drop on sql_drop
  execute function olimpo.notify_schema_reload();

create schema if not exists realtime;
grant usage on schema realtime to anon, authenticated, service_role, supabase_realtime_admin;

-- Messages of private channels. Row Level Security policies written by the
-- application decide who may receive (SELECT) and send (INSERT) on a topic.
create table realtime.messages (
  id uuid primary key default gen_random_uuid(),
  topic text not null,
  extension text not null,
  event text,
  payload jsonb,
  private boolean not null default false,
  inserted_at timestamptz not null default now(),
  updated_at timestamptz not null default now()
);
create index messages_inserted_at on realtime.messages (inserted_at);
alter table realtime.messages enable row level security;
alter table realtime.messages owner to supabase_realtime_admin;
grant select, insert on realtime.messages to anon, authenticated, service_role;

-- The topic being authorized or written, for use in policies.
create or replace function realtime.topic() returns text
language sql stable
as $$
  select nullif(current_setting('realtime.topic', true), '')
$$;

-- Broadcast from SQL. The message is stored and the server is told its id when
-- the transaction commits, so the size is not bound by the 8000 byte NOTIFY
-- payload; it is limited to 256 KiB to match WebSocket messages. Runs as the
-- caller: Row Level Security applies to the insert.
create or replace function realtime.send(payload jsonb, event text, topic text, private boolean default true)
returns void
language plpgsql
set search_path = pg_catalog
as $$
declare
  message_id uuid := gen_random_uuid();
begin
  if octet_length(send.payload::text) > 262144 then
    raise exception 'realtime payload exceeds 262144 bytes' using errcode = '54000';
  end if;
  perform set_config('realtime.topic', send.topic, true);
  insert into realtime.messages (id, topic, extension, event, payload, private)
  values (message_id, send.topic, 'broadcast', send.event, send.payload, send.private);
  perform pg_notify('olimpo_realtime', message_id::text);
end
$$;
grant execute on function realtime.topic(), realtime.send(jsonb, text, text, boolean)
  to anon, authenticated, service_role, supabase_realtime_admin;

-- Table changes are streamed for the tables added to this publication:
--   alter publication supabase_realtime add table public.my_table;
do $$
begin
  if not exists (select 1 from pg_publication where pubname = 'supabase_realtime') then
    create publication supabase_realtime;
  end if;
end
$$;

-- Logical decoding needs REPLICATION. Instead of granting that attribute, the
-- server gets exactly these three operations, on its own temporary slots.
create or replace function realtime.create_slot(slot_name text) returns void
language plpgsql security definer
set search_path = pg_catalog
as $$
begin
  if slot_name !~ '^olimpo_rt_[0-9a-f]{1,32}$' then
    raise exception 'invalid slot name' using errcode = '22023';
  end if;
  perform pg_create_logical_replication_slot(slot_name::name, 'pgoutput', true);
end
$$;

create or replace function realtime.read_changes(slot_name text, max_changes int) returns table (data bytea)
language plpgsql security definer
set search_path = pg_catalog
as $$
begin
  if slot_name !~ '^olimpo_rt_[0-9a-f]{1,32}$' then
    raise exception 'invalid slot name' using errcode = '22023';
  end if;
  return query
    select c.data from pg_logical_slot_get_binary_changes(
      slot_name::name, null, max_changes,
      'proto_version', '1', 'publication_names', 'supabase_realtime') c;
end
$$;

create or replace function realtime.drop_slot(slot_name text) returns void
language plpgsql security definer
set search_path = pg_catalog
as $$
begin
  if slot_name !~ '^olimpo_rt_[0-9a-f]{1,32}$' then
    raise exception 'invalid slot name' using errcode = '22023';
  end if;
  perform pg_drop_replication_slot(slot_name::name);
end
$$;

revoke all on function realtime.create_slot(text), realtime.read_changes(text, int), realtime.drop_slot(text)
  from public;
grant execute on function realtime.create_slot(text), realtime.read_changes(text, int), realtime.drop_slot(text)
  to supabase_realtime_admin;
