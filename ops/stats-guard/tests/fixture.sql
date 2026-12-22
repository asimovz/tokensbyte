-- Disposable PG18 only. Require explicit opt-in; never apply on a business database.
\set ON_ERROR_STOP on
BEGIN;
DO $$
BEGIN
    IF current_database() <> 'tb_stats' OR current_setting('tb.synthetic_test', true) IS DISTINCT FROM 'on'
        OR to_regclass('public.logs') IS NOT NULL THEN
        RAISE EXCEPTION 'Requires an empty isolated tb_stats fixture with tb.synthetic_test=on';
    END IF;
END $$;
SET TIME ZONE 'UTC';
CREATE TABLE users (id text PRIMARY KEY,uid text,username text,user_group text,nickname text,admin_remark text,referred_by text,role text,is_active bigint);
INSERT INTO users VALUES
 ('lab-admin','1000','lab-admin','full',null,'staff',null,'admin',1),
 ('lab-a','1001','first','full','Alice','hidden ADMIN',null,'user',1),
 ('lab-b','1002','second','private','Bob','hidden ADMIN','1001','user',1),
 ('lab-c','1003','third','private','Chloe','hidden ADMIN',null,'user',1),
 ('lab-off','1099','inactive','private',null,null,null,'user',0);
CREATE TABLE user_levels (group_key text PRIMARY KEY,name text,allow_view_log_details int);
INSERT INTO user_levels VALUES ('full','Full access',1), ('private','Restricted',0);
CREATE TABLE channels(id bigint PRIMARY KEY,name text,group_aid text);
INSERT INTO channels VALUES (1,'A','2101'), (2,'B','2102');
CREATE TABLE channel_configs(id bigint PRIMARY KEY,name text,yid text);
INSERT INTO channel_configs VALUES (11,'sub-A','2201'),(12,'sub-B','2202');
CREATE TABLE api_tokens(id bigint PRIMARY KEY,name text,kid text);
INSERT INTO api_tokens VALUES (21,'A key','2301'),(22,'B key','2302');
CREATE TABLE settings(key text PRIMARY KEY, value text);
INSERT INTO settings VALUES ('site_timezone','Asia/Shanghai');
CREATE TABLE logs (
 id bigserial PRIMARY KEY,
 user_id text NOT NULL DEFAULT 'lab-a',
 model text NOT NULL DEFAULT 'model-A',
 channel_id bigint DEFAULT 1, token_id bigint DEFAULT 21,
 action_type text, status_code int NOT NULL DEFAULT 200,
 cost float8 NOT NULL DEFAULT 0, pre_deduct_gift float8 NOT NULL DEFAULT 0,
 created_at timestamptz NOT NULL DEFAULT now(),
 log_id text, prompt_tokens int NOT NULL DEFAULT 8,
 completion_tokens int NOT NULL DEFAULT 5, cached_tokens int NOT NULL DEFAULT 1,
 latency_ms int NOT NULL DEFAULT 27, endpoint text NOT NULL DEFAULT '/lab',
 error_message text, upstream_url text DEFAULT 'https://private.invalid/api',
 is_stream int DEFAULT 0, billing_detail text DEFAULT 'synthetic',
 billing_pid text DEFAULT 'billing-1', forward_eid text DEFAULT 'forward-1',
 channel_config_id int DEFAULT 11, task_id text, is_completed smallint NOT NULL DEFAULT 1,
 is_ha int NOT NULL DEFAULT 0
);
INSERT INTO logs(user_id,model,channel_id,token_id,action_type,status_code,cost,pre_deduct_gift,
 created_at,log_id,task_id,is_completed,channel_config_id)
SELECT (ARRAY['lab-a','lab-b','lab-c','lab-a','unknown','lab-a','lab-b'])[1+i%7],
 (ARRAY['model-A','model-B','model_C'])[1+i%3],
 1+i%2,21+i%2,
 (ARRAY['聊天','图片','视频','视觉模型','视频增强','视觉','音频','向量','排序','其他','聊天','聊天',NULL])[1+i%13],
 code,CASE WHEN code BETWEEN 200 AND 399 THEN (15+i%17)/1024.0 ELSE 0 END,
 CASE WHEN code BETWEEN 200 AND 399 THEN (i%5)/1024.0 ELSE 0 END,
 '2026-12-10 00:00:00+08'::timestamptz+i*interval '10 seconds',
 'log-'||i,'tsk-'||i, (code<>0)::int,11+i%2
FROM (SELECT i,(ARRAY[0,199,200,200,200,200,200,201,299,300,399,400,429,500,503,204,200,200,200])[1+i%19] AS code
      FROM generate_series(0,103679) g(i)) s;
INSERT INTO logs(action_type,created_at,cost,pre_deduct_gift,status_code,log_id)
VALUES ('聊天','2026-12-19 23:59:59.999999+08',0.120037,0.120037,200,'log-day-before'),
       ('聊天','2026-12-20 00:59:59.999999+08',0.012345,0.000004,399,'log-hour-before'),
       ('视频','2026-12-20 01:00:00.000001+08',0,0,400,'log-hour-after'),
       ('聊天','2026-12-22 00:00:00+08',0.000019,0,200,'log-day-after');
CREATE INDEX idx_logs_time_lab ON logs (created_at DESC, id DESC);
-- A single user's day spans multiple production-style dimension rows.
-- The wallet query must sum all of them, not take one row per day.
CREATE TABLE usage_daily_stats AS
 SELECT user_id,(created_at AT TIME ZONE 'Asia/Shanghai')::date AS stat_date,
 model,token_id,channel_id,COALESCE(action_type,'') AS action_type,count(*) AS total_requests,
 sum(cost) AS total_cost, sum(pre_deduct_gift) AS total_pre_deduct_gift
 FROM logs GROUP BY 1,2,3,4,5,6;
CREATE ROLE lab_guard LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE;
ALTER ROLE lab_guard SET default_transaction_read_only=on;
GRANT USAGE ON SCHEMA public TO lab_guard;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO lab_guard;
COMMIT;
VACUUM (ANALYZE) logs;
SELECT count(*),min(created_at),max(created_at), pg_size_pretty(pg_relation_size('logs')) FROM logs;
