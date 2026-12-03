-- no-transaction
-- Comms 0.37: inbound routes (entity InboundRoute). One route for each of the text and chat channels (an email route is
-- unique by its address, the entity's own key). The apps' registrations in comms_mail_route were Rust handlers, which are
-- gone: each app registers its address again through comms.inbound_route.create.
create unique index concurrently if not exists inbound_route_channel on e_inbound_route (tenant_id, channel) where address is null;
drop table if exists comms_mail_route;
