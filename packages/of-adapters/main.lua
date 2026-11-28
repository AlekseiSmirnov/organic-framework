-- of-adapters: harness & UI adapter specs, spawn templates, and hook wiring.
setting "default_harness"  { type = "enum", values = { "claude-code", "codex" }, default = "claude-code" }
setting "default_terminal" { type = "enum", values = { "herdr", "tmux", "plain" }, default = "herdr" }
setting "default_chat"     { type = "enum", values = { "cli", "telegram", "slack", "none" }, default = "cli" }

config "config/adapters.lua" { required = false }

generator "adapters" {
  files = { "config/adapters.lua" },
}

module "resolve"       { on = command "adapters", run = "lib.adapters:resolve" }
module "spawn_command" { on = command "spawn",    run = "lib.adapters:spawn_spec" }

extendable { "spawn_command" }
