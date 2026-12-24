-- lanting — chat apps the operator connects on the dashboard (issue #519,
-- step 2). An account here joins those of config.toml's
-- `[[channels.<channel>.accounts]]`; one that config.toml has too is
-- config.toml's, and this row is not used while it is. Its policies are
-- those config.toml gives an account; `settings` holds the platform's
-- fields that are not secret (a Lark app's id, Lark or Feishu). The adapter
-- token and the platform's secrets are credentials, never kept here.
-- `token_revision` grows each time the gateway gives the account a new
-- adapter token, which ends the session the old one let in; `revision`
-- grows with every change.
--
-- A later migration that rebuilds `agents` unbinds every chat app (ON
-- DELETE SET NULL), as 0044 warns of `users` for its own.
--
-- `channel_bindings` of 0001 was never read: `[[bindings]]` and the
-- `agent_id` here bind accounts to agents.
DROP TABLE channel_bindings;

CREATE TABLE channel_accounts (
    channel        TEXT    NOT NULL CHECK (length(channel) > 0),
    account_id     TEXT    NOT NULL CHECK (length(account_id) > 0),
    agent_id       TEXT    REFERENCES agents(id) ON DELETE SET NULL,
    dm_policy      TEXT    NOT NULL DEFAULT 'allowlist'
        CHECK (dm_policy IN ('allowlist', 'open')),
    allow_from     TEXT    NOT NULL DEFAULT '[]',
    group_policy   TEXT    NOT NULL DEFAULT 'off'
        CHECK (group_policy IN ('off', 'allowlist', 'open')),
    allow_groups   TEXT    NOT NULL DEFAULT '[]',
    admins         TEXT    NOT NULL DEFAULT '[]',
    bot_username   TEXT,
    settings       TEXT    NOT NULL DEFAULT '{}',
    paused         INTEGER NOT NULL DEFAULT 0 CHECK (paused IN (0, 1)),
    revision       INTEGER NOT NULL DEFAULT 1,
    token_revision INTEGER NOT NULL DEFAULT 1,
    last_error     TEXT,
    last_error_at  TEXT,
    created_at     TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at     TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (channel, account_id)
) STRICT;

CREATE INDEX idx_channel_accounts_agent ON channel_accounts(agent_id);
