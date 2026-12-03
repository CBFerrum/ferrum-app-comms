-- Comms 0.37: one mail_settled event for each state an outgoing mail reaches (the send job may run twice): the row is
-- written first, and only the one that wrote it tells.
create table if not exists comms_mail_settled (
  tenant_id uuid not null references tenant(id) on delete cascade,
  communication uuid not null,
  status text not null check (status in ('Sent', 'Failed', 'Withheld')),
  at timestamptz not null default now(),
  primary key (tenant_id, communication, status)
);

do $$
begin
  alter table comms_mail_settled enable row level security;
  alter table comms_mail_settled force row level security;
  if not exists (select 1 from pg_policies where tablename = 'comms_mail_settled' and policyname = 'tenant_isolation') then
    create policy tenant_isolation on comms_mail_settled using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
      with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
  end if;
end $$;
