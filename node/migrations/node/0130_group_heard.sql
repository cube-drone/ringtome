-- Public groups you've come across (Curtis, 2026-11-29: "in the groups window, show a list of any
-- public groups I've ever heard about"): per persona, every public group one of whose public posts
-- reached their feed, kept once it has - "ever", so a feed's eviction doesn't forget it - and hidden
-- when they say so. Kept on their own node, quiet, as a follow of a group is.
CREATE TABLE group_heard (
    reader_root TEXT    NOT NULL,
    group_id    BLOB    NOT NULL,
    first_ms    INTEGER NOT NULL,  -- when this node first saw one of its posts in their feed
    hidden_ms   INTEGER,           -- "hide this group from the list", NULL while it shows
    PRIMARY KEY (reader_root, group_id)
);
-- Everything already in a feed counts as heard.
INSERT OR IGNORE INTO group_heard (reader_root, group_id, first_ms)
    SELECT j.reader_root, p.group_id, MIN(j.arrived_ms)
    FROM feed_journal j
    JOIN group_public_posts p ON p.author = j.author_root AND p.doc = j.doc_id
    GROUP BY j.reader_root, p.group_id;
