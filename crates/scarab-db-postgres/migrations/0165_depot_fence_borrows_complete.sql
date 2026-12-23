-- git-bug d34026b: what `scarab-server depot borrows` and the readers of
-- `depot_fence_borrows` need, so that rows which only repeat others can go.
--
-- The row ('#complete', '#complete') says that the table is whole. A reader
-- whose snapshot is older than the TRUNCATE in `depot borrows` finds the table
-- empty, which would read as "nobody borrows anything". So everything that
-- decides on a deletion reads this row in the same statement, and stops
-- without it. A fence key is 64 hex characters, so none looks like it, and it
-- names no drain record, so it holds nothing.
--
-- `via_chain`: `depot borrows` dropped other rows of this borrower, because
-- the owner leads to those fences too. So the borrower can need what the owner
-- borrows, and what that one's owners do. Whoever rewrites the rows of an
-- owner has to look for living borrowers with this mark first, and has to
-- write the row ('#recomputing', '#recomputing') before the first such change:
-- `depot borrows` refuses to run once it is there.
--
-- Expand step (ADR-0003): older servers name the columns they write. The
-- constant default rewrites no row. `IF NOT EXISTS`: 0165_revert.sql leaves
-- both here.

SET LOCAL lock_timeout = '5s';

ALTER TABLE depot_fence_borrows
    ADD COLUMN IF NOT EXISTS via_chain BOOLEAN NOT NULL DEFAULT FALSE;

INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at)
VALUES ('#complete', '#complete', '', 0)
ON CONFLICT DO NOTHING;
