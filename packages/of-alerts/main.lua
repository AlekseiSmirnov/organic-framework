-- of-alerts: optional companion package for external alert ingestion, deduplication,
-- active-position routing, bounded autonomy tiers, and append-only alert event folding.
local records = require "records.events"

setting "coalesce_window_s"     { type = "int", default = 900 }
setting "flap_threshold"        { type = "int", default = 3 }
setting "flap_window_s"         { type = "int", default = 3600 }
setting "storm_threshold"       { type = "int", default = 5 }
setting "storm_window_s"        { type = "int", default = 300 }
setting "default_tier"          { type = "int", default = 1 }
setting "max_auto_attempts"     { type = "int", default = 2 }
setting "auto_attempt_window_s" { type = "int", default = 21600 }
setting "default_sla_unacked_s" { type = "int", default = 1800 }
setting "max_text_bytes"        { type = "int", default = 2048 }

config "config/alerts.lua" { required = false }

module "normalize" { on = command "alerts normalize", run = "lib.normalize:normalize" }
module "dedup"     { on = command "alerts dedup",     run = "lib.dedup:evaluate" }
module "route"     { on = command "alerts route",     run = "lib.route:route" }
module "validate"  { on = command "alerts validate",  run = "lib.route:validate_config" }
module "policy"    { on = command "alerts policy",    run = "lib.policy:evaluate" }
module "envelope"  { on = command "alerts envelope",  run = "lib.policy:build_envelope" }
module "fold"      { on = command "alerts fold",      run = "lib.fold:project" }
module "sla"       { on = command "alerts sla",       run = "lib.fold:check_sla" }
module "of-alerts" { by = skill "of-alerts" }

extendable { "normalize", "dedup", "route", "policy", "fold" }
