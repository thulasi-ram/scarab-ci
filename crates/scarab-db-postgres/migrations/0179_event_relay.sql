-- The event relay: how far it has sent each log to the receiver the operator
-- set, and the events it refused and got a stand-in for. The events themselves
-- stay in their logs (events, org_security_events, sign_ins); nothing is copied.
--
-- `sink` is the receiver's name (SCARAB_EVENTS_WEBHOOK_NAME) and `log` is run,
-- security or sign_in. `event_relay_cursors.seq` is the last row of the log
-- that needs no more work: sent, replaced by a stand-in, or of a kind that is
-- not sent. `event_relay_refused.status` is the receiver's last answer to the
-- event; NULL when there was none.
--
-- Both tables stay empty while no address is set.
--
-- Expand step (ADR-0003): two new tables; a server from before this migration
-- does not know them. See rollback/0179_revert.sql.

SET LOCAL lock_timeout = '5s';

CREATE TABLE event_relay_cursors (
    sink       TEXT   NOT NULL,
    log        TEXT   NOT NULL,
    seq        BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (sink, log)
);

CREATE TABLE event_relay_refused (
    sink   TEXT   NOT NULL,
    log    TEXT   NOT NULL,
    seq    BIGINT NOT NULL,
    status INTEGER,
    at     BIGINT NOT NULL,
    PRIMARY KEY (sink, log, seq)
);
