-- Track Pi context reset generation independently of visible Epoch cutoffs.
-- Manual fresh Cutoffs increment both `active_epoch` and `context_gen` (opening a blank Pi session);
-- Pi compaction increments `active_epoch` only so hibernated sessions resume their compacted Pi JSONL file.
ALTER TABLE sessions ADD COLUMN context_gen INTEGER NOT NULL DEFAULT 1;
