-- no-transaction
-- Comms 0.40: what upkeep reads of the recordings due to go, built without holding writes on a table that is not new.
create index concurrently if not exists comms_recording_due on comms_recording (delete_after) where delete_after is not null;
