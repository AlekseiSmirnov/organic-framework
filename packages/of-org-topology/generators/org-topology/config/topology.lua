-- config/topology.lua — declarative realm, cadence, lifecycle, and quota-pool overlay
-- for `of-org-topology`. Extend or override per organization without modifying framework code.
--
-- Enforcement: `enforce = true` switches `of-org-topology`'s `lib.validate:validate`
-- (and `lib.handoff:check_packet`), invoked via `of-rs bench call --project <org> of-org-topology lib.validate validate ...`,
-- from warn-only findings (`ok = true`) to error findings (`ok = false`, non-zero error count).
-- It is enforced by `of-org-topology` / `of-rs bench call` checks (e.g. in CI or pre-apply scripts),
-- not implicitly wired into legacy v1 Python `of diff apply`.
return {
  settings = {
    enforce                  = false, -- warn-only in lib.validate; set true for ok=false errors via `of-rs bench call`
    effective_context_tokens = 120000,
    context_ceiling          = 1.0,   -- hard cap on merged cluster hot_ws / effective_context_tokens in lib.dsm:optimize
    max_resident_admin       = 2,
    max_open_owner_asks      = 15,
    stale_owner_ask_days     = 7,
    max_value_pool_share     = 0.60,
  },

  -- Example neutral layout (replace with your organization's positions):
  positions = {
    -- acme_conductor = {
    --   realm        = "admin",
    --   cadence      = "resident",
    --   lifetime     = "durable",
    --   role         = "conductor",
    --   quota_pool   = "ops_core",
    -- },
    -- acme_storefront_builder = {
    --   realm           = "value",
    --   cadence         = "external_builder",
    --   lifetime        = "durable",
    --   boundary        = "github_pr",
    --   ops_counterpart = "acme_storefront_ops",
    --   escalates_to    = "acme_conductor",
    -- },
    -- acme_storefront_ops = {
    --   realm        = "ops",
    --   cadence      = "resident",
    --   lifetime     = "durable",
    --   system       = "storefront",
    --   quota_pool   = "ops_core",
    --   escalates_to = "acme_conductor",
    -- },
  },
}
