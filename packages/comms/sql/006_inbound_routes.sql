-- Comms 0.37: inbound routes (entity InboundRoute). One route for each of the text and chat channels (an email route is
-- unique by its address, the entity's own key). The apps' registrations in comms_mail_route were Rust handlers, which are
-- gone: each app registers its address again through comms.inbound_route.create.
-- Package SQL runs in a transaction (the kernel's pass 3), so no `concurrently` here.
create unique index if not exists inbound_route_channel on e_inbound_route (tenant_id, channel)
  -- window: safe, InboundRoute is new in this release: the sync made its table just before, with no rows
  where address is null;
drop table if exists comms_mail_route;
