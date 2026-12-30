-- DNS records this service has made, for handles with dots in them.
--
-- A row means "a record for this name, made here, exists or may exist". It is
-- written before Cloudflare is asked and removed after the record is gone, so
-- a crash in between can be put right. `record_id` is empty until known.
CREATE TABLE IF NOT EXISTS dns_records (
    name      TEXT PRIMARY KEY,
    did       TEXT NOT NULL,
    record_id TEXT
);
