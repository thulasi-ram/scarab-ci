-- ADR 0097 §11 (s7): a link slot whose manifest names `per_connection_of`
-- is bound once per connection of that connection slot. Link bindings and
-- last base URLs are keyed (installation_id, slot, connection); every row
-- that existed becomes the connection `default`.
--
-- Not expand-only: the keys move. A server from before this migration that
-- is still running (a RollingUpdate) fails every link bind, every link
-- clear and every upgrade, since its `ON CONFLICT (installation_id, slot)`
-- matches no unique index any more: nothing it writes lands keyed by the
-- slot alone. Its reads go on, and see only `default` rows, because a
-- manifest with `per_connection_of` is one it cannot decode. The chart's
-- default `Recreate` has no such window. To run an older server again, see
-- rollback/0152_revert.sql.

SET LOCAL lock_timeout = '5s';

-- The bindings before the last base URLs: the order a bind, a clear and an
-- upgrade take them in.
ALTER TABLE plugin_link_bindings
    ADD COLUMN connection TEXT NOT NULL DEFAULT 'default'
        CONSTRAINT plugin_link_bindings_connection_check
        CHECK (connection ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$');
-- No default from here on: every writer names the connection.
ALTER TABLE plugin_link_bindings ALTER COLUMN connection DROP DEFAULT;
ALTER TABLE plugin_link_bindings DROP CONSTRAINT plugin_link_bindings_pkey;
ALTER TABLE plugin_link_bindings
    ADD CONSTRAINT plugin_link_bindings_pkey PRIMARY KEY (installation_id, slot, connection);

ALTER TABLE plugin_link_last_base_urls
    ADD COLUMN connection TEXT NOT NULL DEFAULT 'default'
        CONSTRAINT plugin_link_last_base_urls_connection_check
        CHECK (connection ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$');
ALTER TABLE plugin_link_last_base_urls ALTER COLUMN connection DROP DEFAULT;
ALTER TABLE plugin_link_last_base_urls DROP CONSTRAINT plugin_link_last_base_urls_pkey;
ALTER TABLE plugin_link_last_base_urls
    ADD CONSTRAINT plugin_link_last_base_urls_pkey PRIMARY KEY (installation_id, slot, connection);
