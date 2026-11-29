-- A post whose rating nobody chose. It is safe until the AI tags it, which
-- rates it too; choosing a rating by hand clears the mark.
ALTER TABLE posts ADD COLUMN rating_unchosen BOOLEAN NOT NULL DEFAULT false;

-- An import nobody chose a rating for, rated the same way.
ALTER TABLE import_jobs ALTER COLUMN rating DROP NOT NULL;
ALTER TABLE import_jobs ALTER COLUMN rating DROP DEFAULT;
