-- of-organizational-structure: declarative org model, position/diff state machines, and extension points.
local records = require "records.events"

roles { "owner", "structure_keeper", "unit_owner", "holder" }

setting "strict_mandates"       { type = "bool", default = true }
setting "require_work_on_status"{ type = "bool", default = false }
setting "max_summary_chars"     { type = "int",  default = 60 }
setting "require_basis_on_diff" { type = "bool", default = true }

config "config/organization.lua" { required = false }

expects "position" {
  required = { "activate", "park", "finish", "name", "role" },
  optional = { "resume", "retire", "system", "unit" },
}

expects "diff" {
  required = { "propose", "approve", "apply", "reject", "title" },
  optional = { "withdraw", "tier" },
}

generator "structure" {
  files = { "app/objects/position.lua", "app/objects/diff.lua" },
}

module "bind"         { on = command "apply",        by = role "structure_keeper" }
module "unbind"       { on = command "close",        by = role "structure_keeper" }
module "propose-diff" { on = command "diff propose", performs = "propose" }
module "approve-diff" { on = act "approve-diff",     performs = "approve", by = role "owner" }
module "apply-diff"   { on = command "diff apply",   performs = "apply",   by = role "structure_keeper" }
module "of-architecture-check" { by = skill "of-architecture-check" }
module "of-lean-org"           { by = skill "of-lean-org" }

extendable { "bind", "unbind", "propose-diff", "apply-diff" }
