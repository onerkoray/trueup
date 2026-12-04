INSERT INTO sales.region VALUES ('Z', 'Zulu'), ('a', 'ALPHA'), ('b', 'bravo'), ('EU', 'Europe');
INSERT INTO sales.customer
  (id, region_code, email, country, balance, score, ratio, vip, born, wakes, created, seen, token, avatar, prefs, raw, tags)
  OVERRIDING SYSTEM VALUE VALUES
  (1, 'EU', 'a@x.io', 'TR', 10.5, 0.1, 0.25, true, '1990-01-31', '07:30:00.5', '2024-01-01 10:00:00.123456',
   '2024-01-01 07:00:00.123456+00', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '\x00ff', '{"a":[1,2],"b":1}', '{"z": 1,  "y": 2}', '{x,y}'),
  (2, 'a', 'b@x.io', 'DE', -0.0001, 1e-300, 3.5, true, NULL, NULL, '1969-12-31 23:59:59.999999', 'infinity', NULL, '\x', '{}', NULL, '{}'),
  (4, 'b', 'old@x.io', 'US', 1, 1, 1, false, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.employee VALUES (1, NULL, 'ceo'), (7, 1, 'old'), (8, 7, 'older'), (9, 8, 'oldest');
INSERT INTO public.stock VALUES ('ist', 1, 11), ('ank', 2, 5);
