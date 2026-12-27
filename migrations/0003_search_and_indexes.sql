-- Remove redundant index that duplicates the text_chapters primary key
-- (publication_id, encoding, idx).
DROP INDEX IF EXISTS text_chapters_lookup_idx;

-- Support ordered "continue reading" queries without sorting the full table.
CREATE INDEX IF NOT EXISTS reading_progress_updated_idx
    ON reading_progress (updated_at DESC);

-- Trigram FTS5 indexes for Unicode case-insensitive substring search across
-- directories and publications (title, filename, author).
CREATE VIRTUAL TABLE directories_fts USING fts5(
    name,
    content='directories',
    content_rowid='id',
    tokenize='trigram'
);

CREATE VIRTUAL TABLE publications_fts USING fts5(
    title,
    filename,
    author,
    content='publications',
    content_rowid='id',
    tokenize='trigram'
);

-- Backfill any existing rows on upgrade.
INSERT INTO directories_fts(rowid, name)
SELECT id, name FROM directories;

INSERT INTO publications_fts(rowid, title, filename, author)
SELECT id, title, filename, COALESCE(author, '') FROM publications;

CREATE TRIGGER directories_fts_ai AFTER INSERT ON directories BEGIN
    INSERT INTO directories_fts(rowid, name) VALUES (new.id, new.name);
END;

CREATE TRIGGER directories_fts_ad AFTER DELETE ON directories BEGIN
    INSERT INTO directories_fts(directories_fts, rowid, name)
    VALUES ('delete', old.id, old.name);
END;

CREATE TRIGGER directories_fts_au AFTER UPDATE OF name ON directories BEGIN
    INSERT INTO directories_fts(directories_fts, rowid, name)
    VALUES ('delete', old.id, old.name);
    INSERT INTO directories_fts(rowid, name) VALUES (new.id, new.name);
END;

CREATE TRIGGER publications_fts_ai AFTER INSERT ON publications BEGIN
    INSERT INTO publications_fts(rowid, title, filename, author)
    VALUES (new.id, new.title, new.filename, COALESCE(new.author, ''));
END;

CREATE TRIGGER publications_fts_ad AFTER DELETE ON publications BEGIN
    INSERT INTO publications_fts(publications_fts, rowid, title, filename, author)
    VALUES ('delete', old.id, old.title, old.filename, COALESCE(old.author, ''));
END;

CREATE TRIGGER publications_fts_au AFTER UPDATE OF title, filename, author ON publications BEGIN
    INSERT INTO publications_fts(publications_fts, rowid, title, filename, author)
    VALUES ('delete', old.id, old.title, old.filename, COALESCE(old.author, ''));
    INSERT INTO publications_fts(rowid, title, filename, author)
    VALUES (new.id, new.title, new.filename, COALESCE(new.author, ''));
END;
