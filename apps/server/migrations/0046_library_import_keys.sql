-- The key of a library import stays after it ends, so importing again doesn't
-- ask for it. `sealed_secret` is encrypted like `booru_accounts.sealed_key`.
-- Nothing writes `secret` any more: the server seals what an older version left
-- there when it starts, and clears it.
ALTER TABLE library_imports DROP CONSTRAINT library_imports_check;
ALTER TABLE library_imports ADD COLUMN sealed_secret BYTEA;

-- An older version erased the key of an import that ended, and kept no record
-- of whether it had one.
ALTER TABLE library_imports ADD COLUMN key_erased BOOLEAN NOT NULL DEFAULT false;
UPDATE library_imports SET key_erased = true
WHERE state NOT IN ('queued', 'running') AND source <> 'lanbooru';
