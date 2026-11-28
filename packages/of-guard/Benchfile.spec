package {
  name    = "of-guard",
  version = "1.0.0",
  summary = "Two-layer security: compiles OS sandboxes (Linux bwrap + macOS Seatbelt) and runs slim Lua pre-tool guards",
  license = "Apache-2.0",
  main    = "main.lua",
}

depends { "organic-framework ~> 1", "of-hooks ~> 1" }
