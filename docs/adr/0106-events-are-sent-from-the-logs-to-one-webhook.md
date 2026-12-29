# 0106. Events are sent from the logs Scarab keeps, to one webhook of the operator

- **Status:** Proposed
- **Date:** 2026-12-29
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0003](0003-durability-substrate-postgres.md) (Postgres and the event log),
  [0051](0051-multi-replica-operation.md) (leases between replicas), [0073](0073-step-up-confirmation.md) (the
  security event log)
- **Ticket:** GitHub issue 395

## Context

Operators ask to have what happens in Scarab in a system of theirs: a SIEM for the audit log, a service that acts on approvals. Today
they would poll the API, per org and per Run.

Scarab writes down what happens in three tables, each in the transaction of the change itself: `events` (a Run's log),
`org_security_events` (the audit log) and `sign_ins`. Each has a `BIGSERIAL seq`.

### Example

Alice approves `release-prod` of Run 1841 in `acme/web`. The approval and its row in `events` commit together. Acme's SIEM should get
one signed message about it, also if the SIEM is down for the weekend.

## Decision

### 1. The logs are the outbox

There is no table of messages to send. A loop, the EventRelay, reads the three logs in order of `seq` and keeps in Postgres how far it is in
each (`event_relay_cursors`). Nothing is written twice, the writers did not change, and what is not sent yet is a row that is kept
anyway.

The loop is part of the server. One replica sends at a time, under a lease. Without an address it does not start.

### 2. A fence decides up to where a log can be read

Postgres hands out a `seq` at the INSERT and shows the row at the commit, so row 101 can be visible while 100 is not. A reader that
keeps "the last number I saw" passes 100 for good.

The relay takes the highest committed row, then, in a later statement, lists the transactions that hold the lock an INSERT
takes on that table (`pg_locks`). Those are the only ones that can still commit a lower number. It reads up to the marked row once
none of them is open. Every read checks that the marked row is still there, by number and time: after a failover that
lost commits, numbers are handed out again.

A transaction left open therefore holds back one log. The relay names its Postgres session in the server's log, and the server's own
connections have `idle_in_transaction_session_timeout` at 5 minutes.

### 3. At least once, with an id that does not change

A place moves after the receiver's answer, so a crash or a change of leader repeats events and skips none. The id is
`<install>-<log>-<seq>-<at>`, the same on every try and in a replay. The receiver drops repeats by it.

### 4. A refused event is replaced, never passed over

People choose the names in an event: a token's, a Step's, and, in a pull request from a fork, a branch's. A firewall in front of the receiver
may refuse an event for such a name. If Scarab skipped it, a Viewer could hide what they did by naming a token `<script>`. If it
waited, the same Viewer could stop the log.

So the receiver gets a stand-in: the same id, type and time, with only the data the server made (org, Run, the person's id, operation, status) and
`content_refused`. The row's number is kept in `event_relay_refused`, and a counter and a log line tell the operator.

After each failed try the relay sends a check event, which holds nothing. While that is not taken, the receiver is down and
everything waits. With the check taken, seven answers of 4xx (not 408 or 429) are enough, about a minute; two are, in the hour after a
stand-in, so that many crafted names do not add up. Any other failure, a 500 among them, is what half of a broken receiver looks like
too, and takes a day of checks that were all taken. A log is held only when the stand-in is refused as well.

### 5. CloudEvents and Standard Webhooks

The body is a CloudEvents 1.0 JSON document. The three headers and the HMAC-SHA256 signature are those of Standard Webhooks 1.0.0,
with one or two keys. Receivers find libraries for both.

### 6. What leaves is an allow-list

Each kind that is sent names its fields in code. A row is never passed on, so a field added to a log stays inside until someone adds
it. No secret value, token, session hash, log line or typed reason is sent. A person is an id and a handle, and a
handle that is an email address is left out. In every other string, a `/` part with something on both sides of an `@` is masked. That
takes a branch named `release@2` with it, which we accept: the commit and the Run are in the event.

A new kind of Run event or audit record must be decided on: the first does not compile and the second fails a test otherwise.

### 7. The operator owns the address

It is set in the server's settings, its key in a Kubernetes Secret. No API shows or sets either, so nobody with a role in an org can send events
elsewhere or make the server call an address of theirs. The address is `https`, or `http` for a name inside the cluster.
Redirects are not followed.

## Consequences

- The relay reads `events`, the largest table, by its primary key. While nothing happens a pass is one query every 2 seconds. No transaction or
  connection is held while the receiver is waited for.
- A receiver gets every org's events. One org's own webhook would need rules on who may set it and which addresses it may name.
- What is not in the three logs is not sent. A rollout Plugin's actions are not in them yet.
- An audit record whose own write failed is missing here too; the server's log has it. So is one that is written after its change by a
  server that stops in between.
- A type that is new in a release is sent from the end of the rollout. An old server that still sends leaves it out for good.
- A forge's address, internal ones too, is in the event about a new connection. An org admin chose it, and the receiver is the operator's.
- How often an event was refused is remembered by the server that sends, so a restart or a change of leader starts the count, and the day, again.
- Much activity by one person delays that log for everyone, since events go one at a time. The gauge shows it.
- An event can be sent about a commit that a failover then lost. Nothing takes it back.
- The logs' names in the ids (`run`, `security`, `sign_in`) and the event types are an interface now.
- Every writer to the logs must draw its `seq` in the INSERT, and the sequences must keep a cache of 1. A bulk load that writes its own
  numbers would break the fence.
- PgBouncer in transaction mode, and a standby as the server's database, do not change the rules: each statement stands alone, and
  a standby is refused.

## Alternatives considered

- **Passing a refused event over, at most three in a row.** The first version. It hid events by their names, and a fourth stopped
  the log.
- **A separate outbox table.** Every writer would write twice, on a database that is often small, to have what the logs hold already.
- **Logical decoding.** It gives commit order. It needs `wal_level = logical`, a replication right, and a slot that keeps WAL and can fill the
  disk while the receiver is down.
- **Waiting on `pg_snapshot_xmin`.** It waits for every write transaction in the whole Postgres server. And `nextval` runs before the
  INSERT gives its transaction an id, so a session that stops between the two is missed.
- **Reading a minute behind.** It works until a write takes longer than a minute, and then an event is lost without a word.
- **A message bus (NATS, Kafka).** One more system to run for one receiver. A service that takes the webhook can put events on a bus.
- **A webhook for each org.** See Consequences. It can come later: the places are kept by receiver.
