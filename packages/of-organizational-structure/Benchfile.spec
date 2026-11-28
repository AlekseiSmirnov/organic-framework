package {
  name    = "of-organizational-structure",
  version = "1.0.0",
  summary = "Organization structure: units, positions, delegations, works, goals, diffs, and config/organization.lua",
  license = "Apache-2.0",
  main    = "main.lua",
}

depends { "organic-framework ~> 1", "of-state-machine ~> 1" }

needs {
  store = { records = { read = "of.holder_*,of.diff_*,of.mandate_*", write = "of.holder_*,of.diff_*,of.mandate_*" } },
}
