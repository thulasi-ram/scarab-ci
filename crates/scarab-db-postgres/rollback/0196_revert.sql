-- Revert migration 0196 (an Attempt after a prune stores its log), so a server
-- built before it starts on this database again: such a server refuses to start on
-- a database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0196_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: a Run whose logs were deleted stores no new log again, also the
-- log of an Attempt that runs now. Logs stored since stay and are read as before.
-- A Run that waits for its second delete goes back to the older server's queue
-- only if it ended and stored no log since, because that server deletes
-- everything under `logs/<run>/`. For the others a body that no index names can stay in
-- the bucket.
--
-- To go back further, run 0195_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
  IF to_regclass('log_redeletes') IS NOT NULL THEN
    INSERT INTO log_prune_pending (run_id, pruned_at)
      SELECT d.run_id, d.pruned_at FROM log_redeletes d
      WHERE NOT EXISTS (SELECT 1 FROM log_streams s WHERE s.run_id = d.run_id AND NOT s.pruned)
        AND EXISTS (SELECT 1 FROM runs r WHERE r.id = d.run_id
                      AND r.status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered'))
      ON CONFLICT (run_id) DO NOTHING;
  END IF;
END
$$;

-- As in 0099.
CREATE OR REPLACE FUNCTION scarab_append_log_row(
  p_run TEXT, p_step TEXT, p_attempt TEXT,
  p_lease TEXT, p_owner TEXT, p_term BIGINT,
  p_kind TEXT, p_reason TEXT, p_object_key TEXT, p_len BIGINT, p_digest BYTEA,
  p_values_gen BIGINT, p_then TEXT, p_now BIGINT
) RETURNS TABLE (outcome TEXT, out_seq BIGINT, out_offset BIGINT, out_gen BIGINT)
LANGUAGE plpgsql AS $$
DECLARE
  s log_streams%ROWTYPE;
  u log_units%ROWTYPE;
  -- A sidecar stream `<step>::service-<i>` belongs to its step's unit; the
  -- split is at the last `::service-`.
  v_cut INT := strpos(reverse(p_step), reverse('::service-'));
  v_unit_step TEXT := CASE WHEN v_cut = 0 THEN p_step
                           ELSE left(p_step, length(p_step) - v_cut - 9) END;
  v_resource TEXT;
BEGIN
  v_resource := CASE p_lease
    WHEN 'tail' THEN
      CASE WHEN v_cut = 0 THEN 'tail2:' || p_run || ':' || p_step || ':' || p_attempt
           ELSE 'tail2:' || p_run || ':' || v_unit_step || ':sidecar-'
                || right(p_step, v_cut - 1) || ':' || p_attempt END
    WHEN 'append' THEN 'append:' || p_run || ':' || p_step || ':' || p_attempt
  END;
  PERFORM 1 FROM leases
    WHERE resource = v_resource AND owner = p_owner AND term = p_term FOR SHARE;
  IF NOT FOUND THEN
    RETURN QUERY SELECT 'not_writer'::TEXT, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT;
    RETURN;
  END IF;

  -- The stream row first: the rows stored before it existed are read only
  -- when it is missing.
  SELECT * INTO s FROM log_streams
    WHERE run_id = p_run AND step_id = p_step AND attempt_id = p_attempt FOR UPDATE;
  IF NOT FOUND THEN
    -- A run whose log was pruned takes no new stream.
    IF EXISTS (SELECT 1 FROM log_prune_pending WHERE run_id = p_run)
       OR EXISTS (SELECT 1 FROM log_streams WHERE run_id = p_run AND pruned) THEN
      RETURN QUERY SELECT 'closed'::TEXT, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT;
      RETURN;
    END IF;
    INSERT INTO log_streams (run_id, step_id, attempt_id, next_seq, byte_len, updated_at)
      SELECT p_run, p_step, p_attempt,
             COALESCE(max(c.seq) + 1, 0), COALESCE(max(c.byte_offset + c.len), 0), p_now
      FROM log_chunks c
      WHERE c.run_id = p_run AND c.step_id = p_step AND c.attempt_id = p_attempt
    ON CONFLICT (run_id, step_id, attempt_id) DO NOTHING;
    SELECT * INTO s FROM log_streams
      WHERE run_id = p_run AND step_id = p_step AND attempt_id = p_attempt FOR UPDATE;
  END IF;

  IF s.state <> 'open' THEN
    RETURN QUERY SELECT 'closed'::TEXT, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT;
    RETURN;
  END IF;

  IF p_kind = 'output' THEN
    SELECT * INTO u FROM log_units
      WHERE run_id = p_run AND step_id = v_unit_step AND attempt_id = p_attempt FOR SHARE;
    IF NOT FOUND THEN
      RETURN QUERY SELECT 'no_ledger'::TEXT, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT;
      RETURN;
    END IF;
    IF u.purged THEN
      RETURN QUERY SELECT 'ledger_purged'::TEXT, NULL::BIGINT, NULL::BIGINT, NULL::BIGINT;
      RETURN;
    END IF;
    IF p_values_gen IS DISTINCT FROM u.gen THEN
      RETURN QUERY SELECT 'values_changed'::TEXT, NULL::BIGINT, NULL::BIGINT, u.gen;
      RETURN;
    END IF;
  END IF;

  INSERT INTO log_chunks
    (run_id, step_id, attempt_id, seq, byte_offset, len, object_key, at,
     kind, reason, writer_term, values_gen, digest)
  VALUES
    (p_run, p_step, p_attempt, s.next_seq, s.byte_len, p_len, p_object_key, p_now,
     p_kind, p_reason, p_term, p_values_gen, p_digest);

  UPDATE log_streams SET
    next_seq = s.next_seq + 1,
    byte_len = s.byte_len + p_len,
    part_start_seq = CASE WHEN p_kind = 'source_restarted' THEN s.next_seq + 1
                          ELSE s.part_start_seq END,
    state = COALESCE(p_then, s.state),
    updated_at = p_now
  WHERE run_id = p_run AND step_id = p_step AND attempt_id = p_attempt;

  RETURN QUERY SELECT 'ok'::TEXT, s.next_seq, s.byte_len, NULL::BIGINT;
END;
$$;

DROP FUNCTION IF EXISTS scarab_log_unit_pruned(TEXT, TEXT, TEXT);
DROP TABLE IF EXISTS log_redeletes;

DELETE FROM _sqlx_migrations WHERE version = 196;

COMMIT;
