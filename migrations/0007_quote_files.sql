-- Files of the messages a Slack message quotes, once mirrored (or given up on)
-- as attachments of its Discord copy. Slack often adds the quote in a later
-- edit, and every edit re-reads it: this keeps a file from being attached twice.
CREATE TABLE IF NOT EXISTS quote_files (
    slack_channel_id TEXT NOT NULL,
    slack_ts         TEXT NOT NULL,
    file_id          TEXT NOT NULL,
    PRIMARY KEY (slack_channel_id, slack_ts, file_id)
);
