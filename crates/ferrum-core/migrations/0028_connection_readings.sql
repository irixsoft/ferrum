CREATE TABLE connection_readings (
    at INTEGER NOT NULL,
    database_id TEXT NOT NULL,
    role TEXT NOT NULL,
    busy INTEGER NOT NULL,
    idle INTEGER NOT NULL,
    PRIMARY KEY (at, database_id, role)
);

CREATE INDEX connection_readings_database_role_at ON connection_readings (database_id, role, at);
