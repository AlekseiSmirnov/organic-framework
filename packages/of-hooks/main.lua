-- of-hooks: single harness access point declaring canonical hook events for all OF packages.
setting "fail_closed" { type = "bool", default = true }

event "before_tool"      { carries = { harness = "string", tool = "string", input = "table", session = "string", position = "string" } }
event "after_tool"       { carries = { harness = "string", tool = "string", input = "table", output = "table", session = "string" } }
event "turn_end"         { carries = { harness = "string", session = "string", last_message = "string" } }
event "session_start"    { carries = { harness = "string", session = "string", cwd = "string" } }
event "session_end"      { carries = { harness = "string", session = "string", reason = "string" } }
event "session_action"   { carries = { harness = "string", session = "string", action = "string" } }
event "prompt_submitted" { carries = { harness = "string", session = "string", prompt = "string" } }
event "before_compact"   { carries = { harness = "string", session = "string" } }

module "dispatch" { on = command "hook", run = "lib.dispatch:run" }

extendable { "dispatch" }
