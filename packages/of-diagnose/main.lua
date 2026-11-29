-- of-diagnose: evaluates host & organization snapshots into prioritized health findings and fix commands.
setting "stale_ask_after"          { type = "duration", default = "24h" }
setting "strict_lock"              { type = "bool",     default = true }
setting "max_brief_bytes"          { type = "int",      default = 3072 }
setting "max_active_positions"     { type = "int",      default = 20 }
setting "max_positions_per_system" { type = "int",      default = 4 }

module "status"     { on = command "status",     run = "lib.diagnose:analyze" }
module "run"        { on = command "doctor",     run = "lib.diagnose:analyze" }
module "org-health" { on = command "org-health", run = "lib.org_health:audit" }

extendable { "run", "org-health" }
