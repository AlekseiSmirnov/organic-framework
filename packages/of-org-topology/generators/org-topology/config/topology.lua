-- config/topology.lua — declarative realm, cadence, lifecycle, and quota-pool overlay
-- for `of-org-topology`. Extend or override per organization without modifying framework code.
return {
  settings = {
    enforce                  = false, -- warn-only by default; set true to hard-gate diffs
    effective_context_tokens = 120000,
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
