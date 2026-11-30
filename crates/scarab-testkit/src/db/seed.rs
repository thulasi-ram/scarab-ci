//! Seeding a stored log row through the `Db` port.

use scarab_engine::{AttemptId, Db, LogChunkMeta, RunId, StepId, Timestamp};

/// Append one output row to a stream's index as a fenced tail writer does,
/// under a tail lease this helper takes, after giving the stream's unit a
/// ledger with no values. For tests that seed a stored log without a tail.
pub async fn seed_log_row(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    object_key: &str,
    len: u64,
) -> LogChunkMeta {
    let stream = scarab_engine::LogStreamId::new(run, step, attempt);
    // Its own lease kind, never the tail lease a reader takes to mean the
    // log is still being stored.
    let resource = scarab_engine::LogLease::Append.resource(&stream);
    let lease = db.lease(&resource, "seed", 60_000).await.expect("lease");
    let writer = scarab_engine::LogWriter::holding(
        scarab_engine::LogLease::Append,
        &lease.held_by(&resource, "seed").expect("seed holds it"),
    );
    let gen = db
        .write_log_unit(&stream.unit(), None, 0, None, Timestamp(0))
        .await
        .expect("unit row");
    let meta = db
        .append_log_row(
            &stream,
            &scarab_engine::NewLogRow::output(
                scarab_engine::LogBody {
                    object_key: object_key.to_string(),
                    len,
                    sha256: Vec::new(),
                },
                gen,
            ),
            &writer,
            Timestamp(0),
        )
        .await
        .expect("append");
    // Let it go, so the next writer of the stream can take it.
    db.release_lease(&resource, "seed").await.expect("release");
    meta
}
