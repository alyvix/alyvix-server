-- What a report says of its run that the rows did not keep, so that a run can be given back as a
-- report file that the runtime and the viewers open as the one that was stored. Null for a run
-- stored before: the file of such a run says what it lacks.
--
-- The name of the test case as the report wrote it, which may differ from the name of the test
-- case on the server; who started the run as the report wrote it (an uploaded report may say
-- `editor`); whether the browser had no window.
ALTER TABLE alpha.runs ADD COLUMN IF NOT EXISTS testcase_name text;
ALTER TABLE alpha.runs ADD COLUMN IF NOT EXISTS report_trigger text CHECK (report_trigger IN ('manual', 'schedule', 'editor'));
ALTER TABLE alpha.runs ADD COLUMN IF NOT EXISTS browser_headless boolean;
-- The whole log of the run (`log.jsonl`), as it is. The lines of the console of the browser stay
-- among the values too, where the API shows them.
ALTER TYPE alpha.artifact_kind ADD VALUE IF NOT EXISTS 'log';
