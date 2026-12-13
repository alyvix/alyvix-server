-- Every video of a run, not only the one of its first page. `number` is the place of the video in
-- the `videos` of `run.json` (0 for the first one, and for every other artifact); `file_name` is
-- the name of the file under `artifacts/` as the report wrote it, for a video only. The videos
-- stored before were all `video.webm`.
ALTER TABLE alpha.run_artifacts ADD COLUMN IF NOT EXISTS number smallint NOT NULL DEFAULT 0 CHECK (number >= 0);
ALTER TABLE alpha.run_artifacts ADD COLUMN IF NOT EXISTS file_name text;
UPDATE alpha.run_artifacts SET file_name = 'video.webm' WHERE kind = 'video' AND file_name IS NULL;
ALTER TABLE alpha.run_artifacts DROP CONSTRAINT run_artifacts_run_id_kind_started_at_key;
ALTER TABLE alpha.run_artifacts ADD CONSTRAINT run_artifacts_run_id_kind_number_started_at_key UNIQUE (run_id, kind, number, started_at);
-- The column `iteration` keeps every loop key as a text. These are the places (from 0) of the keys
-- that the report wrote as a text although they read as a whole number, such as "2"; null when
-- there is none, and for a run stored before, whose keys are read as today.
ALTER TABLE alpha.run_spans ADD COLUMN IF NOT EXISTS text_keys smallint[];
