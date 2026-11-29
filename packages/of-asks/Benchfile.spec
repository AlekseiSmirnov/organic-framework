package {
  name    = "of-asks",
  version = "2.0.0",
  summary = "How an agent asks the owner a question, with customizable Lua state machines and 12 tuning points",
  license = "Apache-2.0",
  main    = "main.lua",
}

depends { "organic-framework ~> 1", "of-state-machine ~> 1" }

needs {
  store = { records = { read = "of.agent_question*", write = "of.agent_question*" } },
  model = { "small" },
}
