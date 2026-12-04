PRAGMA foreign_keys = ON;
CREATE TABLE region   (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE customer (id INTEGER PRIMARY KEY, region_id INTEGER NOT NULL REFERENCES region(id),
                       email TEXT NOT NULL, balance DECIMAL(12,2), vip BOOLEAN, created DATETIME);
CREATE TABLE employee (id INTEGER PRIMARY KEY, manager_id INTEGER REFERENCES employee(id), name TEXT);
