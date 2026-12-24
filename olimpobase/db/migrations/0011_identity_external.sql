-- External providers and phone numbers as credentials.

-- One OAuth round trip. A row is used once, and only by the browser holding
-- the cookie whose hash it stores.
create table auth.oauth_state (
  state_hash text primary key,
  provider text not null,
  cookie_hash text,
  -- Set for account linking until the browser comes to start the flow.
  ticket_hash text unique,
  link_user_id uuid references auth.users (id) on delete cascade,
  redirect_to text not null,
  scopes text not null default '',
  query_params jsonb not null default '{}',
  code_challenge text,
  code_challenge_method text,
  nonce text not null,
  pkce_verifier text not null,
  expires_at timestamptz not null,
  created_at timestamptz not null default now()
);
create index oauth_state_expires_idx on auth.oauth_state (expires_at);

-- The provider's own tokens, sealed, until a PKCE code is exchanged.
alter table auth.flow_state add column provider_tokens bytea;

alter table auth.oauth_state owner to supabase_auth_admin;
alter table auth.oauth_state enable row level security;

create unique index users_phone_key on auth.users (phone) where deleted_at is null and phone is not null;
