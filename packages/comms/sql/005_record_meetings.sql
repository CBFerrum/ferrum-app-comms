-- no-transaction
-- Comms 0.37: one open meeting for each record another app made one for (comms.record_meeting.open). The room row
-- (comms_meeting) is the room's own and already holds the same rule; this one lets the operation's record say it first.
create unique index concurrently if not exists e_record_meeting_open on e_record_meeting (tenant_id, reference_entity, reference_id) where ended_at is null;
