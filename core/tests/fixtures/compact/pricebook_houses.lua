-- Example of docs/spec/02 "Compact format 1", with invented data.
local _, ns = ...
local book = {
  schema = "agio_vault.pricebook_houses",
  schema_version = 1,
  region = "us",
  ruleset = "normal",
  no_value = 0,
  houses = {
    alliance = {
      as_of_date = "2026-12-31",
      columns = { "lowest", "typical", "longTerm", "salesPerDay", "listings", "asOfDay", "recent", "asOfHour" },
      data = {
        compact = 1,
        count = 1,
        columns = 8,
        base = { first = { 765 }, blocks = {
          "!#!S!$!*O!%!#Q1!%!#XJ!%!#M@!##'!#!)!%!$U>!%!#Qj!%!aa_",
        } },
        variants = { first = {  }, blocks = {
        } },
      },
    },
    neutral = {
      as_of_date = "2026-12-31",
      columns = { "lowest", "typical", "longTerm", "salesPerDay", "listings", "asOfDay", "recent", "asOfHour" },
      data = {
        compact = 1,
        count = 1,
        columns = 8,
        base = { first = { 765 }, blocks = {
          "!#!S!$!*O!%!#Q1!%!#XJ!%!#M@!##'!#!)!%!$U>!%!#Qj!%!aa_",
        } },
        variants = { first = {  }, blocks = {
        } },
      },
    },
  },
}
ns.PricebookHouses = book
return book
