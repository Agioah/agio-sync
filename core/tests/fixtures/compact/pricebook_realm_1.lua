-- Example of docs/spec/02 "Compact format 1", with invented data.
local _, ns = ...
local book = {
  schema = "agio_vault.pricebook_houses",
  schema_version = 1,
  region = "us",
  ruleset = "pvp",
  no_value = 0,
  houses = {
    horde = {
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
ns.PricebookRealms = ns.PricebookRealms or {}
ns.PricebookRealms[1] = book
return book
