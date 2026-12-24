-- Further identity features. One-time tokens gain the kinds used by secure
-- email change, password reauthentication and phone.

alter table auth.one_time_tokens drop constraint one_time_tokens_token_type_check;
alter table auth.one_time_tokens add constraint one_time_tokens_token_type_check
  check (token_type in (
    'confirmation', 'magiclink', 'recovery', 'invite', 'email_change', 'email_change_current',
    'reauthentication', 'sms', 'phone_change'
  ));
