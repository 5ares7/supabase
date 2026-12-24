-- Further identity features. One-time tokens gain the kinds used by secure
-- email change, password reauthentication and phone.

alter table auth.one_time_tokens drop constraint one_time_tokens_token_type_check;
alter table auth.one_time_tokens add constraint one_time_tokens_token_type_check
  check (token_type in (
    'confirmation', 'magiclink', 'recovery', 'invite', 'email_change', 'email_change_current',
    'reauthentication', 'sms', 'phone_change'
  ));

-- Multi factor authentication. Secrets are sealed by the server, so a copy of
-- the database alone does not yield working authenticators.
create table auth.mfa_factors (
  id uuid primary key default gen_random_uuid(),
  user_id uuid not null references auth.users (id) on delete cascade,
  friendly_name text not null default '',
  factor_type text not null check (factor_type = 'totp'),
  status text not null default 'unverified' check (status in ('unverified', 'verified')),
  secret bytea not null,
  -- Time step of the last accepted code: a code is never accepted twice.
  last_used_step bigint not null default 0,
  failed_attempts integer not null default 0,
  locked_until timestamptz,
  created_at timestamptz not null default now(),
  updated_at timestamptz not null default now()
);
create index mfa_factors_user_id_idx on auth.mfa_factors (user_id);
create unique index mfa_factors_name_idx on auth.mfa_factors (user_id, friendly_name) where friendly_name <> '';

create table auth.mfa_challenges (
  id uuid primary key default gen_random_uuid(),
  factor_id uuid not null references auth.mfa_factors (id) on delete cascade,
  created_at timestamptz not null default now(),
  expires_at timestamptz not null
);
create index mfa_challenges_factor_id_idx on auth.mfa_challenges (factor_id);

-- The factor that raised a session to aal2, so removing it lowers the session.
alter table auth.sessions add column factor_id uuid;

alter table auth.mfa_factors owner to supabase_auth_admin;
alter table auth.mfa_factors enable row level security;
alter table auth.mfa_challenges owner to supabase_auth_admin;
alter table auth.mfa_challenges enable row level security;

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
