-- What a run's token and cost ceilings first allowed. Continuing past a spent ceiling grants that
-- amount once more from the use so far; NULL until the first grant, while the ceiling is the amount.
ALTER TABLE lane_oversight ADD COLUMN token_allowance INTEGER;
ALTER TABLE lane_oversight ADD COLUMN cost_allowance_micros INTEGER;
