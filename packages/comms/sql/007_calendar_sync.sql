-- Comms 0.38: outside calendars kept in step through their owner's own sign-in (src/sync.rs).
-- What each synced outside calendar and Ferrum agreed on, event by event. content_hash is the content both sides last
-- agreed on: a side whose content hashes differently has changed. An occurrence of a Ferrum series is written out as
-- its own event; '-infinity' stands for a single event.
create table if not exists comms_calendar_link (
  tenant_id uuid not null references tenant(id) on delete cascade,
  calendar_id uuid not null,
  remote_id text not null,
  event_id uuid,
  occurrence timestamptz not null default '-infinity',
  origin text not null check (origin in ('here', 'there')),
  content_hash text not null,
  etag text,
  gone_there boolean not null default false,
  updated_at timestamptz not null default now(),
  primary key (tenant_id, calendar_id, remote_id),
  foreign key (tenant_id, calendar_id) references e_calendar (tenant_id, id) on delete cascade
);
create unique index if not exists comms_calendar_link_event on comms_calendar_link (tenant_id, calendar_id, event_id, occurrence) where event_id is not null;
-- Where each synced calendar's changes were read up to (an opaque cursor the description gives), and the window read.
create table if not exists comms_calendar_cursor (
  tenant_id uuid not null references tenant(id) on delete cascade,
  calendar_id uuid not null,
  cursor text,
  window_from timestamptz not null,
  window_to timestamptz not null,
  primary key (tenant_id, calendar_id),
  foreign key (tenant_id, calendar_id) references e_calendar (tenant_id, id) on delete cascade
);
-- Subscriptions kept their meaning: they never made anyone busy.
update e_calendar set counts_busy = not coalesce(is_subscription, false);

do $$
declare t text;
begin
  foreach t in array array['comms_calendar_link', 'comms_calendar_cursor'] loop
    execute format('alter table %I enable row level security', t);
    execute format('alter table %I force row level security', t);
    if not exists (select 1 from pg_policies where tablename = t and policyname = 'tenant_isolation') then
      execute format(
        'create policy tenant_isolation on %I using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) '
        'with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))', t);
    end if;
  end loop;
end $$;
