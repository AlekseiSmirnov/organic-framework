package {
  name    = "of-access",
  version = "1.0.0",
  summary = "Declarative organization access doors (reverse-proxy APIs, RS256 token brokers, MCP endpoints, egress & auto-guard refs) via config/access.lua",
  license = "Apache-2.0",
  main    = "main.lua",
}

depends { "organic-framework ~> 1", "of-hooks ~> 1" }
