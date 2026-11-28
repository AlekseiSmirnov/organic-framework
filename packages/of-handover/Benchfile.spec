package {
  name    = "of-handover",
  version = "1.0.0",
  summary = "Structured work hand-overs between positions with basis, done-when checks, and verifier",
  license = "Apache-2.0",
  main    = "main.lua",
}

depends { "organic-framework ~> 1", "of-state-machine ~> 1" }

needs {
  store = { records = { read = "of.handover_*", write = "of.handover_*" } },
}
