-- of-guard: generic two-layer security package (OS sandbox compiler + declarative pre-tool guard).
roles { "owner", "security_keeper" }

setting "enforcement" { type = "enum", values = { "boundary", "legacy_strict" }, default = "boundary" }

config "security/rules.lua" { required = false }
config "config/access.lua" { required = false }

generator "rules" {
  files = { "security/rules.lua" },
}

module "check" {
  on       = { before_tool(), session_action() },
  run      = "lib.guard:evaluate",
  priority = 10,
  by       = role "security_keeper",
}

module "sandbox" {
  on  = command "sandbox",
  run = "lib.sandbox:compile",
}

module "add_guard_rule" { by = skill "add_guard_rule" }

extendable { "check" }
