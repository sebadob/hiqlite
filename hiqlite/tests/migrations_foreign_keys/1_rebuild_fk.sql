--   FOREIGN_KEYS   =   off
CREATE TABLE fk_parent (
    id    INTEGER PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE fk_child (
    id        INTEGER PRIMARY KEY,
    parent_id INTEGER NOT NULL REFERENCES fk_parent (id)
);

INSERT INTO fk_parent (id, value) VALUES (1, 'kept');
INSERT INTO fk_child (id, parent_id) VALUES (10, 1);

CREATE TABLE fk_parent_new (
    id    INTEGER PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT INTO fk_parent_new (id, value) SELECT id, value FROM fk_parent;
DROP TABLE fk_parent;
ALTER TABLE fk_parent_new RENAME TO fk_parent;
