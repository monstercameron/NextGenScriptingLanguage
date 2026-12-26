; Block openers that indent the following lines in Execute (.program) files.
[
  (define_program_statement)
  (if_statement)
  (otherwise_if_statement)
  (otherwise_statement)
  (for_each_statement)
  (parallel_for_each_statement)
  (repeat_statement)
  (while_statement)
  (task_group_statement)
  (spawn_statement)
  (with_temporary_statement)
  (try_statement)
  (catch_statement)
  (finally_statement)
  (on_lifecycle_statement)
  (on_schedule_statement)
  (every_statement)
  (whenever_statement)
  (graph_block)
  (list)
  (record)
] @indent.begin

[
  "end"
  "]"
  "}"
] @indent.end

[
  (otherwise_if_statement)
  (otherwise_statement)
  (catch_statement)
  (finally_statement)
] @indent.branch
