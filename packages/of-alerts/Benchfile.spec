package {
  name    = "of-alerts",
  version = "0.1.0",
  summary = "External alert normalization, dedup/flap/storm suppression, active-position routing, bounded autonomy tiers, and append-only event folding",
  license = "Apache-2.0",
  main    = "main.lua",
  tests   = { "sh", "tests/run.sh" },
}

depends {
  "organic-framework ~> 1",
  "of-records ~> 1",
  "of-asks ~> 2",
}

needs {
  store = {
    records = {
      read  = "of.signal_received,of.alert_*",
      write = "of.signal_received,of.alert_*",
    },
  },
}
