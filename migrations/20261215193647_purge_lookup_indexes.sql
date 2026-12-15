-- LOCAL DIVERGENCE (sumit-m/buzz): every message purge clears the thread-level
-- read frontiers of the threads it destroyed and forgets the trigger text of
-- finished workflow runs those messages fired (DESTROYED_EVENT_DEPENDENTS in
-- crates/buzz-db/src/store/event.rs). Neither column leads an index, so each
-- purge walked every frontier and every run in the community. Additive and
-- expand-only: the running relay ignores these or uses them.
--
-- Rollout as 20261209192103: an out-of-band deployment may prebuild both with
-- CREATE INDEX CONCURRENTLY and check pg_index.indisvalid first; otherwise
-- this builds them inline under the budgets below.
--   CREATE INDEX CONCURRENTLY idx_personal_read_frontiers_root
--       ON public.personal_read_frontiers (community_id, root_id);
--   CREATE INDEX CONCURRENTLY idx_workflow_runs_trigger_event
--       ON public.workflow_runs (community_id, trigger_event_id);
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;
DO $$
BEGIN
    IF to_regclass('public.idx_personal_read_frontiers_root') IS NULL THEN
        CREATE INDEX idx_personal_read_frontiers_root
            ON public.personal_read_frontiers (community_id, root_id);
    END IF;
    IF to_regclass('public.idx_workflow_runs_trigger_event') IS NULL THEN
        CREATE INDEX idx_workflow_runs_trigger_event
            ON public.workflow_runs (community_id, trigger_event_id);
    END IF;

    IF (SELECT count(*) FROM pg_index i
          JOIN pg_class c ON c.oid = i.indexrelid
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public'
           AND c.relname IN ('idx_personal_read_frontiers_root', 'idx_workflow_runs_trigger_event')
           AND i.indisvalid AND i.indisready AND i.indislive) <> 2 THEN
        RAISE EXCEPTION 'Migration 20261215193647 stopped: a purge lookup index is invalid. Drop it, build it again (see the comment at the top of this migration), then migrate again.';
    END IF;
END $$;
