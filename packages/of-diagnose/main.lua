-- of-diagnose: evaluates host snapshots into prioritized health findings and fix commands.
setting "stale_ask_after" { type = "duration", default = "24h" }
setting "strict_lock"     { type = "bool",     default = true }

module "status" { on = command "status", run = "lib.diagnose:analyze" }
module "run"    { on = command "doctor", run = "lib.diagnose:analyze" }

extendable { "run" }
