-- A hold deletes pending work. Recreating a row for the same binding must
-- never give a previous worker a matching lease, even after a restart.
CREATE TABLE transfer_claim_clock (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    revision INTEGER NOT NULL CHECK (typeof(revision)='integer' AND revision>=0)
);
INSERT INTO transfer_claim_clock(singleton,revision)
SELECT 1,coalesce(max(revision),0) FROM transfer_recovery;
