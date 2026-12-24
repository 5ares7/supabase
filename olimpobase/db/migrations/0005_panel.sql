-- Request log and saved queries of the administration panel. The `olimpo`
-- schema is private: no API role has access to it.
create table olimpo.request_logs (
  id bigint generated always as identity primary key,
  at timestamptz not null,
  service text not null,
  method text not null,
  -- Path only. Query strings can carry tokens and personal data.
  path text not null,
  status smallint not null,
  duration_ms integer not null,
  ip inet,
  request_id text
);
create index request_logs_at on olimpo.request_logs (at desc);
create index request_logs_errors on olimpo.request_logs (at desc) where status >= 400;

create table olimpo.saved_queries (
  id bigint generated always as identity primary key,
  name text not null check (length(name) between 1 and 200),
  content text not null,
  updated_at timestamptz not null default now()
);
