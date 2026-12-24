create table public.items (
  id int primary key,
  owner uuid,
  name text not null
);
create table public.tags (id int primary key, item_id int not null references public.items (id), label text not null);
alter table public.items enable row level security;
create policy items_owner on public.items for select to authenticated using (owner = auth.uid());
grant select on public.items, public.tags to anon, authenticated;
insert into public.items values
  (1, '00000000-0000-4000-8000-00000000000a', 'a-one'),
  (2, '00000000-0000-4000-8000-00000000000b', 'b-one'),
  (3, '00000000-0000-4000-8000-00000000000a', 'a-two');
insert into public.tags values (10, 1, 'red'), (11, 2, 'blue');

create function public.add(a int, b int default 10) returns int language sql immutable as 'select a + b';
create function public.greet(name text) returns text language sql stable as $$ select 'hola ' || name $$;
create function public.greet(name text, excited boolean) returns text language sql stable
  as $$ select 'hola ' || name || case when excited then '!' else '' end $$;
create function public.total(variadic nums int[]) returns int language sql immutable
  as 'select coalesce(sum(n), 0)::int from unnest(nums) n';
create function public.numbers(upto int) returns setof int language sql immutable
  as 'select generate_series(1, upto)';
create function public.my_items() returns setof public.items language sql stable
  as 'select * from public.items';
create function public.one_item(item_id int) returns public.items language sql stable
  as 'select * from public.items where id = item_id';
create function public.pairs() returns table (k text, v int) language sql immutable
  as $$ values ('a', 1), ('b', 2) $$;
create function public.split(input text, out head text, out tail text) language sql immutable
  as $$ select left(input, 1), substr(input, 2) $$;
create function public.echo(doc jsonb) returns jsonb language sql immutable as 'select doc';
create function public.whole(jsonb) returns jsonb language sql immutable as 'select $1';
create function public.noop() returns void language sql as 'select';
create sequence public.hits;
create function public.hit() returns bigint language sql volatile as $$ select nextval('public.hits') $$;
grant usage on sequence public.hits to anon;
create function public.sneaky_write() returns void language sql stable as 'select';
create function public.restricted() returns int language sql as 'select 1';
revoke execute on function public.restricted() from public, anon;
grant execute on function public.restricted() to authenticated;
create function public.teapot() returns void language plpgsql as $$
begin
  raise exception 'short and stout' using errcode = 'PT418', detail = 'pot', hint = 'try coffee';
end $$;
create function public.ambiguous(x int) returns int language sql as 'select x';
create function public.ambiguous(x text) returns text language sql as 'select x';
