-- Run before every write the harness compares, so that both servers start from
-- the same rows and hand out the same ids.
TRUNCATE tenant, account, project, task, membership, untracked_secret, crm.note RESTART IDENTITY CASCADE;

INSERT INTO tenant (id, name, plan) VALUES (1, 'Acme', 'pro'), (2, 'Bolt', 'free'), (3, 'Empty', 'free');

INSERT INTO account (id, tenant_id, manager_id, email, name, level, salary) VALUES
    (1, 1, NULL, 'ann@acme.test',  'Ann',  9, 9000.50),
    (2, 1, 1,    'bob@acme.test',  'Bob',  5, 5000),
    (3, 1, 2,    'cat@acme.test',  'Cat',  1, NULL),
    (4, 2, NULL, 'dan@bolt.test',  'Dan',  7, 7000),
    (5, 2, 4,    'eve@bolt.test',  'Eve',  2, 2500.25);

INSERT INTO project (id, tenant_id, owner_id, creator_id, title, status, budget, views, archived, tags, meta, created_at) VALUES
    (1, 1, 1, 1,    'Apollo',  'live',  1000.10, 9007199254740993, false, '{red,blue}', '{"kind": "a", "n": 1}', '2024-01-01T10:00:00Z'),
    (2, 1, 2, 1,    'Borealis','draft', 50,      10,               false, '{}',         '{"kind": "b"}',         '2024-02-01T10:00:00Z'),
    (3, 1, 2, 2,    'Comet',   'done',  NULL,    20,               true,  NULL,         NULL,                    '2024-03-01T10:00:00+02:00'),
    (4, 2, 4, 4,    'Dynamo',  'live',  700,     30,               false, '{red}',      '[1, 2]',                '2024-04-01T10:00:00Z'),
    (5, 2, 5, NULL, 'Echo',    'draft', 1e3,     40,               true,  '{green}',    '{"kind": "a"}',         '2024-05-01T10:00:00Z'),
    (6, 2, 5, 4,    'apollo 2','draft', 5,       50,               false, NULL,         'null',                  '2024-05-01T10:00:00Z');

INSERT INTO task (id, project_id, assignee_id, title, points, done, due) VALUES
    (1, 1, 1,    'Plan',    3,    true,  '2024-01-10'),
    (2, 1, 2,    'Build',   8,    false, '2024-01-20'),
    (3, 1, 3,    'Test',    5,    false, NULL),
    (4, 2, 3,    'Sketch',  1,    false, '2024-02-10'),
    (5, 2, NULL, 'Review',  NULL, false, NULL),
    (6, 3, 2,    'Close',   2,    true,  '2024-03-10'),
    (7, 4, 4,    'Wire',    13,   false, '2024-04-10'),
    (8, 4, 5,    'Solder',  8,    true,  '2024-04-11'),
    (9, 6, 5,    'Prepare', 0,    false, NULL);

INSERT INTO membership (project_id, account_id, level) VALUES
    (1, 2, 'writer'), (1, 3, 'reader'), (2, 3, 'writer'), (4, 5, 'reader'), (6, 4, 'owner');

INSERT INTO crm.note (id, project_id, body, mood, small, single, double, cost, raw, at_time, at_timetz, at_local, span, plain, numbers, code, address, "odd name") VALUES
    ('00000000-0000-0000-0000-000000000001', 1, 'first',  'happy', 1, 1.5, 0.1, 12.34, '\xdeadbeef', '10:11:12', '10:11:12+02', '2024-01-01 10:00:00.123456', '1 day 02:03:04', '{"b": 1, "a": [1.50]}', '{1,2}', 'ab', '10.0.0.1/8', 'x'),
    ('00000000-0000-0000-0000-000000000002', 4, 'second', NULL, NULL, 'NaN', 'Infinity', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
    ('00000000-0000-0000-0000-000000000003', NULL, 'third', 'sad', -1, -0.25, 1e20, -5, '', '23:59:59.5', '00:00+00', '1999-12-31', '-1 mon', '[]', '{}', 'abcd', '::1', '');

INSERT INTO untracked_secret VALUES (1, 'nobody should read this');

SELECT setval(pg_get_serial_sequence('tenant', 'id'), 100),
       setval(pg_get_serial_sequence('account', 'id'), 100),
       setval(pg_get_serial_sequence('project', 'id'), 100),
       setval(pg_get_serial_sequence('task', 'id'), 100);
