-- A report can hold the way of its run: the nodes that the flow reached, in order. It is stored
-- as one more artifact of the run, so that a run read back from the server is replayed on its
-- graph through every node, not only through the measured ones.
ALTER TYPE alpha.artifact_kind ADD VALUE IF NOT EXISTS 'flow';
