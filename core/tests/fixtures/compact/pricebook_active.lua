-- Example of docs/spec/02 "Compact format 1", with invented data.
local _, ns = ...
local book = {
  schema = "agio_vault.pricebook",
  schema_version = 2,
  as_of_date = "2026-12-31",
  no_value = 0,
  series = { region = "us", ruleset = "normal", faction = "horde" },
  items = {
    columns = { "lowest", "typical", "longTerm", "salesPerDay", "listings", "asOfDay", "recent", "asOfHour" },
    data = {
      compact = 1,
      count = 5,
      columns = 8,
      base = { first = { 765 }, blocks = {
        "!$!K#$!*O%#!+%#!,%#!-$##'$#!)!%!$U>%#!+#%!aa^#,#Q)!!##XA!!##M6!!#!#/A!#%:#Qb!!#$#",
      } },
      variants = { first = { 5430575181 }, blocks = {
        "!%!Q$$!>i%#!q$#!}$$!#!$$!########!##%!$U=$#!}#%!aaJ!#!!#v~!.Rv~#h%!#NWZm!#Pk[u!#!!Y_,!###$$#$!#!!Zm7#7",
      } },
    },
  },
}
ns.PricebookData = book
return book
