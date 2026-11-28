-- of-access: declarative access & credential doors compiled from config/access.lua.
roles { "owner", "security_keeper" }

config "config/access.lua" { required = false }

generator "access" {
  files = { "config/access.lua" },
}

module "doors" {
  on  = command "doors",
  run = "lib.access:door_plan",
}

module "resolve" {
  on  = command "access",
  run = "lib.access:resolve_position",
}

module "render" {
  on  = command "access-render",
  run = "lib.access:render_host",
}

module "add-integration" { by = skill "add-integration" }
module "use-doors"       { by = skill "use-doors" }

extendable { "doors", "resolve" }
