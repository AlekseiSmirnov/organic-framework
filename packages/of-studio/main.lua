-- of-studio: declares view layouts and builds host-agnostic UI view models (web, CLI, chat).
setting "default_panel" { type = "enum", values = { "questions", "positions", "capacity", "handovers" }, default = "questions" }
setting "max_cards"     { type = "int",  default = 100 }

config "config/views.lua" { required = false }

generator "views" {
  files = { "config/views.lua" },
}

module "render" { on = command "studio", run = "lib.views:build_board" }

webapp "studio" {
  mount = "/ui",
  dir   = "web",
  index = "index.html",
}

extendable { "render" }
