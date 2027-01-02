-- A Run whose logs were deleted stores the log of an Attempt that starts after
-- (git-bug 76cbf5b). Until now it stored none, ever: the refusal of a late write
-- was for the whole Run.
--
-- * A prune now leaves a row in `log_streams` (`closed`, `pruned`) for each log
--   unit that exists then: each Attempt, and each shared service of each Take,
--   also one that never wrote a line. `scarab_log_unit_pruned` refuses a new
--   stream for these units and for no other.
-- * `log_redeletes` is the queue of the second delete of a Run's bodies. It covers
--   the units with such a row, and nothing a later Attempt stored.
--
-- Beside an older server: that one still writes `log_prune_pending` and, when it
-- leads, deletes everything under `logs/<run>/` ten minutes later. So a Run listed
-- there takes no new stream at all, from any server, as before. A server of this
-- version moves such a Run to `log_redeletes` and gives its units their rows, in
-- one transaction. An older server calls the same function
-- `scarab_append_log_row` and so stores the log of a later Attempt too. It
-- refuses to close a stream that has no row yet, and a newer server does that.
--
-- No row is written or read here. A Run pruned before this migration, and no
-- longer in `log_prune_pending`, has a row for each Attempt that had a log. One
-- that had none could store a line again, if its Pod still ran after the
-- retention period; its ledger is gone, so that line could only be a marker.

SET LOCAL lock_timeout = '5s';

CREATE TABLE log_redeletes (
  run_id    TEXT   PRIMARY KEY,
  pruned_at BIGINT NOT NULL
);

-- Whether the log unit takes no new stream: an Attempt (or a shared service of a
-- Take) whose log was pruned, or any unit of a Run that an older server pruned
-- and whose bodies it will delete by prefix.
CREATE FUNCTION scarab_log_unit_pruned(p_run TEXT, p_unit_step TEXT, p_attempt TEXT)
RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
  SELECT EXISTS (SELECT 1 FROM log_prune_pending WHERE run_id = p_run)
      OR EXISTS (SELECT 1 FROM log_streams
                 WHERE run_id = p_run AND step_id = p_unit_step
                   AND attempt_id = p_attempt AND pruned)
$$;

-- As in 0099, but for the refusal of a new stream.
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
    -- An Attempt whose log was pruned takes no new stream.
    IF scarab_log_unit_pruned(p_run, v_unit_step, p_attempt) THEN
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
