-- Server-side functions written in TypeScript. Private to the server.
create table olimpo.functions (
  slug text primary key check (slug ~ '^[a-z][a-z0-9_-]{0,62}$'),
  source text not null,
  -- Require a valid key or session before running the function.
  verify_jwt boolean not null default true,
  version integer not null default 1,
  updated_at timestamptz not null default now()
);

create table olimpo.function_secrets (
  name text primary key check (name ~ '^[A-Z][A-Z0-9_]{0,99}$'),
  -- AES-256-GCM: nonce followed by the ciphertext. The key never reaches the
  -- database.
  sealed bytea not null,
  updated_at timestamptz not null default now()
);

create table olimpo.function_logs (
  id bigint generated always as identity primary key,
  slug text not null references olimpo.functions on delete cascade,
  at timestamptz not null default now(),
  level text not null check (level in ('info', 'error')),
  message text not null
);
create index function_logs_slug on olimpo.function_logs (slug, id desc);
create index function_logs_at on olimpo.function_logs (at);
