-- A report can say when its video began, on the clock of the machine, in microseconds from the
-- start of the run. It is kept with the video, so that a run read back from the server shows
-- the video in step with the replay of the run. Null for the other artifacts and for a video
-- whose report does not say it.
ALTER TABLE alpha.run_artifacts ADD COLUMN IF NOT EXISTS start_offset_us bigint CHECK (start_offset_us >= 0);
