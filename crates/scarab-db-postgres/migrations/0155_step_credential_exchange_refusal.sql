-- git-bug b4f62b0: what the cloud last answered an exchange, when that was
-- no success: the HTTP status, and the error type from the response header
-- the plugin's manifest names for it, checked by the broker. The Run page
-- shows them when the exchange gives no credential.
--
-- NULL when the cloud's last answer was a success, or when it gave none. The
-- broker writes them on a refusal only; a success clears them in the
-- statement that records it (0138, `response_strings`).
--
-- A row lives about a minute, so there is nothing to fill in. A server from
-- before this migration neither reads nor writes the columns.

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_credential_exchanges
    ADD COLUMN refused_status INT CHECK (refused_status BETWEEN 100 AND 999),
    ADD COLUMN refused_error_type TEXT CHECK (char_length(refused_error_type) BETWEEN 1 AND 64);
