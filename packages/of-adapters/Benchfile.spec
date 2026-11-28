package {
  name    = "of-adapters",
  version = "1.0.0",
  summary = "Harness and UI adapters (claude-code, codex, herdr, cli, chat) configured via config/adapters.lua",
  license = "Apache-2.0",
  main    = "main.lua",
}

depends { "organic-framework ~> 1", "of-hooks ~> 1" }
