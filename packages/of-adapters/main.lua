-- of-adapters: harness & UI adapter specs, spawn templates, and hook wiring.
setting "default_harness"  { type = "enum", values = { "claude-code", "codex" }, default = "claude-code" }
setting "default_terminal" { type = "enum", values = { "herdr", "tmux", "plain" }, default = "herdr" }
setting "default_chat"     { type = "enum", values = { "cli", "telegram", "slack", "none" }, default = "cli" }

config "config/adapters.lua" { required = false }

generator "adapters" {
  files = { "config/adapters.lua" },
}

module "resolve"          { on = command "adapters",         run = "lib.adapters:resolve" }
module "spawn_command"    { on = command "spawn",            run = "lib.adapters:spawn_spec" }
module "lifecycle_spawn"  { on = command "lifecycle_spawn",  run = "lib.lifecycle:plan_spawn" }
module "lifecycle_carry"  { on = command "lifecycle_carry",  run = "lib.lifecycle:plan_carry" }
module "lifecycle_resume" { on = command "lifecycle_resume", run = "lib.lifecycle:plan_resume" }

extendable { "spawn_command", "lifecycle_spawn", "lifecycle_carry", "lifecycle_resume" }
