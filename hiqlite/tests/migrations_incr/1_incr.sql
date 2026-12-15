CREATE TABLE parent (
    id   INTEGER PRIMARY KEY,
    name TEXT    NOT NULL,
    note TEXT
);

CREATE TABLE child (
    id       INTEGER PRIMARY KEY,
    parent_id INTEGER NOT NULL
        CONSTRAINT child_parent_fk
        REFERENCES parent(id),
    data     TEXT    NOT NULL
);
