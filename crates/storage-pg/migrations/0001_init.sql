-- Collections and their features. Features are list-partitioned by collection: dropping a
-- collection drops its partition (instant), and recovery streams each partition on its own.
CREATE TABLE sdb_collections (
    id           integer     PRIMARY KEY,
    name         text        NOT NULL UNIQUE,
    -- [min_x, min_y, max_x, max_y]; every coordinate must fall inside it when set.
    extent       float8[]    CHECK (extent IS NULL OR cardinality(extent) = 4),
    -- Highest version handed out, deletes included, so versions are never reused.
    last_version bigint      NOT NULL DEFAULT 0,
    created_at   timestamptz NOT NULL DEFAULT now()
);

CREATE SEQUENCE sdb_collection_ids AS integer;

CREATE TABLE sdb_features (
    collection_id integer NOT NULL,
    id            text    NOT NULL,
    version       bigint  NOT NULL,
    -- OGC Well-Known Binary, 2D, little-endian (ST_GeomFromWKB-compatible).
    geometry      bytea   NOT NULL,
    properties    jsonb,
    PRIMARY KEY (collection_id, id)
) PARTITION BY LIST (collection_id);
