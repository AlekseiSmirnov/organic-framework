-- of-handover: verifiable hand-overs between positions (docs/handover.md).
local records = require "records.events"

roles { "sender", "receiver", "verifier", "owner" }

setting "require_basis"     { type = "bool",     default = true }
setting "require_verifier"  { type = "bool",     default = true }
setting "nudge_after"       { type = "duration", default = "4h" }
setting "max_open_per_pos"  { type = "int",      default = 10 }

expects "handover" {
  required = { "propose", "accept", "complete", "verify", "title", "to" },
  optional = { "reject", "cancel", "reopen", "basis", "done_when" },
}

generator "handover" {
  files = { "app/objects/handover.lua" },
}

module "propose"  { on = command "handover",          performs = "propose",  by = role "sender" }
module "accept"   { on = command "handover accept",   performs = "accept",   by = role "receiver" }
module "complete" { on = command "handover complete", performs = "complete", by = role "receiver" }
module "verify"   { on = command "handover verify",   performs = "verify",   by = role "verifier" }
module "nudge"    { on = schedule "every 5m" }

extendable { "propose", "accept", "complete", "verify" }
