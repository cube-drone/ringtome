-- Quoted phrases (2026-12-02, Curtis: "the who" is two words nearly every post has, and a phrase
-- five posts have): a row per (pair, post), every two words that stand side by side in a post, in
-- order - so a phrase is a lookup of its pairs however common its words. Kept by search.rs beside
-- post_terms.
CREATE TABLE post_pairs (
    pair         TEXT NOT NULL,
    author_root  TEXT NOT NULL,
    doc_id       TEXT NOT NULL,
    PRIMARY KEY (pair, author_root, doc_id)
);
-- A post's pairs, found to replace them when it is indexed again.
CREATE INDEX post_pairs_by_post ON post_pairs (author_root, doc_id);

-- `pairs` says a post's bag was kept with its pairs; one that wasn't is read again when a search
-- or the backlog walk next meets it, its words answering meanwhile. That reading also indexes the
-- post's web addresses as their sites' names alone (search.rs `without_addresses`).
ALTER TABLE post_search ADD COLUMN pairs INTEGER NOT NULL DEFAULT 0;
