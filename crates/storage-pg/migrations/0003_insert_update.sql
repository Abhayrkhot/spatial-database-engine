-- The engine is the only writer and knows which rows exist, so a commit sends new rows as plain
-- INSERTs and replaced rows as UPDATEs instead of INSERT ... ON CONFLICT (cheaper per row:
-- no speculative insertion). An INSERT of an existing row fails on the primary key; updates
-- and deletes check their row counts with this function, so a commit that disagrees with the
-- stored state aborts instead of silently writing less than the engine acknowledged.
CREATE FUNCTION sdb_expect(actual bigint, expected bigint, what text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF actual <> expected THEN
        RAISE EXCEPTION 'sdb: % touched % rows, expected % (storage disagrees with the engine)', what, actual, expected;
    END IF;
END $$;
