-- Feature ids compare byte-wise. The database's default collation (en_US.utf8 in the official
-- images) runs locale-aware comparisons on every primary-key probe; for opaque identifiers that
-- is pure overhead (measured: 1M inserts 6.5 s -> 4.2 s, 200K upserts 2.9 s -> 1.5 s).
ALTER TABLE sdb_features ALTER COLUMN id TYPE text COLLATE "C";

-- Group commits run on several connections in parallel. Each connection ("shard") records the
-- highest version it committed per collection in its own row, so parallel transactions never
-- wait on each other; the effective counter is the maximum over this table and
-- sdb_collections.last_version.
CREATE TABLE sdb_versions (
    collection_id integer NOT NULL,
    shard         integer NOT NULL,
    last_version  bigint  NOT NULL,
    PRIMARY KEY (collection_id, shard)
);

-- Fencing token. An engine that takes ownership increments the epoch; every write transaction
-- first checks that the epoch is still its own, holding the row in share mode until commit. A
-- previous owner that lost its writer connection (and with it the advisory lock) but still has
-- a commit in flight on another connection either finishes before the new owner's increment or
-- fails the check afterwards; it can never write once the new owner has started.
CREATE TABLE sdb_owner (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    epoch     bigint  NOT NULL
);
INSERT INTO sdb_owner VALUES (true, 0);

CREATE FUNCTION sdb_fence(expected bigint) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM sdb_owner WHERE epoch = expected FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'sdb: fenced off, another engine owns this database';
    END IF;
END $$;
