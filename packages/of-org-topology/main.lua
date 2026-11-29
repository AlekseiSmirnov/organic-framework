-- of-org-topology: optional companion package to of-organizational-structure and of-diagnose.
-- Unifies:
--   1. Macro topology: 3 realms (value, ops, admin), 4 cadences (resident, scheduled,
--      on_demand, external_builder), quota-pool isolation, and 3 inter-realm contracts
--      (gap_brief, delivery_packet, decision_card).
--   2. Micro sizing: ISO 15288 system grain, RFC 0007 ownership cells, lifetime classes
--      (durable, bounded, ephemeral), and pure-Lua DSM + working-set J(P) optimization.

setting "enforce"                  { type = "bool",  default = false }
setting "effective_context_tokens" { type = "int",   default = 120000 }
setting "context_ceiling"          { type = "float", default = 1.0 }
setting "seat_cost"                { type = "float", default = 10.0 }
setting "dormant_seat_cost"        { type = "float", default = 14.0 }
setting "max_resident_admin"       { type = "int",   default = 2 }
setting "max_open_owner_asks"      { type = "int",   default = 15 }
setting "stale_owner_ask_days"     { type = "int",   default = 7 }
setting "max_value_pool_share"     { type = "float", default = 0.60 }
setting "require_ops_counterpart"  { type = "bool",  default = true }
setting "require_delivery_packet"  { type = "bool",  default = true }

config "config/topology.lua" { required = false }

generator "org-topology" {
  files = { "config/topology.lua" },
}

module "validate"            { on = command "topology validate", run = "lib.validate:validate" }
module "audit"               { on = command "topology audit",    run = "lib.audit:audit" }
module "score"               { on = command "topology score",    run = "lib.dsm:score" }
module "optimize"            { on = command "topology optimize", run = "lib.dsm:optimize" }
module "packet"              { on = command "topology packet",   run = "lib.handoff:check_packet" }
module "of-org-topology"     { by = skill "of-org-topology" }
module "of-lifecycle-hygiene"{ by = skill "of-lifecycle-hygiene" }

extendable { "validate", "audit", "score", "optimize", "packet" }
