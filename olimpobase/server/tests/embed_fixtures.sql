create table public.authors (
  id int primary key,
  owner uuid,
  name text not null,
  meta jsonb
);
create table public.profiles (
  author_id int primary key references public.authors (id),
  bio text
);
create table public.books (
  id int primary key,
  author_id int references public.authors (id),
  editor_id int references public.authors (id),
  title text not null,
  tags text[] not null default '{}',
  span int4range,
  info jsonb
);
create table public.chapters (
  id int primary key,
  book_id int not null references public.books (id),
  title text not null
);
create table public.genres (id int primary key, name text not null);
create table public.book_genres (
  book_id int not null references public.books (id),
  genre_id int not null references public.genres (id),
  primary key (book_id, genre_id)
);
create table public.comments (
  id int primary key,
  parent_id int references public.comments (id),
  body text not null
);
create table public.secrets (
  id int primary key,
  owner uuid not null,
  author_id int not null references public.authors (id),
  secret text not null
);
create table public.lonely (id int primary key);
create table public.notes (id int primary key, title text not null, tags text[] not null default '{}');

alter table public.secrets enable row level security;
create policy secrets_owner on public.secrets for all to authenticated
  using (owner = auth.uid()) with check (owner = auth.uid());

grant select on all tables in schema public to anon, authenticated;
grant insert, update, delete on all tables in schema public to authenticated, service_role;

insert into public.authors values
  (1, '00000000-0000-4000-8000-00000000000a', 'Ana', '{"city": {"name": "Lima"}, "langs": ["es", "en"]}'),
  (2, '00000000-0000-4000-8000-00000000000b', 'Bo', null),
  (3, null, 'Cy', '{}');
insert into public.profiles values (1, 'writes'), (2, 'edits');
insert into public.books values
  (10, 1, 2, 'Alpha', '{sci,fi}', '[1,5)', '{"pages": 100}'),
  (11, 1, null, 'Beta', '{poetry}', '[10,20)', '{"pages": 30}'),
  (12, 2, 1, 'Gamma (draft), "v2"', '{}', null, null);
insert into public.chapters values (100, 10, 'one'), (101, 10, 'two'), (102, 11, 'solo');
insert into public.genres values (1, 'drama'), (2, 'humor');
insert into public.book_genres values (10, 1), (10, 2), (11, 2);
insert into public.comments values (1, null, 'root'), (2, 1, 'child'), (3, 1, 'child2');
insert into public.secrets values
  (1, '00000000-0000-4000-8000-00000000000a', 1, 'a-secret'),
  (2, '00000000-0000-4000-8000-00000000000b', 1, 'b-secret');
