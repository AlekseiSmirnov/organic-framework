-- of-capacity: pure-Lua quota headroom scoring and account/harness routing decisions.
setting "seven_day_threshold"    { type = "int",      default = 90 }
setting "five_hour_threshold"    { type = "int",      default = 95 }
setting "cooldown"               { type = "duration", default = "1h" }
setting "allow_harness_fallback" { type = "bool",     default = true }
setting "never_auto_move"        { type = "list",     default = {} }

module "rank" { on = command "capacity-rank", run = "lib.score:best_target" }
module "plan" { on = command "capacity-plan", run = "lib.planner:rescue_plan" }

extendable { "plan" }
