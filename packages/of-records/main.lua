-- of-records: event store v2 configuration and record event declarations.
local records = require "records.events"

setting "per_org_db"       { type = "bool",     default = true }
setting "server_decisions" { type = "bool",     default = true }
setting "wal_limit_mb"     { type = "int",      default = 64 }
setting "feed_retention"   { type = "duration", default = "30d" }

event "record" { carries = { event_id = "string", name = "string", org = "string", payload = "table" } }

module "ingest" { on = command "ingest" }
module "ship"   { on = schedule "every 1m" }
module "fold"   { on = record "of.decision_accepted" }

extendable { "ship" }
