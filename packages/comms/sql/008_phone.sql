-- Phone (design gapclose/design/S14-S15-S16.md C2.3; src/phone.rs, src/sip.rs, src/phone_media.rs).

-- A number belongs to one workspace on the whole installation: the phone server routes by number. Claimed (on conflict do
-- nothing) before the phone server is told, so a number another workspace holds is never sent. `+` and digits only.
create table if not exists comms_phone_number (
  number text primary key check (number ~ '^\+[0-9]{8,15}$'),
  tenant_id uuid not null references tenant(id) on delete cascade,
  line_id uuid not null
);

-- Dial-in PINs of meetings, per line: a PIN names one meeting on a line.
create table if not exists comms_dialin (
  tenant_id uuid not null references tenant(id) on delete cascade,
  room text not null,
  line_id uuid not null,
  pin text not null check (pin ~ '^[0-9]{9}$'),
  rule_id text,
  expires_at timestamptz not null,
  primary key (tenant_id, room),
  unique (line_id, pin)
);

-- Calls and voicemail are recorded beside meetings: where the object is, and when it goes.
alter table comms_recording
  add column if not exists kind text not null default 'meeting' check (kind in ('meeting', 'call', 'voicemail')),
  add column if not exists call_id uuid,
  add column if not exists object_key text,
  add column if not exists delete_after timestamptz,
  -- The recording as a file of the platform's, once moved out of the meeting engine's scratch bucket.
  add column if not exists file_id uuid;
create index if not exists comms_recording_due on comms_recording (delete_after) where delete_after is not null;

do $$
declare t text;
begin
  foreach t in array array['comms_phone_number', 'comms_dialin'] loop
    execute format('alter table %I enable row level security', t);
    execute format('alter table %I force row level security', t);
    if not exists (select 1 from pg_policies where tablename = t and policyname = 'tenant_isolation') then
      execute format(
        'create policy tenant_isolation on %I using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) '
        'with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))', t);
    end if;
  end loop;
end $$;
