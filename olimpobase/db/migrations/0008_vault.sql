-- Secrets encrypted at rest, with the SQL surface of Supabase Vault.
--
-- The key is NOT in the database, so it never reaches a dump: it is the file
-- `olimpo_vault.key` in the Postgres data directory, created by
-- `olimpobase migrate`. A backup is only complete with that file.

create schema olimpo_vault;
revoke all on schema olimpo_vault from public;

create function olimpo_vault.key_file() returns text
language sql immutable
as $$ select 'olimpo_vault.key'::text $$;

create function olimpo_vault.key() returns bytea
language plpgsql security definer
set search_path = ''
as $$
declare
  file text := olimpo_vault.key_file();
  content text := btrim(pg_catalog.pg_read_file(file, true), E' \n\r\t');
begin
  if content is null then
    raise object_not_in_prerequisite_state using
      message = format('the vault key file %s is missing from the Postgres data directory', file),
      hint = 'Restore it from the backup of this server. Secrets cannot be read without it.';
  end if;
  if content !~ '^[0-9a-f]{64}$' then
    raise object_not_in_prerequisite_state using
      message = format('the vault key file %s is not a 256-bit key in hexadecimal', file);
  end if;
  return decode(content, 'hex');
end
$$;
revoke execute on all functions in schema olimpo_vault from public;

create schema vault;
revoke all on schema vault from public;
grant usage on schema vault to service_role;

create table vault.secrets (
  id uuid primary key default gen_random_uuid(),
  name text unique,
  description text not null default '',
  -- Base64 of the AES-256-CBC ciphertext followed by its HMAC-SHA-256.
  secret text not null,
  -- Identifies the key that encrypted the row.
  key_id uuid not null,
  nonce bytea not null,
  created_at timestamptz not null default now(),
  updated_at timestamptz not null default now()
);

create function vault._key_id(master bytea) returns uuid
language sql immutable
set search_path = ''
as $$ select encode(substring(extensions.hmac('olimpo.vault.id'::bytea, master, 'sha256') for 16), 'hex')::uuid $$;

-- Authentication covers the row id and key id, so a ciphertext cannot be
-- moved to another row. Every field before the ciphertext has a fixed length.
create function vault._tag(id uuid, key_id uuid, nonce bytea, ciphertext bytea, master bytea) returns bytea
language sql immutable
set search_path = ''
as $$
  select extensions.hmac(uuid_send(id) || uuid_send(key_id) || nonce || ciphertext,
                         extensions.hmac('olimpo.vault.mac'::bytea, master, 'sha256'), 'sha256')
$$;

create function vault._seal(id uuid, nonce bytea, plain text) returns text
language plpgsql security definer
set search_path = ''
as $$
declare
  master bytea := olimpo_vault.key();
  ciphertext bytea := extensions.encrypt_iv(
    convert_to(plain, 'UTF8'), extensions.hmac('olimpo.vault.encrypt'::bytea, master, 'sha256'), nonce,
    'aes-cbc/pad:pkcs');
begin
  return translate(encode(ciphertext || vault._tag(id, vault._key_id(master), nonce, ciphertext, master), 'base64'),
                   E'\n', '');
end
$$;

create function vault._open(id uuid, key_id uuid, nonce bytea, secret text) returns text
language plpgsql security definer
set search_path = ''
as $$
declare
  master bytea := olimpo_vault.key();
  sealed bytea := decode(secret, 'base64');
  ciphertext bytea := substring(sealed for greatest(length(sealed) - 32, 0));
  tag bytea := substring(sealed from greatest(length(sealed) - 31, 1));
begin
  if key_id is distinct from vault._key_id(master) then
    raise data_corrupted using message = format('secret %s was encrypted with another key', id);
  end if;
  -- Comparing digests of both tags leaks nothing useful through timing.
  if extensions.digest(tag, 'sha256')
     is distinct from extensions.digest(vault._tag(id, key_id, nonce, ciphertext, master), 'sha256') then
    raise data_corrupted using message = format('secret %s failed authentication: it was altered', id);
  end if;
  return convert_from(extensions.decrypt_iv(
    ciphertext, extensions.hmac('olimpo.vault.encrypt'::bytea, master, 'sha256'), nonce, 'aes-cbc/pad:pkcs'), 'UTF8');
end
$$;

create function vault.create_secret(new_secret text, new_name text default null, new_description text default '')
returns uuid
language plpgsql security definer
set search_path = ''
as $$
declare
  new_id uuid := gen_random_uuid();
  new_nonce bytea := extensions.gen_random_bytes(16);
begin
  if new_secret is null then
    raise null_value_not_allowed using message = 'the secret cannot be null';
  end if;
  insert into vault.secrets (id, name, description, secret, key_id, nonce)
  values (new_id, new_name, coalesce(new_description, ''), vault._seal(new_id, new_nonce, new_secret),
          vault._key_id(olimpo_vault.key()), new_nonce);
  return new_id;
end
$$;

-- A null argument leaves that value as it is.
create function vault.update_secret(
  secret_id uuid, new_secret text default null, new_name text default null, new_description text default null
) returns void
language plpgsql security definer
set search_path = ''
as $$
declare
  new_nonce bytea := extensions.gen_random_bytes(16);
begin
  update vault.secrets s
     set name = coalesce(new_name, s.name),
         description = coalesce(new_description, s.description),
         secret = case when new_secret is null then s.secret else vault._seal(s.id, new_nonce, new_secret) end,
         key_id = case when new_secret is null then s.key_id else vault._key_id(olimpo_vault.key()) end,
         nonce = case when new_secret is null then s.nonce else new_nonce end,
         updated_at = now()
   where s.id = secret_id;
  if not found then
    raise no_data_found using message = format('could not find a secret with id %s', secret_id);
  end if;
end
$$;

create view vault.decrypted_secrets as
  select id, name, description, secret, vault._open(id, key_id, nonce, secret) as decrypted_secret,
         key_id, nonce, created_at, updated_at
    from vault.secrets;

revoke execute on all functions in schema vault from public;
grant execute on function vault.create_secret(text, text, text), vault.update_secret(uuid, text, text, text),
  vault._open(uuid, uuid, bytea, text) to service_role;
grant select, delete on vault.secrets to service_role;
grant select on vault.decrypted_secrets to service_role;
