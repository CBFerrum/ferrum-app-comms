-- Comms 0.36: people who knocked at a meeting's waiting room. A knock holds the name the guest typed (kept at most a day,
-- no address) and the digest of the secret only that guest holds; the pass is signed after a host admitted it, once.
create table if not exists comms_meeting_knock (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id uuid not null,
  room text not null,
  name text not null check (length(name) between 1 and 60),
  secret_digest text not null,
  state text not null default 'waiting' check (state in ('waiting', 'admitted', 'refused')),
  created_at timestamptz not null default now(),
  decided_by uuid,
  decided_at timestamptz,
  pass_given_at timestamptz,
  primary key (tenant_id, id)
);
create index if not exists comms_meeting_knock_room on comms_meeting_knock (tenant_id, room, state, created_at);

do $$
begin
  alter table comms_meeting_knock enable row level security;
  alter table comms_meeting_knock force row level security;
  if not exists (select 1 from pg_policies where tablename = 'comms_meeting_knock' and policyname = 'tenant_isolation') then
    create policy tenant_isolation on comms_meeting_knock using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
      with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
  end if;
end $$;
