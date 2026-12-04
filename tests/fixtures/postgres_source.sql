INSERT INTO sales.region VALUES ('Z', 'Zulu'), ('a', 'alpha'), ('é', 'accent'), ('EU', 'Europe');
INSERT INTO sales.customer
  (id, region_code, email, country, balance, score, ratio, vip, born, wakes, created, seen, token, avatar, prefs, raw, tags)
  OVERRIDING SYSTEM VALUE VALUES
  (1, 'EU', 'a@x.io', 'TR', 10.5000, 0.1, 0.25, true, '1990-01-31', '07:30:00.5', '2024-01-01 10:00:00.123456',
   '2024-01-01 10:00:00.123456+03', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '\x00ff', '{"b":1,"a":[1,2]}', '{"z": 1,  "y": 2}', '{x,y}'),
  (2, 'a', 'b@x.io', 'DE', -0.0001, 1e-300, 3.5, false, NULL, NULL, '1969-12-31 23:59:59.999999', 'infinity', NULL, '\x', '{}', NULL, '{}'),
  (3, 'Z', 'O''Brien@x.io', NULL, 12345678901.1234, 'NaN', NULL, true, '2000-02-29', '23:59:59', NULL, NULL, NULL, NULL, 'null', '[]', NULL),
  (5, 'é', 'e@x.io', 'FR', 0, -2.5, 1, false, NULL, NULL, NULL, '2030-06-01 00:00:00+00', NULL, NULL, NULL, NULL, '{"with space","quo\"te"}');
INSERT INTO public.employee VALUES (1, NULL, 'ceo'), (2, 1, 'cto'), (3, 2, 'dev'), (4, 3, 'intern');
INSERT INTO public.stock VALUES ('ist', 1, 10), ('ist', 2, 0), ('ank', 1, 5);
