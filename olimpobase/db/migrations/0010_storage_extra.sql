-- State of uploads received in pieces. These tables belong to the storage
-- service alone: API roles get no privilege on them, and permission to create
-- the object is checked against storage.objects when the upload starts and
-- again when it finishes.

create table storage.resumable_uploads (
  id uuid primary key,
  bucket_id text not null references storage.buckets (id) on delete cascade,
  name text not null,
  -- Who started it: later requests must come from the same identity.
  role text not null,
  owner_id text,
  -- Authorized by a signed upload token instead of the caller's policies.
  signed boolean not null,
  upsert boolean not null,
  length bigint not null check (length >= 0),
  content_type text not null,
  cache_control text not null,
  user_metadata jsonb not null,
  -- Echoed verbatim on HEAD, as TUS requires.
  upload_metadata text not null,
  completed_at timestamptz,
  expires_at timestamptz not null,
  created_at timestamptz not null default now()
);
create index resumable_uploads_expiry_idx on storage.resumable_uploads (expires_at);

alter table storage.resumable_uploads owner to supabase_storage_admin;
alter table storage.resumable_uploads enable row level security;
