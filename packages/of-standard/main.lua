-- of-standard: top-level meta-package pulling in the standard OF Bench package set.
setting "language" { type = "language", default = "en" }

generator "starter" {
  files = { "config/organization.lua" },
}
