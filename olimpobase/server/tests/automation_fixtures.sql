create table public.cron_log (id bigint generated always as identity primary key, who text not null, note text);
grant insert, select on public.cron_log to service_role;

create table public.orders (id integer primary key, total integer not null);
alter table public.orders enable row level security;
create policy anyone on public.orders for all to authenticated using (true) with check (true);
grant select, insert, update, delete on public.orders to authenticated;
