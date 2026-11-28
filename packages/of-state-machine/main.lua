-- of-state-machine: provides object/transition/binds validation and transition events for OF packages.
roles { "performer" }

event "object.transitioned" {
  carries = { object = "string", id = "string", transition = "string", from = "string", to = "string", by = "string" },
}
