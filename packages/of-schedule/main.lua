-- of-schedule: declares the `schedule` event, pulse cadence, and nudge guardrails.
setting "pulse_interval"  { type = "duration", default = "5m" }
setting "stall_after"     { type = "duration", default = "30m" }
setting "nudge_cooldown"  { type = "duration", default = "30m" }
setting "max_nudges"      { type = "int",      default = 3 }

event "schedule" { carries = { name = "string", fired_at = "string" } }

module "tick"  { on = schedule "every 5m" }
module "nudge" { on = record "of.stall_detected" }

extendable { "tick", "nudge" }
