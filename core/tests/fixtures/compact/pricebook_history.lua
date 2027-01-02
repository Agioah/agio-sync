-- Example of docs/spec/02 "Compact format 1", with invented data.
local _, ns = ...
local history = {
  schema = "agio_vault.history",
  schema_version = 1,
  as_of_date = "2026-12-31",
  series = { region = "us", ruleset = "normal", faction = "horde" },
  all_items = true,
  items = {
    compact = 1,
    count = 1,
    points = {
      [765] = "$yxwMe&y&(*$!$$mYv#O&Y&&*_#!$",
    },
  },
}
ns.PricebookHistory = history
return history
