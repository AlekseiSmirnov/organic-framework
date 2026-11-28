-- of-onboarding: verifies org readiness dynamically from installed packages in Benchfile.lock.
module "init"            { on = command "init", run = "lib.checklist:evaluate" }
module "migrate-v1-to-v2"{ by = skill "migrate-v1-to-v2" }
