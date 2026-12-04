-- Shared PostgreSQL fixture: every type trueup maps, plus the awkward cases
-- (binary collation order, CHAR padding, identity, generated columns,
-- self-references, composite keys, a non-public schema).
CREATE SCHEMA sales;

CREATE TABLE sales.region (
  code text PRIMARY KEY,
  name text NOT NULL
);

CREATE TABLE sales.customer (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  region_code text NOT NULL REFERENCES sales.region(code),
  email varchar(120) NOT NULL UNIQUE,
  country char(4),
  balance numeric(18,4),
  score double precision,
  ratio real,
  vip boolean NOT NULL DEFAULT false,
  born date,
  wakes time,
  created timestamp,
  seen timestamptz,
  token uuid,
  avatar bytea,
  prefs jsonb,
  raw json,
  tags text[],
  balance_x2 numeric GENERATED ALWAYS AS (balance * 2) STORED
);

CREATE TABLE public.employee (
  id int PRIMARY KEY,
  manager_id int REFERENCES public.employee(id),
  name text NOT NULL
);

CREATE TABLE public.stock (
  warehouse text,
  sku int,
  qty int NOT NULL,
  PRIMARY KEY (warehouse, sku)
);
