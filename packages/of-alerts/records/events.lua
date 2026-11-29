-- Canonical append-only events registered by `of-alerts`.
local M = {}

M.shared = {
  "of.signal_received",
  "of.alert_opened",
  "of.alert_deduped",
  "of.alert_routed",
  "of.alert_action",
  "of.alert_resolved",
}

M.events = {
  {
    name        = "of.signal_received",
    writer      = "alert ingestor / webhook adapter / channel collector",
    authority   = "untrusted_signal",
    description = "Raw normalized external signal from any source; always untrusted data with zero execution authority.",
  },
  {
    name        = "of.alert_opened",
    writer      = "lib.dedup / alert coordinator",
    description = "New deduplicated alert or correlated storm incident opened for tracking.",
  },
  {
    name        = "of.alert_deduped",
    writer      = "lib.dedup / alert coordinator",
    description = "Duplicate or flapping signal coalesced into an existing open alert with zero agent wakeups.",
  },
  {
    name        = "of.alert_routed",
    writer      = "lib.route / alert coordinator",
    description = "Open alert assigned to an active owning position with autonomy tier, runbook, and SLA metadata.",
  },
  {
    name        = "of.alert_action",
    writer      = "owning keeper / lib.policy",
    actions     = {
      "triage",
      "auto_remediate",
      "verified",
      "escalated_to_ask",
      "false_positive",
      "suppressed",
    },
    description = "Structured keeper action on an open alert (triage, bounded auto-remediation attempt, live verification, escalation to of ask, false positive dismissal, or suppression).",
  },
  {
    name        = "of.alert_resolved",
    writer      = "lib.dedup (auto-resolve) / owning keeper",
    description = "Alert closed via upstream recovery signal or verified keeper remediation.",
  },
}

function M.list()
  return M.events
end

return M
