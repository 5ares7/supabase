-- Test fixtures: one private table protected by RLS, one public table.
drop table if exists public.todos cascade;
drop table if exists public.notes cascade;

create table public.todos (
  id bigint generated always as identity primary key,
  owner uuid not null default auth.uid(),
  title text not null check (length(title) between 1 and 200),
  done boolean not null default false,
  priority int not null default 0,
  created_at timestamptz not null default now()
);
alter table public.todos enable row level security;
create policy todos_owner on public.todos
  for all to authenticated
  using (owner = auth.uid())
  with check (owner = auth.uid());
grant select, insert, update, delete on public.todos to authenticated, service_role;

create table public.notes (
  id bigint generated always as identity primary key,
  slug text not null unique,
  body text
);
grant select on public.notes to anon, authenticated;
grant select, insert, update, delete on public.notes to service_role;
insert into public.notes (slug, body) values ('welcome', 'hello'), ('second', 'world');
