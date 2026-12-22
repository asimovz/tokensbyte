-- Run by itself via psql -X -v ON_ERROR_STOP=1 -f; never in the application migrator.
-- Check free space, long transactions and existing definitions FIRST. Never drop the old indexes here.
SET application_name = 'tb-logs-index-v3';
SET lock_timeout = '5s';
SET statement_timeout = '45min';
SET max_parallel_maintenance_workers = 0;
SET maintenance_work_mem = '96MB';
SET maintenance_io_concurrency = 1;
CREATE INDEX CONCURRENTLY idx_logs_report_time_v3 ON public.logs
    (created_at DESC) INCLUDE (action_type, status_code, cost, pre_deduct_gift);
