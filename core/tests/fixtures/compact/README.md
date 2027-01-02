# Compact format fixtures

- `../compact_format.json`: `prices` and `history`, each case with its input and the exact `expected` output (`null`: it does not fit).
- The `.lua` files here: a small example of each compact file.

The rules are in `docs/spec/02-HISTORY365-MARKET-PROVIDER.md`, "Compact format 1". The expected values were made with a separate
encoder written from that text, in exact decimals. Agio Sync tests against the same files. All the data is invented.
