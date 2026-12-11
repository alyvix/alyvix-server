-- What a runner said at its last connection of the browser of the test cases: true when it starts
-- with its sandbox, false when it starts only without it, null when it does not start, when the
-- runner has no runtime, or when it has not connected since this column was made.
ALTER TABLE alpha.runners ADD COLUMN browser_sandbox boolean;
