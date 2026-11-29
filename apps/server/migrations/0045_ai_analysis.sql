-- How long the AI took on the last pictures, by what did the work, so the
-- apps can say how far along a new one is.
ALTER TABLE server_settings ADD COLUMN ai_analysis JSONB;
