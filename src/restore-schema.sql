CREATE TABLE restore_control (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    restore_id TEXT
) STRICT;
INSERT INTO restore_control VALUES(1, NULL);
PRAGMA user_version=12;
