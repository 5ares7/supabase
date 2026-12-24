-- Private channels: a user owns the topics `room:<user id>` and may only
-- listen on `announcements`.
create policy rooms_read on realtime.messages for select to authenticated
  using (realtime.topic() = 'room:' || auth.uid() or realtime.topic() = 'announcements');
create policy rooms_write on realtime.messages for insert to authenticated
  with check (realtime.topic() = 'room:' || auth.uid());

-- Everyone signed in hears `mixed`; presence needs an extra claim.
create policy mixed_read on realtime.messages for select to authenticated
  using (realtime.topic() = 'mixed' and (extension = 'broadcast' or auth.jwt() ->> 'presence' = 'yes'));

create table public.toggled (id int primary key);
grant select on public.toggled to authenticated;

-- Row Level Security on a replicated table.
create table public.todos (
  id int primary key,
  owner uuid not null,
  title text not null,
  done boolean not null default false,
  meta jsonb
);
alter table public.todos enable row level security;
create policy todos_owner on public.todos for select to authenticated using (owner = auth.uid());
grant select on public.todos to authenticated;

-- Column privileges, no Row Level Security.
create table public.people (id int primary key, name text not null, salary numeric not null, raw json);
grant select (id, name) on public.people to authenticated;

create table public.plain (id int primary key, body text);
grant select on public.plain to anon;

alter publication supabase_realtime add table public.todos, public.people, public.plain, public.toggled;
