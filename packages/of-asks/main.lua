-- of-asks v2: points of integration, 12 customizable settings, and customizable app objects.
local records = require "records.events"

roles { "asker", "decider" }

-- Settings (17-of-asks-next.md §6)
setting "route"                 { type = "enum",     values = { "unit_head_first", "owner" }, default = "unit_head_first" }
setting "held_tags"             { type = "list",     default = { "money", "security_incident", "prod_change", "irreversible" } }
setting "held_answer_in"        { type = "list",     values = { "herdr", "cli", "web", "chat" }, default = { "herdr", "cli", "web" } }
setting "list_order"            { type = "enum",     values = { "urgent_then_oldest", "oldest_first", "newest_first" }, default = "urgent_then_oldest" }
setting "urgent_within"         { type = "duration", default = "2h" }
setting "escalate_after"        { type = "duration", default = "2h" }
setting "remind_question_after" { type = "duration", default = "30m" }
setting "remind_question_every" { type = "duration", default = "1h" }
setting "remind_task_every"     { type = "duration", default = "2h" }
setting "stale_after"           { type = "duration", default = "4h" }
setting "dead_end_after"        { type = "duration", default = "24h" }
setting "group_similar"         { type = "bool",     default = true }
setting "check_time_estimates"  { type = "bool",     default = false }
setting "card_reader"           { type = "enum",     values = { "off", "advise", "refuse" }, default = "off" }
setting "spot_questions"        { type = "bool",     default = true }
setting "spot_gate"             { type = "enum",     values = { "detectors", "all" }, default = "detectors" }
setting "spot_model"            { type = "string",   default = "haiku" }
setting "language"              { type = "language", default = "en" }

-- Expected points of integration in the organization's app/objects/
expects "question" {
  required = { "create", "answer", "title", "addressee" },
  optional = { "amend", "withdraw", "escalate", "options", "tags", "due", "blocking" },
}

expects "task" {
  required = { "create", "answer", "check", "reopen", "title", "addressee" },
  optional = { "withdraw" },
}

generator "question" { files = { "app/objects/question.lua", "app/objects/task.lua" } }

-- Modules (bound to integration points, not hardcoded transition names)
module "decide"        { by = skill "decide-to-ask" }
module "write-card"    { by = skill "write-card" }
module "file"          { on = command "ask",          performs = "create" }
module "amend"         { on = command "ask --amend",  performs = "amend" }
module "deliver"       { on = bound "create" }
module "remind"        { on = schedule "every 5m" }
module "escalate"      { on = schedule "every 5m",    performs = "escalate" }
module "answer"        { on = act "answer",           performs = "answer", by = role "decider" }
module "take-answer"   { on = bound "answer",         by = skill "take-answer" }
module "spot-question" { on = turn_end(),             by = classifier "question" }
module "blocked"       { on = turn_end() }

extendable { "file", "deliver", "answer", "spot-question" }
