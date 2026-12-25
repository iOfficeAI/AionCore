-- MCP Apps host master switch (per user).
--
-- Default 1: the feature ships on so existing installs keep rendering app
-- views, and the setting is an opt-out kill switch. NOT NULL DEFAULT means
-- existing rows get the enabled state without a backfill pass.
ALTER TABLE system_settings
ADD COLUMN mcp_apps_enabled INTEGER NOT NULL DEFAULT 1;
